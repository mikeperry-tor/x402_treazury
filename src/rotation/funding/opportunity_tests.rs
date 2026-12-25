//! Renewal scheduling and explicit execution modes, using unfunded local stores.
use super::*;
use crate::rotation::store::Store;
use std::time::Duration;

#[tokio::test(start_paused = true)]
async fn fractional_completion_preserves_poll_and_failure_floors() {
    let start = tokio::time::Instant::now();
    let clock = TickClock {
        epoch: 1000,
        started: start,
    };
    tokio::time::advance(Duration::from_millis(900)).await;
    let completed = tokio::time::Instant::now();
    assert_eq!(
        clock.now(),
        1000,
        "financial/report time still uses the original clock"
    );
    let mut state = State::default();
    let key = Key {
        operation: "op".into(),
        kind: Kind::Source,
    };
    assert_eq!(
        state.admit(&key, false, clock.now(), &BTreeSet::new()),
        Admission::Ready
    );
    state.complete(
        ("", "op"),
        Kind::Source,
        clock.ceil_epoch(completed),
        RetrySchedule::Poll(5, false),
        Some("unavailable".into()),
        None,
    );
    let due = start + Duration::from_secs(state.records[&key].due - clock.epoch);
    assert!(due.duration_since(completed) >= Duration::from_secs(60));
    let inventory_due = start + Duration::from_secs(clock.after_poll(5) - clock.epoch);
    assert!(inventory_due.duration_since(completed) >= Duration::from_secs(5));
    // This is the same absolute wait used by the owner, now anchored outward.
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(tokio::time::Instant::now() < due);
    tokio::time::sleep_until(due).await;
    assert_eq!(
        state.admit(&key, false, clock.now(), &BTreeSet::new()),
        Admission::Ready
    );
}

#[tokio::test(start_paused = true)]
async fn exhausted_once_lanes_wait_for_completion_without_spinning() {
    let start = tokio::time::Instant::now();
    let clock = TickClock {
        epoch: 1000,
        started: start,
    };
    let mut inventory = [Kind::Credit, Kind::Status, Kind::Source, Kind::Quote]
        .map(|kind| LaneInventory::new(kind, 0, 1005));
    for lane in &mut inventory {
        lane.exhausted = true;
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    assert_eq!(
        next_wake(&inventory, &VecDeque::new(), None, &clock, None, true, None,),
        None
    );
    assert_eq!(
        next_wake(
            &inventory,
            &VecDeque::new(),
            Some(1065),
            &clock,
            None,
            true,
            None,
        ),
        Some(start + Duration::from_secs(65)),
        "retained quote metadata must wake even without a pending inventory page"
    );
    // Ordinary inventory retains its own discovery wake. A due but blocked
    // page is excluded, so unrelated completions do not create a busy loop.
    for lane in &mut inventory {
        lane.pass_due = 1065;
    }
    assert_eq!(
        next_wake(
            &inventory,
            &VecDeque::new(),
            None,
            &clock,
            None,
            false,
            None,
        ),
        Some(start + Duration::from_secs(65))
    );
    inventory[0].pass_due = u64::MAX;
    assert_eq!(
        next_wake(
            &inventory,
            &VecDeque::new(),
            None,
            &clock,
            None,
            false,
            None,
        ),
        Some(start + Duration::from_secs(65)),
        "unrepresentable epochs cannot panic or hide a nearer inventory pass"
    );
}

#[tokio::test(start_paused = true)]
async fn vacancies_arm_once_and_urgency_only_shortens_the_deadline() {
    let start = tokio::time::Instant::now();
    let lazy = Duration::from_secs(86_400);
    let bootstrap = Duration::from_secs(3_600);
    let urgent = Duration::from_secs(60);
    let draw = |tier| match tier {
        RefillTier::Lazy => lazy,
        RefillTier::Bootstrap => bootstrap,
        RefillTier::Urgent => urgent,
    };
    let mut schedule = ServingRefills::new(vec![], vec!["a".into(), "b".into()]);
    schedule
        .groups
        .get_mut("a")
        .unwrap()
        .reconcile(None, start, |_| panic!("no vacancy"));
    assert!(schedule.next_due().is_none());
    schedule
        .groups
        .get_mut("a")
        .unwrap()
        .reconcile(Some(RefillTier::Lazy), start, draw);
    schedule
        .groups
        .get_mut("b")
        .unwrap()
        .reconcile(Some(RefillTier::Urgent), start, draw);
    assert_eq!(schedule.groups["a"].timer().unwrap().due, start + lazy);
    assert_eq!(schedule.next_due(), Some(start + urgent));

    let later = start + Duration::from_secs(30);
    schedule
        .groups
        .get_mut("a")
        .unwrap()
        .reconcile(Some(RefillTier::Lazy), later, |_| panic!("same vacancy"));
    schedule
        .groups
        .get_mut("a")
        .unwrap()
        .reconcile(Some(RefillTier::Urgent), later, draw);
    assert_eq!(schedule.groups["a"].timer().unwrap().due, later + urgent);
    schedule
        .groups
        .get_mut("b")
        .unwrap()
        .reconcile(Some(RefillTier::Lazy), later, draw);
    schedule
        .groups
        .get_mut("b")
        .unwrap()
        .reconcile(Some(RefillTier::Urgent), later, draw);
    assert_eq!(
        schedule.next_due_group(start + urgent).as_deref(),
        Some("b")
    );

    schedule
        .groups
        .get_mut("b")
        .unwrap()
        .reconcile(None, later, |_| panic!("vacancy filled"));
    assert_eq!(schedule.next_due(), Some(later + urgent));
    let mut restarted = ServingRefills::new(vec![], vec!["a".into()]);
    restarted
        .groups
        .get_mut("a")
        .unwrap()
        .reconcile(Some(RefillTier::Lazy), later, draw);
    assert_eq!(restarted.next_due(), Some(later + lazy));
}

#[derive(Clone)]
struct NoReads;
impl FundingObservations for NoReads {
    type QuoteRequest = ();
    async fn quote(&self, _: ()) -> Result<Quote> {
        panic!("no quote without prerequisite")
    }
    async fn status_observation(
        &self,
        _: Quote,
    ) -> Result<crate::rotation::near::StatusObservation> {
        panic!("no accepted swap")
    }
    async fn credit_observation_until(
        &self,
        _: FundingJob,
        preparing: bool,
        stop: tokio_util::sync::CancellationToken,
    ) -> Option<crate::rotation::funding::CreditObservation> {
        crate::credit_observation::observe(
            preparing,
            stop,
            async move { panic!("no accepted source") },
        )
        .await
    }
}
struct EmptyBackend {
    groups: Vec<String>,
    requested: tokio::sync::mpsc::UnboundedSender<String>,
}
impl FundingBackend for EmptyBackend {
    type Observations = NoReads;
    fn observations(&self) -> NoReads {
        NoReads
    }
    fn allocation_groups(&self) -> Vec<String> {
        self.groups.clone()
    }
    async fn quote_prerequisite(&mut self, job: &FundingJob) -> Result<()> {
        self.requested.send(job.pool_name.clone()).unwrap();
        anyhow::bail!("unfunded fixture")
    }
    async fn prepare(&mut self, _: &FundingJob, _: &Quote) -> Result<()> {
        panic!("no quote")
    }
    async fn submit(&mut self, _: &FundingJob) -> Result<()> {
        panic!("no signed bytes")
    }
    async fn reconcile(&mut self, _: &FundingJob) -> Result<bool> {
        panic!("no accepted source")
    }
}

// Keep the runtime runnable while joining blocking Store work: paused time must
// advance only when this test explicitly requests it, never while SQLite runs.
async fn local<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::pin!(future);
    loop {
        tokio::select! {
            biased;
            value = &mut future => return value,
            _ = tokio::task::yield_now() => {},
        }
    }
}

fn funded_active(store: &mut Store, pool: &str) -> FundingJob {
    use crate::rotation::store::AllocationKind;
    use alloy_primitives::U256;
    let job_id = store
        .allocate_capacity_kind(pool, AllocationKind::Small, true)
        .unwrap()
        .unwrap();
    let job = store.funding_job(&job_id).unwrap().unwrap();
    store
        .finish_balance(pool, &job.wallet_id, Some(U256::from(4_000_000)))
        .unwrap();
    let admission = store
        .prepare_advisory_payment(
            pool,
            U256::ONE,
            "fixture",
            &crate::rotation::manager::PaymentCandidateHandle {
                wallet: job.wallet_id.clone(),
                address: job.recipient.clone(),
            },
        )
        .unwrap();
    let now = crate::rotation::base::now().unwrap();
    store
        .journal_authorization(
            &admission,
            crate::rotation::store::Authorization {
                payer: admission.address.clone(),
                payee: "0x1111111111111111111111111111111111111111".into(),
                nonce: "fixture".into(),
                valid_after: now,
                valid_before: now + 100,
            },
            None,
        )
        .unwrap();
    job
}

#[tokio::test(start_paused = true)]
async fn serving_allocates_sibling_when_promotion_cannot_commit() {
    use crate::rotation::store::AllocationKind;
    use alloy_primitives::U256;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let mut store = Store::create(&path, &dir.path().join("key"), 1, b"fixture").unwrap();
    let pool = store
        .ensure_capacity_group(
            "pool",
            &crate::rotation::test_capacity::two_reserves("4"),
            Some(U256::from(1_000_000)),
            0,
        )
        .unwrap();
    let active = funded_active(&mut store, &pool);
    let small_id = store
        .allocate_capacity_kind(&pool, AllocationKind::Small, true)
        .unwrap()
        .unwrap();
    let small = store.funding_job(&small_id).unwrap().unwrap();
    store
        .finish_balance(&pool, &small.wallet_id, Some(U256::from(4_000_000)))
        .unwrap();
    store
        .finish_balance(&pool, &active.wallet_id, Some(U256::ZERO))
        .unwrap();
    let db = rusqlite::Connection::open(path.join("state.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER reject_background_promotion BEFORE UPDATE OF role ON wallets WHEN OLD.role='READY' AND NEW.role='ACTIVE' BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();

    let (store, actor) = StoreHandle::spawn(store);
    let stop = CancellationToken::new();
    let delay = Duration::from_secs(30);
    let poll = Duration::from_secs(5);
    let mut schedule = ServingRefills::new(vec![], vec!["pool".into()]);
    local(schedule.refresh(&store, &stop, poll, |_| delay, &mut None))
        .await
        .unwrap();
    let timer = schedule.groups["pool"].timer().unwrap();
    assert_eq!(timer.tier, RefillTier::Lazy);
    assert!(schedule.health_retry.unwrap() < timer.due);
    tokio::time::advance(delay).await;
    local(schedule.fill_due(&store, &stop, poll)).await.unwrap();
    local(store.call(move |s| {
        let jobs = s.funding_jobs()?;
        assert_eq!(jobs.len(), 3);
        let added = jobs
            .iter()
            .find(|job| job.id != small_id && job.id != active.id)
            .unwrap();
        assert_eq!(s.funding_wallet_type(&added.id)?, "large");
        Ok(())
    }))
    .await
    .unwrap();
    let (wallet, generation, role): (String, i64, String) = db.query_row(
        "SELECT c.wallet_id,c.generation,w.role FROM reserve_claims c JOIN wallets w ON w.id=c.wallet_id WHERE c.slot='small'",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(
        (wallet, generation, role.as_str()),
        (small.wallet_id, 1, "READY")
    );
    drop(store);
    local(actor).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn due_refill_rechecks_promotion_after_wallet_health_changes() {
    use crate::rotation::store::AllocationKind;
    use alloy_primitives::U256;
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let pool = store
        .ensure_capacity_group(
            "pool",
            &crate::rotation::test_capacity::two_reserves("4"),
            Some(U256::from(1_000_000)),
            0,
        )
        .unwrap();
    let active = funded_active(&mut store, &pool);
    let small_id = store
        .allocate_capacity_kind(&pool, AllocationKind::Small, true)
        .unwrap()
        .unwrap();
    let small = store.funding_job(&small_id).unwrap().unwrap();
    store
        .finish_balance(&pool, &small.wallet_id, Some(U256::from(4_000_000)))
        .unwrap();
    let (store, actor) = StoreHandle::spawn(store);
    let stop = CancellationToken::new();
    let delay = Duration::from_secs(30);
    let poll = Duration::from_secs(5);
    let mut schedule = ServingRefills::new(vec![], vec!["pool".into()]);
    local(schedule.refresh(&store, &stop, poll, |_| delay, &mut None))
        .await
        .unwrap();

    local(store.call(move |s| s.finish_balance(&pool, &active.wallet_id, Some(U256::ZERO))))
        .await
        .unwrap();
    tokio::time::advance(delay).await;
    local(schedule.fill_due(&store, &stop, poll)).await.unwrap();
    local(store.call(move |s| {
        assert_eq!(s.funding_jobs()?.len(), 4);
        let pool = s.status()?.pools.pop().unwrap();
        assert!(
            pool.addresses
                .iter()
                .any(|wallet| wallet.id == small.wallet_id && wallet.role == "ACTIVE")
        );
        Ok(())
    }))
    .await
    .unwrap();
    drop(store);
    local(actor).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn refresh_rearms_when_late_credit_closes_the_only_vacancy() {
    use crate::rotation::store::AllocationKind;
    use alloy_primitives::U256;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let mut store = Store::create(&path, &dir.path().join("key"), 1, b"fixture").unwrap();
    let pool = store
        .ensure_capacity_group(
            "pool",
            &crate::rotation::test_capacity::two_reserves("4"),
            Some(U256::from(1_000_000)),
            0,
        )
        .unwrap();
    let active = funded_active(&mut store, &pool);
    store
        .allocate_capacity_kind(&pool, AllocationKind::Small, true)
        .unwrap()
        .unwrap();
    let late = store
        .allocate_capacity_kind(&pool, AllocationKind::Large, true)
        .unwrap()
        .unwrap();
    let late = store.funding_job(&late).unwrap().unwrap();
    let db = rusqlite::Connection::open(path.join("state.sqlite")).unwrap();
    db.execute(
        "UPDATE funding_jobs SET state='COMPLETE' WHERE id=?1",
        [&late.id],
    )
    .unwrap();
    db.execute("UPDATE funding_progress SET phase='\"COMPLETE\"',last_error='settlement_unverified' WHERE job_id=?1", [&late.id]).unwrap();
    crate::rotation::store::scheduling::migrate_legacy_fixture(&db).unwrap();
    store
        .finish_balance(&pool, &active.wallet_id, Some(U256::ZERO))
        .unwrap();

    let (store, actor) = StoreHandle::spawn(store);
    let stop = CancellationToken::new();
    let urgent = Duration::from_secs(30);
    let lazy = Duration::from_secs(86_400);
    let draw = |tier| match tier {
        RefillTier::Urgent => urgent,
        RefillTier::Bootstrap => Duration::from_secs(3_600),
        RefillTier::Lazy => lazy,
    };
    let poll = Duration::from_secs(5);
    let mut schedule = ServingRefills::new(vec![], vec!["pool".into()]);
    local(schedule.refresh(&store, &stop, poll, draw, &mut None))
        .await
        .unwrap();
    assert_eq!(
        schedule.groups["pool"].timer().unwrap().tier,
        RefillTier::Urgent
    );

    tokio::time::advance(urgent).await;
    local(
        store.call(move |s| s.finish_balance(&pool, &late.wallet_id, Some(U256::from(4_000_000)))),
    )
    .await
    .unwrap();
    schedule.refresh = true;
    local(schedule.refresh(&store, &stop, poll, draw, &mut None))
        .await
        .unwrap();
    let timer = schedule.groups["pool"].timer().unwrap();
    assert_eq!(timer.tier, RefillTier::Lazy);
    assert_eq!(timer.due, tokio::time::Instant::now() + lazy);
    local(schedule.fill_due(&store, &stop, poll)).await.unwrap();
    assert_eq!(
        local(store.call(|s| s.funding_jobs())).await.unwrap().len(),
        3
    );

    tokio::time::advance(lazy).await;
    local(schedule.fill_due(&store, &stop, poll)).await.unwrap();
    assert_eq!(
        local(store.call(|s| s.funding_jobs())).await.unwrap().len(),
        4
    );
    drop(store);
    local(actor).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn paged_refresh_preserves_due_work_and_revisits_an_earlier_group() {
    use crate::rotation::store::bootstrap::GROUP_PAGE;
    use alloy_primitives::U256;
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let names: Vec<_> = (0..=GROUP_PAGE).map(|n| format!("pool_{n:02}")).collect();
    for name in &names {
        state
            .ensure_capacity_group(
                name,
                &crate::rotation::test_capacity::small_reserve("4"),
                Some(U256::from(1_000_000)),
                0,
            )
            .unwrap();
    }
    let (store, actor) = StoreHandle::spawn(state);
    let stop = CancellationToken::new();
    let delay = Duration::from_secs(30);
    let poll = Duration::from_secs(5);
    let mut refills = ServingRefills::new(vec![], names.clone());
    local(refills.refresh(&store, &stop, poll, |_| delay, &mut None))
        .await
        .unwrap();
    assert!(refills.groups[names.last().unwrap()].timer().is_none());

    tokio::time::advance(delay).await;
    local(refills.fill_due(&store, &stop, poll)).await.unwrap();
    let jobs = local(store.call(|s| s.funding_jobs())).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].pool_name, names[0]);
    refills.refresh = true;
    local(refills.refresh(&store, &stop, poll, |_| delay, &mut None))
        .await
        .unwrap();
    assert!(refills.groups[names.last().unwrap()].timer().is_some());
    assert!(refills.refresh);
    local(refills.refresh(&store, &stop, poll, |_| delay, &mut None))
        .await
        .unwrap();
    assert!(refills.groups[&names[0]].timer().is_none());
    assert!(!refills.refresh);
    drop(store);
    local(actor).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn refresh_stops_before_the_next_group_page() {
    use crate::rotation::store::bootstrap::GROUP_PAGE;
    use alloy_primitives::U256;
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let groups: Vec<_> = (0..=GROUP_PAGE).map(|n| format!("pool_{n:02}")).collect();
    for group in &groups {
        store
            .ensure_capacity_group(
                group,
                &crate::rotation::test_capacity::small_reserve("4"),
                Some(U256::from(1_000_000)),
                0,
            )
            .unwrap();
    }
    let (store, actor) = StoreHandle::spawn(store);
    let stop = CancellationToken::new();
    let mut schedule = ServingRefills::new(vec![], groups);
    local(schedule.refresh(
        &store,
        &stop,
        Duration::from_secs(5),
        |_| {
            stop.cancel();
            Duration::from_secs(30)
        },
        &mut None,
    ))
    .await
    .unwrap();
    assert_eq!(
        schedule
            .groups
            .values()
            .filter_map(GroupRefill::timer)
            .count(),
        GROUP_PAGE
    );
    tokio::time::advance(Duration::from_secs(30)).await;
    local(schedule.fill_due(&store, &stop, Duration::from_secs(5)))
        .await
        .unwrap();
    assert!(
        local(store.call(|s| s.funding_jobs()))
            .await
            .unwrap()
            .is_empty()
    );
    drop(store);
    local(actor).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn malformed_active_address_arms_urgent_refill() {
    use alloy_primitives::U256;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let mut store = Store::create(&path, &dir.path().join("key"), 1, b"fixture").unwrap();
    let pool = store
        .ensure_capacity_group(
            "pool",
            &crate::rotation::test_capacity::small_reserve("4"),
            Some(U256::from(1_000_000)),
            0,
        )
        .unwrap();
    let active = funded_active(&mut store, &pool);
    let db = rusqlite::Connection::open(path.join("state.sqlite")).unwrap();
    db.execute(
        "UPDATE wallets SET address='unreadable' WHERE id=?1",
        [&active.wallet_id],
    )
    .unwrap();
    let (store, actor) = StoreHandle::spawn(store);
    let stop = CancellationToken::new();
    let mut schedule = ServingRefills::new(vec![], vec!["pool".into()]);
    local(schedule.refresh(
        &store,
        &stop,
        Duration::from_secs(5),
        |_| Duration::from_secs(30),
        &mut None,
    ))
    .await
    .unwrap();
    assert_eq!(
        schedule.groups["pool"].timer().unwrap().tier,
        RefillTier::Urgent
    );
    drop(store);
    local(actor).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn serving_refresh_shortens_a_lazy_vacancy_after_active_insufficient_funds() {
    use alloy_primitives::U256;
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let pool = store
        .ensure_capacity_group(
            "pool",
            &crate::rotation::test_capacity::two_reserves("4"),
            Some(U256::from(1_000_000)),
            0,
        )
        .unwrap();
    let job = funded_active(&mut store, &pool);
    let (store, actor) = StoreHandle::spawn(store);
    let mut schedule = ServingRefills::new(vec![], vec!["pool".into()]);
    let start = tokio::time::Instant::now();
    let retry = Duration::from_secs(5);
    let urgent = Duration::from_secs(30);
    let lazy = Duration::from_secs(86_400);
    let draw = |tier| match tier {
        RefillTier::Urgent => urgent,
        RefillTier::Bootstrap => Duration::from_secs(3_600),
        RefillTier::Lazy => lazy,
    };
    let mut first_error = None;
    let stop = CancellationToken::new();
    local(schedule.refresh(&store, &stop, retry, draw, &mut first_error))
        .await
        .unwrap();
    assert_eq!(schedule.next_due(), Some(start + lazy));
    let wake = store.funding_changes();
    assert!(wake.notified().now_or_never().is_some());

    tokio::time::advance(urgent).await;
    local(schedule.fill_due(&store, &stop, retry))
        .await
        .unwrap();
    local(store.call(|s| {
        assert_eq!(s.funding_jobs()?.len(), 1);
        Ok(())
    }))
    .await
    .unwrap();
    local(store.call(move |s| s.low_balance(&pool, &job.wallet_id)))
        .await
        .unwrap();
    schedule.refresh = wake.notified().now_or_never().is_some();
    assert!(schedule.refresh);
    local(schedule.refresh(&store, &stop, retry, draw, &mut first_error))
        .await
        .unwrap();
    assert_eq!(schedule.next_due(), Some(start + urgent * 2));

    tokio::time::advance(urgent).await;
    local(schedule.fill_due(&store, &stop, retry))
        .await
        .unwrap();
    assert!(schedule.next_due().is_none());
    local(store.call(|s| {
        assert_eq!(s.funding_jobs()?.len(), 3);
        Ok(())
    }))
    .await
    .unwrap();
    drop(store);
    local(actor).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn serving_defers_new_allocations_and_bootstrap_resumes_existing_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let reserves = crate::rotation::test_capacity::small_reserve("4");
    for name in ["existing", "cold"] {
        store
            .ensure_capacity_group(
                name,
                &reserves,
                Some(alloy_primitives::U256::from(1_000_000)),
                0,
            )
            .unwrap();
    }
    store.fill_funding_vacancies("existing").unwrap();
    let (store, actor) = super::super::StoreHandle::spawn(store);
    let (requested, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let worker = FundingWorker::new(
        store.clone(),
        EmptyBackend {
            groups: vec!["existing".into(), "cold".into()],
            requested,
        },
        5,
    );
    let stop = CancellationToken::new();
    let task = tokio::spawn(worker.clone().run(stop.clone()));
    assert_eq!(
        local(requests.recv()).await.unwrap(),
        "existing",
        "accepted allocation resumes without waiting for refill"
    );
    tokio::time::advance(Duration::from_secs(29)).await;
    local(store.call(|s| {
        assert_eq!(s.funding_jobs()?.len(), 1);
        Ok(())
    }))
    .await
    .unwrap();
    // A capacity wake cannot grant an early refill or move its scheduled instant.
    local(store.call(|s| {
        s.capacity_changes("cold").notify_waiters();
        Ok(())
    }))
    .await
    .unwrap();
    local(store.call(|s| {
        assert_eq!(s.funding_jobs()?.len(), 1);
        Ok(())
    }))
    .await
    .unwrap();
    tokio::time::advance(Duration::from_secs(92)).await;
    local(async {
        loop {
            if local(store.call(|s| Ok(s.funding_jobs()?.len())))
                .await
                .unwrap()
                == 2
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    stop.cancel();
    local(task).await.unwrap().unwrap();
    // Bootstrap processes an allocation saved by its monitor without a serving delay.
    local(store.call(move |s| {
        s.ensure_capacity_group(
            "explicit",
            &reserves,
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )?;
        s.fill_funding_vacancies("explicit")
    }))
    .await
    .unwrap();
    let (requested, mut requests) = tokio::sync::mpsc::unbounded_channel();
    drop(worker);
    let worker = FundingWorker::new(
        store.clone(),
        EmptyBackend {
            groups: vec!["explicit".into()],
            requested,
        },
        5,
    );
    let stop = CancellationToken::new();
    let task = tokio::spawn(worker.run_bootstrap(stop.clone()));
    // Previously allocated jobs remain observable; their random durable IDs do
    // not establish an ordering relative to the newly captured explicit job.
    loop {
        let group = local(requests.recv()).await.unwrap();
        if group == "explicit" {
            break;
        }
        assert!(matches!(group.as_str(), "existing" | "cold"));
    }
    stop.cancel();
    local(task).await.unwrap().unwrap();
    local(store.call(|s| {
        assert_eq!(s.funding_jobs()?.len(), 3);
        Ok(())
    }))
    .await
    .unwrap();
    drop(store);
    local(actor).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn explicit_bootstrap_worker_starts_new_work_only_for_selected_groups() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    for name in ["selected", "unselected", "existing"] {
        let reserves = if name == "selected" {
            crate::rotation::test_capacity::two_reserves("4")
        } else {
            crate::rotation::test_capacity::small_reserve("4")
        };
        state
            .ensure_capacity_group(
                name,
                &reserves,
                Some(alloy_primitives::U256::from(1_000_000)),
                0,
            )
            .unwrap();
    }
    // An allocation predating the command carries no source acceptance.
    state.fill_funding_vacancies("existing").unwrap();
    let original = state.funding_jobs().unwrap().remove(0);
    state.fill_funding_vacancies("selected").unwrap();
    let (store, actor) = StoreHandle::spawn(state);
    let (requested, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let worker = FundingWorker::new(
        store.clone(),
        EmptyBackend {
            groups: vec!["selected".into(), "unselected".into(), "existing".into()],
            requested,
        },
        5,
    )
    .with_allocation_selection(["selected".into()].into());
    let stop = CancellationToken::new();
    let started = tokio::time::Instant::now();
    let task = tokio::spawn(worker.run_bootstrap(stop.clone()));
    for _ in 0..2 {
        assert_eq!(local(requests.recv()).await.unwrap(), "selected");
    }
    assert_eq!(
        tokio::time::Instant::now(),
        started,
        "selected allocations start work without a serving opportunity"
    );
    local(store.call(move |s| {
        let jobs = s.funding_jobs()?;
        assert_eq!(jobs.len(), 3);
        let selected = jobs
            .iter()
            .filter(|job| job.pool_name == "selected")
            .collect::<Vec<_>>();
        assert_eq!(selected.len(), 2);
        assert_ne!(
            s.funding_wallet_type(&selected[0].id)?,
            s.funding_wallet_type(&selected[1].id)?
        );
        assert!(
            jobs.iter()
                .any(|job| job.id == original.id && job.operation_id == original.operation_id)
        );
        for pool in s.status()?.pools {
            assert!(!s.has_bootstrap_demand(&pool.id)?);
            if pool.name == "unselected" {
                assert!(pool.addresses.is_empty());
            }
        }
        Ok(())
    }))
    .await
    .unwrap();
    stop.cancel();
    local(task).await.unwrap().unwrap();
    assert!(requests.try_recv().is_err());
    drop(store);
    local(actor).await.unwrap();
}

struct FailFirstAllocation {
    first: std::sync::atomic::AtomicBool,
    failed: tokio::sync::mpsc::UnboundedSender<()>,
}
impl crate::rotation::restriction::FundingPermits for FailFirstAllocation {
    fn validate_treasury(&self, _: &str) -> Result<()> {
        Ok(())
    }
    fn validate_state(&self, _: &crate::qualification::state::QualificationState) -> Result<()> {
        Ok(())
    }
    fn reserve_allocations(&self, _: &str, _: &str, sequences: &[i64]) -> Result<Vec<String>> {
        if self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.failed.send(()).unwrap();
            anyhow::bail!("temporary fixture allocation publication failure");
        }
        Ok(sequences
            .iter()
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect())
    }
    fn check_preparation(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    fn reserve_preparation(&self, _: &str, _: &str, _: &str, _: u64) -> Result<()> {
        Ok(())
    }
    fn retire_unprepared(&self, _: &str, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn qualification_retries_failed_allocation_without_random_delay() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let (failed, mut failures) = tokio::sync::mpsc::unbounded_channel();
    store
        .install_funding_permits(Arc::new(FailFirstAllocation {
            first: std::sync::atomic::AtomicBool::new(true),
            failed,
        }))
        .unwrap();
    store
        .ensure_capacity_group(
            "pool",
            &crate::rotation::test_capacity::small_reserve("4"),
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
    let (store, actor) = super::super::StoreHandle::spawn(store);
    let (requested, _requests) = tokio::sync::mpsc::unbounded_channel();
    let worker = FundingWorker::new(
        store.clone(),
        EmptyBackend {
            groups: vec!["pool".into()],
            requested,
        },
        5,
    );
    let stop = CancellationToken::new();
    let task = tokio::spawn({
        let stop = stop.clone();
        async move { worker.schedule_mode(1000, stop, Mode::Explicit).await }
    });
    local(failures.recv()).await.unwrap();
    local(store.call(|s| {
        assert!(s.funding_jobs()?.is_empty());
        Ok(())
    }))
    .await
    .unwrap();
    // The retry instant is captured before allocation starts. Failure
    // notification therefore proves its clock is already armed.
    tokio::time::advance(Duration::from_secs(5)).await;
    local(async {
        loop {
            if local(store.call(|s| Ok(s.funding_jobs()?.len())))
                .await
                .unwrap()
                == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    // Allocation is the completion contract here; accepted-work dispatch is
    // covered independently and need not await a new inventory pass.
    stop.cancel();
    local(task).await.unwrap().unwrap();
    drop(store);
    local(actor).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn refill_delay_draw_logs_tier_balances_and_restart_notice() {
    use alloy_primitives::U256;

    if crate::test_log_capture::run_in_child(
        "rotation::funding::scheduler::opportunity_tests::refill_delay_draw_logs_tier_balances_and_restart_notice",
    ) {
        return;
    }

    let mut refills = ServingRefills::new(vec![], vec!["pool".into()]);
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(log.reopen().unwrap())
            .finish(),
    );
    let make_state = |tier, balances| {
        Ok(crate::rotation::store::RefillReconciliation {
            pool: Some("pool_id".into()),
            tier: Ok(Some(tier)),
            balances,
            opened_vacancy: false,
            promotion_error: None,
            stall_due: None,
        })
    };
    tracing::dispatcher::with_default(&subscriber, || {
        refills.update_health(
            "pool".into(),
            make_state(
                RefillTier::Lazy,
                Some(crate::rotation::store::RefillBalances {
                    active: Some(U256::from(3_500_000)),
                    ready: U256::from(4_000_000),
                    retained: U256::from(1_250_000),
                }),
            ),
            Duration::from_secs(5),
            1000,
            |_| Duration::from_secs(3_665),
        );
        // Unchanged lazy refresh does not redraw or repeat the INFO log.
        refills.update_health(
            "pool".into(),
            make_state(
                RefillTier::Lazy,
                Some(crate::rotation::store::RefillBalances {
                    active: Some(U256::from(3_500_000)),
                    ready: U256::from(4_000_000),
                    retained: U256::from(1_250_000),
                }),
            ),
            Duration::from_secs(5),
            1005,
            |_| Duration::from_secs(3_600),
        );
        // Transition to urgent with a shorter draw logs the shortened delay.
        refills.update_health(
            "pool".into(),
            make_state(
                RefillTier::Urgent,
                Some(crate::rotation::store::RefillBalances {
                    active: Some(U256::from(400_000)),
                    ready: U256::ZERO,
                    retained: U256::from(1_250_000),
                }),
            ),
            Duration::from_secs(5),
            1010,
            |_| Duration::from_secs(45),
        );
    });
    let output = std::fs::read_to_string(log.path()).unwrap();
    let lines = output.lines().collect::<Vec<_>>();
    assert_eq!(
        lines.len(),
        2,
        "expected initial lazy draw and urgent shortening only:\n{output}"
    );
    assert!(lines[0].contains("INFO"));
    assert!(lines[0].contains("wallet=\"pool\"") || lines[0].contains("wallet=pool"));
    assert!(lines[0].contains("tier=\"lazy\"") || lines[0].contains("tier=lazy"));
    assert!(lines[0].contains("shortened=false"));
    assert!(lines[0].contains("delay_seconds=3665"));
    assert!(
        lines[0].contains("active_balance_usdc=\"3.500000\"")
            || lines[0].contains("active_balance_usdc=3.500000")
    );
    assert!(
        lines[0].contains("ready_balance_usdc=\"4.000000\"")
            || lines[0].contains("ready_balance_usdc=4.000000")
    );
    assert!(
        lines[0].contains("retained_balance_usdc=\"1.250000\"")
            || lines[0].contains("retained_balance_usdc=1.250000")
    );
    assert!(lines[1].contains("INFO"));
    assert!(lines[1].contains("wallet=\"pool\"") || lines[1].contains("wallet=pool"));
    assert!(lines[1].contains("tier=\"urgent\"") || lines[1].contains("tier=urgent"));
    assert!(lines[1].contains("shortened=true"));
    assert!(lines[1].contains("delay_seconds=45"));
    assert!(
        lines[1].contains("active_balance_usdc=\"0.400000\"")
            || lines[1].contains("active_balance_usdc=0.400000")
    );
    assert!(
        lines[1].contains("ready_balance_usdc=\"0.000000\"")
            || lines[1].contains("ready_balance_usdc=0.000000")
    );
    assert!(
        lines[1].contains("retained_balance_usdc=\"1.250000\"")
            || lines[1].contains("retained_balance_usdc=1.250000")
    );
}

#[tokio::test(start_paused = true)]
async fn bootstrap_tier_shortens_only_on_urgent_and_applies_only_before_initial_credit() {
    let start = tokio::time::Instant::now();
    let lazy = Duration::from_secs(86_400);
    let bootstrap = Duration::from_secs(3_600);
    let urgent = Duration::from_secs(60);
    let draw = |tier| match tier {
        RefillTier::Lazy => lazy,
        RefillTier::Bootstrap => bootstrap,
        RefillTier::Urgent => urgent,
    };
    let mut group = GroupRefill::Admitted {
        timer: None,
        participant: true,
    };
    let drawn = group
        .reconcile(Some(RefillTier::Bootstrap), start, draw)
        .expect("bootstrap tier arms timer");
    assert_eq!(drawn.tier, RefillTier::Bootstrap);
    assert_eq!(drawn.delay, bootstrap);
    assert!(!drawn.shortened);
    assert_eq!(group.timer().unwrap().due, start + bootstrap);

    // Transitioning Bootstrap -> Lazy preserves the existing deadline without lengthening.
    assert!(
        group
            .reconcile(
                Some(RefillTier::Lazy),
                start + Duration::from_secs(10),
                draw
            )
            .is_none()
    );
    assert_eq!(group.timer().unwrap().tier, RefillTier::Lazy);
    assert_eq!(group.timer().unwrap().due, start + bootstrap);

    // Transitioning Bootstrap -> Urgent shortens the deadline.
    let mut group = GroupRefill::Admitted {
        timer: None,
        participant: true,
    };
    group.reconcile(Some(RefillTier::Bootstrap), start, draw);
    let shortened = group
        .reconcile(
            Some(RefillTier::Urgent),
            start + Duration::from_secs(10),
            draw,
        )
        .expect("urgent shortens bootstrap deadline");
    assert_eq!(shortened.tier, RefillTier::Urgent);
    assert!(shortened.shortened);
    assert_eq!(group.timer().unwrap().due, start + Duration::from_secs(70));

    // Uncredited deferred participant draws Bootstrap; once credited and depleted, it draws Urgent.
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let deferred_pool = store
        .ensure_capacity_group(
            "deferred",
            &crate::rotation::test_capacity::small_reserve("4"),
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
    let _ordinary_pool = store
        .ensure_capacity_group(
            "ordinary",
            &crate::rotation::test_capacity::small_reserve("4"),
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
    store.activate_bootstrap_demand(&deferred_pool).unwrap();
    let (store, actor) = StoreHandle::spawn(store);
    let stop = CancellationToken::new();
    let mut schedule = ServingRefills::new(vec!["deferred".into()], vec!["ordinary".into()]);
    local(schedule.refresh(&store, &stop, Duration::from_secs(5), draw, &mut None))
        .await
        .unwrap();
    assert_eq!(
        schedule.groups["deferred"].timer().unwrap().tier,
        RefillTier::Bootstrap
    );
    assert_eq!(
        schedule.groups["ordinary"].timer().unwrap().tier,
        RefillTier::Urgent
    );

    // Once the deferred group receives its first credit and later depletes, it uses Urgent.
    let pool_id = deferred_pool.clone();
    local(store.call(move |s| {
        s.fill_funding_vacancies("deferred")?;
        let job = s
            .funding_jobs()?
            .into_iter()
            .find(|job| job.pool_id == pool_id)
            .unwrap();
        s.finish_balance(
            &pool_id,
            &job.wallet_id,
            Some(alloy_primitives::U256::from(1_000_000)),
        )?;
        s.retire_wallet_for_test(&job.wallet_id)?;
        Ok(())
    }))
    .await
    .unwrap();
    schedule.refresh = true;
    local(schedule.refresh(&store, &stop, Duration::from_secs(5), draw, &mut None))
        .await
        .unwrap();
    assert_eq!(
        schedule.groups["deferred"].timer().unwrap().tier,
        RefillTier::Urgent
    );

    drop(store);
    actor.await.unwrap();
}
