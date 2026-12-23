//! Exercise the retained worker against actual durable funding operations.
#[path = "archive_status_tests.rs"]
mod archive_status;
use super::*;
use crate::rotation::{store::Store, transaction::TransactionFacts};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Semaphore, mpsc};

#[derive(Clone)]
struct Reads {
    credits: Arc<Semaphore>,
    credit_calls: Arc<AtomicUsize>,
    statuses: mpsc::UnboundedSender<String>,
    status_gates: Arc<std::collections::BTreeMap<String, Arc<Semaphore>>>,
    failed_job: Arc<std::sync::Mutex<Option<String>>>,
    processing: bool,
    quotes: Option<mpsc::UnboundedSender<QuoteRead>>,
}
impl FundingObservations for Reads {
    type QuoteRequest = Quote;
    async fn quote(&self, quote: Quote) -> Result<Quote> {
        if let Some(quotes) = &self.quotes {
            let (finish, completed) = tokio::sync::oneshot::channel();
            quotes
                .send(QuoteRead {
                    job: quote.request["fixture_job"].as_str().unwrap().to_owned(),
                    finish,
                })
                .unwrap();
            completed.await.unwrap()?;
        }
        Ok(quote)
    }
    async fn credit_observation_until(
        &self,
        _: FundingJob,
        preparing: bool,
        stop: tokio_util::sync::CancellationToken,
    ) -> Option<crate::rotation::funding::CreditObservation> {
        crate::credit_observation::observe(preparing, stop, async move {
            self.credit_calls.fetch_add(1, Ordering::SeqCst);
            self.credits.acquire().await.unwrap().forget();
            Ok(())
        })
        .await
    }
    async fn status_observation(
        &self,
        quote: Quote,
    ) -> Result<crate::rotation::near::StatusObservation> {
        let id = quote.request["fixture_job"].as_str().unwrap().to_owned();
        if let Some(gate) = self.status_gates.get(&id) {
            gate.acquire().await.unwrap().forget();
        }
        self.statuses.send(id.clone()).unwrap();
        anyhow::ensure!(
            self.failed_job.lock().unwrap().as_ref() != Some(&id),
            "fixture status unavailable"
        );
        Ok((if self.processing {
            SwapStatus::Processing
        } else {
            SwapStatus::Success
        })
        .into())
    }
}
struct Source {
    store: StoreHandle,
    reads: Reads,
    gate: Arc<Semaphore>,
    started: mpsc::UnboundedSender<String>,
}
impl FundingBackend for Source {
    type Observations = Reads;
    fn observations(&self) -> Reads {
        self.reads.clone()
    }
    async fn quote_prerequisite(&mut self, job: &FundingJob) -> Result<Quote> {
        self.started.send(job.id.clone()).unwrap();
        self.gate.acquire().await.unwrap().forget();
        let (id, operation, target) =
            (job.id.clone(), job.operation_id.clone(), job.target.clone());
        self.store
            .call(move |s| s.select_quote_terms_for_attempt(&id, &operation, &target))
            .await?;
        Ok(quote(job))
    }
    async fn prepare(&mut self, _: &FundingJob, _: &Quote) -> Result<()> {
        anyhow::bail!("fixture forbids preparation")
    }
    async fn submit(&mut self, _: &FundingJob) -> Result<()> {
        panic!("fixture forbids new submission")
    }
    async fn reconcile(&mut self, job: &FundingJob) -> Result<bool> {
        self.started.send(job.id.clone()).unwrap();
        self.gate.acquire().await.unwrap().forget();
        Ok(false)
    }
}
fn quote(job: &FundingJob) -> Quote {
    Quote {
        sizing_preview: None,
        request: serde_json::json!({"amount":job.target,"recipient":job.recipient,"fixture_job":job.id}),
        response: serde_json::json!({}),
        input: 50,
        deadline: u64::MAX,
        deposit: Some("fixture-deposit".into()),
    }
}

#[tokio::test(start_paused = true)]
async fn acquisition_due_rounds_outward_from_the_root_clock_anchor() {
    let clock = TickClock {
        epoch: 1000,
        started: tokio::time::Instant::now(),
    };
    tokio::time::advance(std::time::Duration::from_millis(550)).await;
    let due = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    assert_eq!(clock.ceil_epoch(due), 1061);
    assert_eq!(
        clock.ceil_epoch(clock.started + std::time::Duration::from_secs(60)),
        1060
    );
    assert_eq!(clock.ceil_epoch(clock.started), 1000);
    tokio::time::advance(std::time::Duration::from_millis(59_450)).await;
    assert_eq!(clock.now(), 1060);
    assert!(clock.now() < clock.ceil_epoch(due));
}

#[test]
fn typed_conditions_survive_sibling_success_until_their_own_lane_clears() {
    use crate::rotation::error::FundingCondition;
    let job = FundingJob {
        id: "job".into(),
        pool_id: "pool".into(),
        pool_name: "pool".into(),
        wallet_id: "wallet".into(),
        recipient: "recipient".into(),
        target: "1".into(),
        selected_output: None,
        accepted_output: None,
        quoted: true,
        source_status: Some("CONFIRMED".into()),
        credit_recorded: false,
        complete: false,
        operation_id: "operation".into(),
        attempts: 1,
        started_at: None,
        error_streak: 0,
        timed_out: false,
        next_poll: 0,
        last_error: None,
        provider_outcome: None,
        provider_observed_at: None,
    };
    let mut state = State::default();
    let active = BTreeSet::new();
    for kind in [Kind::Source, Kind::Credit] {
        assert_eq!(
            state.admit(
                &Key {
                    operation: job.operation_id.clone(),
                    kind
                },
                false,
                100,
                &active
            ),
            Admission::Ready
        );
    }
    state.complete(
        (&job.id, &job.operation_id),
        Kind::Source,
        100,
        RetrySchedule::Poll(10, false),
        Some("shortage".into()),
        Some(FundingCondition::InsufficientFunds),
    );
    state.complete(
        (&job.id, &job.operation_id),
        Kind::Credit,
        101,
        RetrySchedule::Poll(10, false),
        None,
        None,
    );
    assert_eq!(
        state.condition(&job.operation_id, [true; 4], true),
        Some(Some(FundingCondition::InsufficientFunds))
    );
    assert_eq!(state.condition(&job.operation_id, [true; 4], false), None);
    let mut applicable = [true; 4];
    applicable[Kind::Source as usize] = false;
    assert_eq!(
        state.condition(&job.operation_id, applicable, true),
        Some(None)
    );
    assert_eq!(
        state.condition(&job.operation_id, applicable, false),
        Some(None)
    );
    assert_eq!(
        state.condition("another-operation", [true; 4], true),
        Some(None)
    );
    state.complete(
        (&job.id, &job.operation_id),
        Kind::Source,
        200,
        RetrySchedule::Poll(10, false),
        None,
        None,
    );
    assert_eq!(
        state.condition(&job.operation_id, [true; 4], true),
        Some(None)
    );
}

#[test]
fn saturated_retry_records_preserve_active_work_and_unelapsed_backoff() {
    if crate::test_log_capture::run_in_child(
        "rotation::funding::scheduler::tests::saturated_retry_records_preserve_active_work_and_unelapsed_backoff",
    ) {
        return;
    }
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(log.reopen().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let job = FundingJob {
        id: "job".into(),
        pool_id: "pool".into(),
        pool_name: "pool".into(),
        wallet_id: "wallet".into(),
        recipient: "recipient".into(),
        target: "1".into(),
        selected_output: None,
        accepted_output: None,
        quoted: true,
        source_status: Some("CONFIRMED".into()),
        credit_recorded: false,
        complete: false,
        operation_id: "operation".into(),
        attempts: 1,
        started_at: None,
        error_streak: 0,
        timed_out: false,
        next_poll: 0,
        last_error: None,
        provider_outcome: None,
        provider_observed_at: None,
    };
    for kind in [Kind::Credit, Kind::Status, Kind::Source, Kind::Quote] {
        let mut state = State::default();
        let mut active = BTreeSet::new();
        let mut jobs = Vec::new();
        for n in 0..RECORDS {
            let mut job = job.clone();
            job.operation_id = format!("operation-{n:03}");
            let key = Key {
                operation: job.operation_id.clone(),
                kind,
            };
            assert_eq!(state.admit(&key, false, 100, &active), Admission::Ready);
            if n == 0 {
                active.insert(key);
            } else {
                state.complete(
                    (&job.id, &job.operation_id),
                    kind,
                    100,
                    RetrySchedule::Poll(10, false),
                    Some("fixture outage".into()),
                    None,
                );
            }
            jobs.push(job);
        }
        let next = Key {
            operation: "next-operation".into(),
            kind,
        };
        assert_eq!(
            state.admit(&next, false, 100, &active),
            Admission::MetadataFull
        );
        let due = state
            .records
            .values()
            .map(|record| record.due)
            .max()
            .unwrap();
        let protected = Key {
            operation: jobs[0].operation_id.clone(),
            kind,
        };
        let retry = Key {
            operation: jobs[1].operation_id.clone(),
            kind,
        };
        assert_eq!(
            state.admit(&retry, false, due - 1, &active),
            Admission::NotDue
        );
        assert_eq!(
            state.admit(&next, false, due - 1, &active),
            Admission::MetadataFull
        );
        assert_eq!(state.admit(&next, false, due, &active), Admission::Ready);
        assert!(
            state.records.contains_key(&protected),
            "active ownership cannot be evicted"
        );
        assert_eq!(state.records.len(), RECORDS);
        // Completion still finds the active record after eviction pressure.
        state.complete(
            (&jobs[0].id, &jobs[0].operation_id),
            kind,
            due,
            RetrySchedule::Poll(10, false),
            None,
            None,
        );
        active.remove(&protected);
        assert_eq!(
            state.admit(&protected, false, due, &active),
            Admission::NotDue
        );
        // A new operation on the same job has independent retry metadata.
        let mut replacement = jobs[0].clone();
        replacement.operation_id = "replacement".into();
        let replacement_key = Key {
            operation: replacement.operation_id.clone(),
            kind,
        };
        assert_eq!(
            state.admit(&replacement_key, false, due, &active),
            Admission::Ready
        );
        assert!(
            state.records.contains_key(&protected),
            "replacement cannot reset old backoff"
        );
    }
    let logs = std::fs::read_to_string(log.path()).unwrap();
    assert!(
        logs.lines()
            .any(|line| line.contains("DEBUG") && line.contains("due inactive record evicted"))
    );
    assert!(logs.contains("limit_records=256"));
    assert!(!logs.contains("next-operation"));
}

#[tokio::test]
async fn occupied_observation_lanes_report_once_per_pass_and_preserve_pending_work() {
    if crate::test_log_capture::run_in_child(
        "rotation::funding::scheduler::tests::occupied_observation_lanes_report_once_per_pass_and_preserve_pending_work",
    ) {
        return;
    }
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(log.reopen().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let dir = tempfile::tempdir().unwrap();
    let mut raw = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut raw,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let job = raw.funding_jobs().unwrap().remove(0);
    let (store, actor) = StoreHandle::spawn(raw);
    let (statuses, _status_events) = mpsc::unbounded_channel();
    let (started, _source_events) = mpsc::unbounded_channel();
    let reads = Reads {
        credits: Arc::new(Semaphore::new(0)),
        credit_calls: Arc::new(AtomicUsize::new(0)),
        statuses,
        status_gates: Default::default(),
        failed_job: Default::default(),
        processing: false,
        quotes: None,
    };
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: reads.clone(),
            gate: Arc::new(Semaphore::new(0)),
            started,
        },
        60,
    );
    let lease = Arc::new(store.funding_owner().lock_owned().await);
    let clock = TickClock {
        epoch: 1000,
        started: tokio::time::Instant::now(),
    };
    let mut flight = InFlight::new();
    // Joining an existing quote is normal coalescing, even though the same
    // prerequisite remains pending until that observation finishes.
    let quote_key = Key {
        operation: job.operation_id.clone(),
        kind: Kind::Quote,
    };
    flight.active.insert(quote_key.clone());
    let mut duplicate = VecDeque::from([Pending::QuotePrerequisite(job.clone())]);
    worker.dispatch_pending(
        &mut duplicate,
        &mut flight,
        &reads,
        &lease,
        &clock,
        &CancellationToken::new(),
    );
    assert_eq!(duplicate.len(), 1);
    assert!(std::fs::read_to_string(log.path()).unwrap().is_empty());
    flight.active.remove(&quote_key);
    flight.credit_active = CREDIT_READS;
    flight.status_active = STATUS_READS;
    flight.quote_active = QUOTE_READS;
    flight.source_active = true;
    let mut pending: VecDeque<_> = [Kind::Credit, Kind::Status, Kind::Source, Kind::Quote]
        .into_iter()
        .map(|lane| match lane {
            Kind::Credit => Pending::Credit(job.clone(), false),
            Kind::Source => Pending::Source(job.clone(), false),
            Kind::Quote => Pending::QuotePrerequisite(job.clone()),
            Kind::Status => Pending::Status(FundingStatusRequest {
                id: job.id.clone(),
                operation_id: job.operation_id.clone(),
                pool_name: job.pool_name.clone(),
                wallet_id: job.wallet_id.clone(),
            }),
        })
        .collect();
    worker.dispatch_pending(
        &mut pending,
        &mut flight,
        &reads,
        &lease,
        &clock,
        &CancellationToken::new(),
    );
    assert_eq!(pending.len(), 4);
    assert!(flight.reads.is_empty());
    assert_eq!(reads.credit_calls.load(Ordering::SeqCst), 0);
    let logs = std::fs::read_to_string(log.path()).unwrap();
    let diagnostics: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("Funding observation capacity reached"))
        .collect();
    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].contains("DEBUG"));
    for field in [
        "credit_deferred=true",
        "status_deferred=true",
        "source_deferred=true",
        "quote_deferred=true",
    ] {
        assert!(diagnostics[0].contains(field));
    }
    assert!(!logs.contains(&job.operation_id));
    flight.credit_active = 0;
    pending.clear();
    for index in 0..RECORDS {
        let mut existing = job.clone();
        existing.operation_id = format!("retained-{index}");
        let key = Key {
            operation: existing.operation_id.clone(),
            kind: Kind::Credit,
        };
        assert_eq!(
            lease
                .state
                .lock()
                .unwrap()
                .admit(&key, false, clock.now(), &flight.active),
            Admission::Ready
        );
        flight.active.insert(key);
    }
    pending.push_back(Pending::Credit(job.clone(), false));
    worker.dispatch_pending(
        &mut pending,
        &mut flight,
        &reads,
        &lease,
        &clock,
        &CancellationToken::new(),
    );
    assert_eq!(pending.len(), 1);
    assert!(flight.reads.is_empty());
    assert_eq!(reads.credit_calls.load(Ordering::SeqCst), 0);
    let logs = std::fs::read_to_string(log.path()).unwrap();
    assert!(logs.lines().any(|line| line.contains("DEBUG")
        && line.contains("metadata_deferred=true")
        && line.contains("metadata_capacity_per_kind=256")));
    assert!(!logs.contains(&job.operation_id));

    // A not-due inventory copy can be rediscovered; it must not occupy the
    // bounded page the way metadata saturation does.
    let mut delayed = job.clone();
    delayed.operation_id = "retained-0".into();
    let delayed_key = Key {
        operation: delayed.operation_id.clone(),
        kind: Kind::Credit,
    };
    flight.active.remove(&delayed_key);
    lease.state.lock().unwrap().complete(
        (&delayed.id, &delayed.operation_id),
        Kind::Credit,
        clock.now(),
        RetrySchedule::Poll(60, false),
        None,
        None,
    );
    pending.clear();
    pending.push_back(Pending::Credit(delayed, false));
    worker.dispatch_pending(
        &mut pending,
        &mut flight,
        &reads,
        &lease,
        &clock,
        &CancellationToken::new(),
    );
    assert!(pending.is_empty());
    assert!(flight.reads.is_empty());

    // A completed prerequisite is different: both metadata pressure and a
    // not-due quote must retain the exact handoff without starting HTTP.
    flight.quote_active = 0;
    for index in 0..RECORDS {
        let key = Key {
            operation: format!("retained-quote-{index}"),
            kind: Kind::Quote,
        };
        assert_eq!(
            lease
                .state
                .lock()
                .unwrap()
                .admit(&key, false, clock.now(), &flight.active),
            Admission::Ready
        );
        flight.active.insert(key);
    }
    let request = quote(&job);
    flight.quote_pending = Some((job.clone(), request.clone()));
    worker.dispatch_quote(
        &mut flight,
        &reads,
        &lease,
        &clock,
        &CancellationToken::new(),
    );
    let retained = flight.quote_pending.as_ref().unwrap();
    assert_eq!(retained.0.operation_id, job.operation_id);
    assert_eq!(
        serde_json::to_value(&retained.1).unwrap(),
        serde_json::to_value(&request).unwrap()
    );
    assert!(flight.reads.is_empty());
    assert_eq!(flight.quote_active, 0);
    {
        let mut state = lease.state.lock().unwrap();
        state.records.remove(&Key {
            operation: "retained-quote-0".into(),
            kind: Kind::Quote,
        });
        assert_eq!(
            state.admit(&quote_key, false, clock.now(), &flight.active),
            Admission::Ready
        );
        state.complete(
            (&job.id, &job.operation_id),
            Kind::Quote,
            clock.now(),
            RetrySchedule::Poll(60, false),
            None,
            None,
        );
    }
    worker.dispatch_quote(
        &mut flight,
        &reads,
        &lease,
        &clock,
        &CancellationToken::new(),
    );
    let retained = flight.quote_pending.as_ref().unwrap();
    assert_eq!(retained.0.operation_id, job.operation_id);
    assert_eq!(
        serde_json::to_value(&retained.1).unwrap(),
        serde_json::to_value(&request).unwrap()
    );
    assert!(flight.reads.is_empty());
    assert_eq!(flight.quote_active, 0);
    drop(lease);
    drop(worker);
    drop(store);
    actor.await.unwrap();
}

#[tokio::test]
async fn obsolete_completions_cannot_mutate_a_replacement_operation() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut state,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let old = state.funding_jobs().unwrap().remove(0);
    state
        .close_unprepared_funding_for_operation(&old.id, &old.operation_id)
        .unwrap();
    state
        .reauthorize_closed_funding_for_operation(&old.id, &old.operation_id)
        .unwrap();
    let replacement = state.funding_job(&old.id).unwrap().unwrap();
    assert_ne!(old.operation_id, replacement.operation_id);
    let (store, actor) = StoreHandle::spawn(state);
    let (statuses, _status_events) = mpsc::unbounded_channel();
    let (started, _source_events) = mpsc::unbounded_channel();
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: Arc::new(Semaphore::new(0)),
                credit_calls: Default::default(),
                statuses,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: false,
                quotes: None,
            },
            gate: Arc::new(Semaphore::new(0)),
            started,
        },
        1,
    );
    let lease = Arc::new(store.funding_owner().lock_owned().await);
    for (kind, result) in [
        (Kind::Quote, Ok(Observation::Quote(quote(&old)))),
        (Kind::Source, Ok(Observation::Prerequisite(quote(&old)))),
        (Kind::Credit, Ok(Observation::None)),
        (
            Kind::Source,
            Err(anyhow::anyhow!("obsolete source failure")),
        ),
    ] {
        assert!(
            worker
                .publish_observation(
                    &lease,
                    Completion {
                        result,
                        job: old.clone(),
                        kind,
                    },
                    &TickClock {
                        epoch: 1000,
                        started: tokio::time::Instant::now(),
                    }
                )
                .await
                .unwrap()
                .is_none()
        );
    }
    // Status keeps its captured request even after the current source ID changes.
    let request = FundingStatusRequest {
        id: old.id.clone(),
        operation_id: old.operation_id.clone(),
        pool_name: old.pool_name.clone(),
        wallet_id: old.wallet_id.clone(),
    };
    let key = Key {
        operation: old.operation_id.clone(),
        kind: Kind::Status,
    };
    assert_eq!(
        lease
            .state
            .lock()
            .unwrap()
            .admit(&key, false, 1000, &BTreeSet::new()),
        Admission::Ready
    );
    worker
        .publish_status(
            &lease,
            request,
            Ok(SwapStatus::Success.into()),
            &TickClock {
                epoch: 1000,
                started: tokio::time::Instant::now(),
            },
        )
        .await
        .unwrap();
    let old_operation = old.operation_id.clone();
    store
        .call(move |s| {
            let current = s.funding_job(&old.id)?.unwrap();
            assert_eq!(current.operation_id, replacement.operation_id);
            assert!(!current.quoted && !current.complete);
            assert_eq!(current.next_poll, 0);
            let facts = s.funding_facts(&current.id, &current.operation_id)?;
            assert!(!facts.accepted_quote);
            assert_eq!(facts.source_attempts, 0);
            assert!(!facts.preparation_accepted && !facts.source_pending);
            Ok(())
        })
        .await
        .unwrap();
    {
        let state = lease.state.lock().unwrap();
        assert_eq!(state.records.len(), 1);
        let rejected = &state.records[&Key {
            operation: old_operation,
            kind: Kind::Status,
        }];
        assert!(rejected.error.is_some());
        assert!(rejected.due >= 1060);
    }
    drop(lease);
    drop(worker);
    drop(store);
    actor.await.unwrap();
}

#[tokio::test]
async fn operation_rollover_after_inventory_capture_keeps_scheduler_and_siblings_running() {
    for lane in [Kind::Credit, Kind::Status, Kind::Source, Kind::Quote] {
        for refresh in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut state = Store::create(
                &dir.path().join("state"),
                &dir.path().join("key"),
                1,
                b"fixture",
            )
            .unwrap();
            crate::rotation::store::test_support::declare_two_reserves(
                &mut state,
                "pool",
                "5",
                Some(alloy_primitives::U256::from(1_000_000)),
                0,
            )
            .unwrap();
            let jobs = state.funding_jobs().unwrap();
            let old = jobs[0].clone();
            let sibling = jobs[1].clone();
            state
                .save_fixture_quote(&old, &serde_json::to_vec(&quote(&old)).unwrap())
                .unwrap();
            submitted(&mut state, &sibling);
            let treasury = state.id().to_owned();
            let (store, actor) = StoreHandle::spawn(state);
            let (statuses, mut status_events) = mpsc::unbounded_channel();
            let (started, _source_events) = mpsc::unbounded_channel();
            let credits = Arc::new(AtomicUsize::new(0));
            let mut worker = FundingWorker::new(
                store.clone(),
                Source {
                    store: store.clone(),
                    reads: Reads {
                        credits: Arc::new(Semaphore::new(64)),
                        credit_calls: credits.clone(),
                        statuses,
                        status_gates: Default::default(),
                        failed_job: Default::default(),
                        processing: false,
                        quotes: None,
                    },
                    gate: Arc::new(Semaphore::new(64)),
                    started,
                },
                1,
            );
            let (captured, captured_rx) = tokio::sync::oneshot::channel();
            let (resume, resume_rx) = tokio::sync::oneshot::channel();
            worker.inventory_test_hook = Some(Arc::new(InventoryTestHook {
                lane,
                barrier: Mutex::new(Some((captured, resume_rx))),
            }));
            let running = tokio::spawn({
                let worker = worker.clone();
                async move { worker.tick(1000).await }
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), captured_rx)
                .await
                .unwrap()
                .unwrap();
            // The same store owner commits the transitions used by source
            // recovery/refresh while the scheduler owns an older inventory page.
            let target = old.clone();
            let replacement = store
                .call(move |s| {
                    if refresh {
                        s.refresh_unprepared_quote_for_operation(&target.id, &target.operation_id)?;
                    } else {
                        s.close_unprepared_funding_for_operation(&target.id, &target.operation_id)?;
                        s.reauthorize_closed_funding_for_operation(
                            &target.id,
                            &target.operation_id,
                        )?;
                    }
                    Ok(s.funding_job(&target.id)?.unwrap().operation_id)
                })
                .await
                .unwrap();
            assert_ne!(replacement, old.operation_id);
            resume.send(()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), running)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(status_events.try_recv().unwrap(), sibling.id);
            // Only the accepted sibling can receive credit; neither the old
            // unprepared quote nor its replacement has disclosed source work.
            assert_eq!(credits.load(Ordering::SeqCst), 1);
            // Reuse the actual owner after the raced pass. Any new work must
            // bind to the replacement; captured stale work cannot prepare/send.
            worker.tick(2000).await.unwrap();
            assert_eq!(credits.load(Ordering::SeqCst), 2);
            let old_check = old.clone();
            let sibling_check = sibling.clone();
            let expected = replacement.clone();
            store
                .call(move |s| {
                    let current = s.funding_job(&old_check.id)?.unwrap();
                    assert_eq!(current.operation_id, expected);
                    assert!(current.quoted && current.source_status.is_none());
                    let facts = s.funding_facts(&current.id, &current.operation_id)?;
                    assert!(facts.accepted_quote);
                    assert!(!facts.provider_success && !facts.initial_credit_recorded);
                    assert!(facts.source_submission.is_none());
                    assert_eq!(facts.source_attempts, 0);
                    assert!(!facts.preparation_accepted && !facts.source_pending);
                    assert!(
                        s.funding_facts(&sibling_check.id, &sibling_check.operation_id)?
                            .provider_success
                    );
                    let operations = s.status()?.treasury_operations;
                    assert_eq!(operations.len(), 1);
                    assert_eq!(operations[0].operation_id, sibling_check.operation_id);
                    assert_eq!(operations[0].attempts, 1);
                    Ok(())
                })
                .await
                .unwrap();
            drop(worker);
            drop(store);
            actor.await.unwrap();
            let reopened = Store::open(
                &dir.path().join("state"),
                &dir.path().join("key"),
                &treasury,
            )
            .unwrap();
            assert_eq!(
                reopened.funding_job(&old.id).unwrap().unwrap().operation_id,
                replacement
            );
            assert_eq!(reopened.status().unwrap().treasury_operations.len(), 1);
        }
    }
}

fn prepared(store: &mut Store, job: &FundingJob) {
    prepare_quote(store, job, quote(job));
}
fn prepare_quote(store: &mut Store, job: &FundingJob, quote: Quote) {
    store
        .save_fixture_quote(job, &serde_json::to_vec(&quote).unwrap())
        .unwrap();
    store
        .require_preparation_authority(
            &job.operation_id,
            Some(&crate::rotation::transaction::ManagedFundingAuthority {
                job_id: job.id.clone(),
                auto_fund: true,
            }),
        )
        .unwrap();
    store
        .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
        .unwrap();
    let revision = store.snapshot().unwrap().0;
    store
        .prepare_with_facts(
            &job.operation_id,
            revision,
            b"next",
            crate::rotation::store::test_support::transaction_raw(100).as_slice(),
            Some(TransactionFacts {
                txid: crate::rotation::store::test_support::transaction_txid(100),
                expiry_height: 100,
                amount_zatoshis: 50,
                fee_zatoshis: 10,
                deadline: Some(u64::MAX),
            }),
        )
        .unwrap();
}

fn submitted(store: &mut Store, job: &FundingJob) {
    submit_quote(store, job, quote(job));
}
pub(super) fn submit_quote(store: &mut Store, job: &FundingJob, quote: Quote) {
    prepare_quote(store, job, quote);
    store
        .request_broadcast(&job.operation_id, now().unwrap(), 1, false)
        .unwrap();
    store
        .finish_funding_if_proven(&job.id, &job.operation_id)
        .map(|_| ())
        .unwrap();
}

#[tokio::test]
async fn inventory_settles_legacy_success_before_held_credit_or_no_eligible_lanes() {
    for completed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let mut state = Store::create(&path, &dir.path().join("key"), 1, b"fixture").unwrap();
        crate::rotation::store::test_support::declare_two_reserves(
            &mut state,
            "legacy",
            "5",
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
        let job = state.funding_jobs().unwrap().remove(0);
        submitted(&mut state, &job);
        let raw = state.prepared_bytes(&job.operation_id).unwrap();
        if completed {
            state
                .record_destination_readiness(&job.id, "1", "credit", 1)
                .unwrap();
        }
        // Reproduce already-persisted SUCCESS from the prior implementation,
        // without using the new status writer that immediately closes source work.
        let db = rusqlite::Connection::open(path.join("state.sqlite")).unwrap();
        db.execute(
            "UPDATE funding_progress SET provider_success=1 WHERE job_id=?1",
            [&job.id],
        )
        .unwrap();
        if completed {
            db.execute(
                "UPDATE funding_jobs SET state='COMPLETE' WHERE id=?1",
                [&job.id],
            )
            .unwrap();
            db.execute(
                "UPDATE funding_progress SET phase='\"COMPLETE\"' WHERE job_id=?1",
                [&job.id],
            )
            .unwrap();
        }
        state.disable_pool("legacy").unwrap();
        assert!(state.operation_pending(&job.operation_id).unwrap());
        assert!(state.input_exclusions().unwrap().blocks_spendability());
        let (store, actor) = StoreHandle::spawn(state);
        let (started, mut source_events) = mpsc::unbounded_channel();
        let (statuses, mut status_events) = mpsc::unbounded_channel();
        let credits = Arc::new(Semaphore::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let worker = FundingWorker::new(
            store.clone(),
            Source {
                store: store.clone(),
                gate: Arc::new(Semaphore::new(0)),
                started,
                reads: Reads {
                    credits: credits.clone(),
                    credit_calls: calls.clone(),
                    statuses,
                    status_gates: Default::default(),
                    failed_job: Default::default(),
                    processing: true,
                    quotes: None,
                },
            },
            60,
        );
        let running = tokio::spawn({
            let worker = worker.clone();
            async move { worker.tick(1000).await }
        });
        if !completed {
            wait_until(|| calls.load(Ordering::SeqCst) == 1).await;
            assert!(
                !running.is_finished(),
                "the original credit read is still progressing"
            );
        } else {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !running.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "completed credited work has no observation lane"
            );
        }
        let operation = job.operation_id.clone();
        let expected = raw.clone();
        store
            .call(move |s| {
                assert!(!s.operation_pending(&operation)?);
                assert_eq!(s.prepared_bytes(&operation)?, expected);
                let original = s.operation(&operation)?;
                assert_eq!(original.attempts, 1);
                assert_eq!(original.submission, "BROADCAST_REQUESTED");
                assert!(!s.input_exclusions()?.blocks_spendability());
                // Independent treasury work can obtain its existing acceptance fence
                // while the successful swap's credit read remains held.
                s.accept_preparation("independent-calculation", None, 1, None)?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(
            source_events.try_recv().is_err(),
            "fulfilled work must not borrow the source backend"
        );
        assert!(
            status_events.try_recv().is_err(),
            "fulfilled work needs no provider poll"
        );
        if !completed {
            credits.add_permits(1);
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(!completed));
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM outgoing", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(db);
        drop(worker);
        drop(store);
        actor.await.unwrap();
    }
}

#[tokio::test]
async fn completion_storage_failure_is_fatal() {
    {
        let dir = tempfile::tempdir().unwrap();
        let mut state = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        crate::rotation::store::test_support::declare_two_reserves(
            &mut state,
            "pool",
            "5",
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
        let job = state.funding_jobs().unwrap().remove(0);
        state
            .record_destination_readiness(&job.id, &job.target, "fixture", 100)
            .unwrap();
        state
            .close_unprepared_funding_for_operation(&job.id, &job.operation_id)
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_completion BEFORE UPDATE OF state ON funding_jobs
             BEGIN SELECT RAISE(ABORT,'fixture storage failure'); END;
             CREATE TRIGGER reject_health BEFORE UPDATE OF next_poll ON funding_progress
             BEGIN SELECT RAISE(ABORT,'fixture health failure'); END;",
        )
        .unwrap();
        drop(db);
        let (store, actor) = StoreHandle::spawn(state);
        let (statuses, _status_events) = mpsc::unbounded_channel();
        let (started, _source_events) = mpsc::unbounded_channel();
        let worker = FundingWorker::new(
            store.clone(),
            Source {
                store: store.clone(),
                reads: Reads {
                    credits: Arc::new(Semaphore::new(0)),
                    credit_calls: Default::default(),
                    statuses,
                    status_gates: Default::default(),
                    failed_job: Default::default(),
                    processing: false,
                    quotes: None,
                },
                gate: Arc::new(Semaphore::new(0)),
                started,
            },
            1,
        );
        let lease = Arc::new(store.funding_owner().lock_owned().await);
        {
            let mut state = lease.state.lock().unwrap();
            state.admit(
                &Key {
                    operation: job.operation_id.clone(),
                    kind: Kind::Source,
                },
                false,
                900,
                &BTreeSet::new(),
            );
            state.complete(
                (&job.id, &job.operation_id),
                Kind::Source,
                900,
                RetrySchedule::Poll(1, false),
                Some("funding_quote_failed; fixture outage".into()),
                None,
            );
        }
        for kind in [Kind::Credit, Kind::Status, Kind::Source, Kind::Quote] {
            let key = Key {
                operation: job.operation_id.clone(),
                kind,
            };
            lease
                .state
                .lock()
                .unwrap()
                .admit(&key, false, 1000, &BTreeSet::new());
            let clock = TickClock {
                epoch: 1000,
                started: tokio::time::Instant::now(),
            };
            let result = if kind == Kind::Status {
                let result = worker
                    .publish_status(
                        &lease,
                        FundingStatusRequest {
                            id: job.id.clone(),
                            operation_id: job.operation_id.clone(),
                            pool_name: job.pool_name.clone(),
                            wallet_id: job.wallet_id.clone(),
                        },
                        Err(anyhow::anyhow!("fixture status outage")),
                        &clock,
                    )
                    .await;
                // Even failed optional current-job health publication cannot
                // erase this exact accepted request's completed retry floor.
                let state = lease.state.lock().unwrap();
                assert!(state.records[&key].due >= 1060);
                assert_eq!(state.records[&key].streak, 1);
                result
            } else {
                worker
                    .publish_observation(
                        &lease,
                        Completion {
                            job: job.clone(),
                            kind,
                            result: Ok(if kind == Kind::Source {
                                Observation::Prerequisite(quote(&job))
                            } else {
                                Observation::None
                            }),
                        },
                        &clock,
                    )
                    .await
                    .map(|_| ())
            };
            assert!(result.err().unwrap().is::<rusqlite::Error>());
        }
        drop(lease);
        drop(worker);
        drop(store);
        actor.await.unwrap();
    }
}
async fn wait_until(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !predicate() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn saturated_inventory_survives_blocked_reads_and_cancelled_waiter() {
    async fn wait_for_published_cooldowns(
        store: &StoreHandle,
        first_accepted: &str,
        target: &str,
        epoch: u64,
        reopened: bool,
        allowance: std::time::Duration,
    ) {
        tokio::time::timeout(allowance, async {
            loop {
                let target = target.to_owned();
                let first_accepted = first_accepted.to_owned();
                let ready = store
                    .call(move |store| {
                        let jobs = store.funding_jobs()?;
                        // The target's earlier status publication is not a credit ACK.
                        let credits = jobs
                            .iter()
                            .filter(|job| {
                                job.id >= first_accepted
                                    && job.id != target
                                    && job.next_poll > epoch
                            })
                            .count();
                        let sources = jobs
                            .iter()
                            .filter(|job| {
                                job.id < first_accepted
                                    && job.quoted
                                    && job.source_status.is_none()
                                    && if reopened {
                                        // These jobs started Quoted: await actual prepare
                                        // failure, not reporting left by the first pass.
                                        job.next_poll > epoch
                                            && job.error_streak > 0
                                            && job.last_error.as_deref().is_some_and(|error| {
                                                error.starts_with("funding_prepare_waiting")
                                            })
                                    } else {
                                        // Quote dispatch follows prerequisite State::complete
                                        // and health publication. A once-pass need not select
                                        // the later prepare step from its Source inventory.
                                        job.next_poll > 0
                                    }
                            })
                            .count();
                        // One slot can belong to the target. This completed tranche
                        // supplies more expired records than the extra inventory needs.
                        Ok(credits >= RECORDS - 1 && sources >= RECORDS - 1)
                    })
                    .await
                    .unwrap();
                if ready {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    for i in 0..(RECORDS + 4) {
        crate::rotation::store::test_support::declare_two_reserves(
            &mut store,
            &format!("pool{i}"),
            "5",
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
    }
    // The scheduler reads jobs in ID order. After restart, preparation checks
    // must run before accepted jobs fill the credit slots. The test waits for
    // those checks to finish before it advances the cooldown clock.
    let mut unsubmitted = store.funding_jobs().unwrap();
    unsubmitted.sort_by(|a, b| a.id.cmp(&b.id));
    let jobs = unsubmitted.split_off(unsubmitted.len() / 2);
    assert!(unsubmitted.len() > RECORDS);
    assert!(jobs.len() > RECORDS);
    let first_accepted = &jobs[0].id;
    let target = jobs.last().unwrap().clone();
    for job in &jobs {
        submitted(&mut store, job);
        if job.id != target.id {
            store.confirm_spend(&job.operation_id).unwrap();
            store
                .record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 900)
                .unwrap();
        }
    }
    let store_id = store.id().to_owned();
    let (store, actor) = StoreHandle::spawn(store);
    let (status_tx, mut status_rx) = mpsc::unbounded_channel();
    let (source_tx, mut source_rx) = mpsc::unbounded_channel();
    let credits = Arc::new(Semaphore::new(0));
    let source_gate = Arc::new(Semaphore::new(0));
    let credit_calls = Arc::new(AtomicUsize::new(0));
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: credits.clone(),
                credit_calls: credit_calls.clone(),
                statuses: status_tx,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: false,
                quotes: None,
            },
            gate: source_gate.clone(),
            started: source_tx,
        },
        1,
    );
    let waiter = tokio::spawn({
        let worker = worker.clone();
        async move { worker.tick(1000).await }
    });
    let first_source = tokio::time::timeout(std::time::Duration::from_secs(5), source_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let observed = tokio::time::timeout(std::time::Duration::from_secs(5), status_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed, target.id);
    wait_until(|| credit_calls.load(Ordering::SeqCst) == 4).await;
    let id = target.id.clone();
    let operation = target.operation_id.clone();
    // Wait for the status callback to commit while every credit lane remains parked.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (id, operation) = (id.clone(), operation.clone());
            if store
                .call(move |s| Ok(s.funding_facts(&id, &operation)?.provider_success))
                .await
                .unwrap()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    waiter.abort();
    let _ = waiter.await;
    let error = worker.tick(1001).await.unwrap_err();
    assert!(error.is::<AlreadyOwned>());
    assert_eq!(credit_calls.load(Ordering::SeqCst), 4);
    source_gate.add_permits(unsubmitted.len() + 1);
    credits.add_permits(jobs.len());
    // Health publication follows State::complete; callback counters do not
    // anchor cooldowns. Keep the existing fixture allowance for the large Store
    // publication tranche and final drain, never as a deadline for runtime work.
    let rollover_allowance = std::time::Duration::from_secs(OBSERVATION_POLL_SECONDS + 15);
    wait_for_published_cooldowns(
        &store,
        first_accepted,
        &target.id,
        1000,
        false,
        rollover_allowance,
    )
    .await;
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(
        OBSERVATION_POLL_SECONDS + worker.poll_seconds,
    ))
    .await;
    tokio::time::resume();
    // Quote handoffs make Source records immediately evictable. Any remaining
    // Quote completion may cross its own short cadence on running time.
    tokio::time::timeout(rollover_allowance, async {
        loop {
            if let Ok(lease) = store.funding_owner().try_lock_owned() {
                drop(lease);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(credit_calls.load(Ordering::SeqCst), jobs.len());
    let target_started_before_success = first_source == target.id;
    let mut source_jobs = vec![first_source];
    while let Ok(id) = source_rx.try_recv() {
        source_jobs.push(id);
    }
    source_jobs.sort();
    let mut expected_sources: Vec<_> = unsubmitted.iter().map(|job| job.id.clone()).collect();
    if target_started_before_success {
        // A callback already accepted before SUCCESS may finish; the latch
        // suppresses only source work that has not started yet.
        expected_sources.push(target.id.clone());
    }
    expected_sources.sort();
    assert_eq!(
        source_jobs, expected_sources,
        "every unsubmitted source progresses; bound SUCCESS closes the target source without another callback"
    );
    let id = target.id.clone();
    let operation = target.operation_id.clone();
    let facts = store
        .call(move |s| s.funding_facts(&id, &operation))
        .await
        .unwrap();
    assert!(facts.provider_success);
    assert_eq!(facts.source_attempts, 1);
    assert!(!facts.initial_credit_recorded);
    drop(worker);
    drop(store);
    actor.await.unwrap();
    let reopened = Store::open(
        &dir.path().join("state"),
        &dir.path().join("key"),
        &store_id,
    )
    .unwrap();
    let facts = reopened
        .funding_facts(&target.id, &target.operation_id)
        .unwrap();
    assert!(facts.provider_success);
    assert_eq!(facts.source_attempts, 1);
    assert!(!facts.status_needed());
    // A fresh worker ignores old aggregate reporting. Move the synthetic epoch
    // beyond that reporting so only this pass can acknowledge new completions.
    let reopened_epoch = reopened
        .funding_jobs()
        .unwrap()
        .iter()
        .map(|job| job.next_poll)
        .max()
        .unwrap()
        .checked_add(1)
        .unwrap();
    let (store, actor) = StoreHandle::spawn(reopened);
    let (statuses, mut observed_status) = mpsc::unbounded_channel();
    let (started, _source_events) = mpsc::unbounded_channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let reopened_worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: Arc::new(Semaphore::new(jobs.len())),
                credit_calls: calls.clone(),
                statuses,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: false,
                quotes: None,
            },
            gate: Arc::new(Semaphore::new(jobs.len())),
            started,
        },
        1,
    );
    let reopened_waiter = tokio::spawn({
        let worker = reopened_worker.clone();
        async move { worker.tick(reopened_epoch).await }
    });
    wait_for_published_cooldowns(
        &store,
        first_accepted,
        &target.id,
        reopened_epoch,
        true,
        rollover_allowance,
    )
    .await;
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(
        OBSERVATION_POLL_SECONDS + reopened_worker.poll_seconds,
    ))
    .await;
    tokio::time::resume();
    tokio::time::timeout(rollover_allowance, reopened_waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), jobs.len());
    assert!(observed_status.try_recv().is_err());
    let facts = store
        .call(move |s| s.funding_facts(&target.id, &target.operation_id))
        .await
        .unwrap();
    assert!(facts.provider_success);
    assert_eq!(facts.source_attempts, 1);
    drop(reopened_worker);
    drop(store);
    actor.await.unwrap();
}

#[tokio::test]
async fn reverse_status_completion_and_operation_backoff_survive_independent_source_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut store,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let mut jobs = store.funding_jobs().unwrap();
    jobs.sort_by(|a, b| a.id.cmp(&b.id));
    submitted(&mut store, &jobs[0]);
    // Source ownership remains singleton: this first source is canonically
    // confirmed before another operation receives prepared bytes.
    store.confirm_spend(&jobs[0].operation_id).unwrap();
    submitted(&mut store, &jobs[1]);
    let (store, actor) = StoreHandle::spawn(store);
    let gates = Arc::new(
        jobs.iter()
            .map(|job| (job.id.clone(), Arc::new(Semaphore::new(0))))
            .collect::<std::collections::BTreeMap<_, _>>(),
    );
    let fail = Arc::new(std::sync::Mutex::new(Some(jobs[0].id.clone())));
    let (status_tx, mut status_rx) = mpsc::unbounded_channel();
    let (source_tx, mut source_rx) = mpsc::unbounded_channel();
    let source_gate = Arc::new(Semaphore::new(0));
    let credits = Arc::new(AtomicUsize::new(0));
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: Arc::new(Semaphore::new(100)),
                credit_calls: credits.clone(),
                statuses: status_tx,
                status_gates: gates.clone(),
                failed_job: fail.clone(),
                processing: false,
                quotes: None,
            },
            gate: source_gate.clone(),
            started: source_tx,
        },
        1,
    );
    let task = tokio::spawn({
        let worker = worker.clone();
        async move { worker.tick(1000).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), source_rx.recv())
        .await
        .unwrap()
        .unwrap();
    gates[&jobs[1].id].add_permits(1);
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), status_rx.recv())
            .await
            .unwrap()
            .unwrap(),
        jobs[1].id
    );
    let (first, second) = (jobs[0].clone(), jobs[1].clone());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (first, second) = (first.clone(), second.clone());
            let (a, b) = store
                .call(move |s| {
                    Ok((
                        s.funding_facts(&first.id, &first.operation_id)?
                            .provider_success,
                        s.funding_facts(&second.id, &second.operation_id)?
                            .provider_success,
                    ))
                })
                .await
                .unwrap();
            assert!(!a);
            if b {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    gates[&jobs[0].id].add_permits(1);
    assert_eq!(status_rx.recv().await.unwrap(), jobs[0].id);
    source_gate.add_permits(100);
    task.await.unwrap().unwrap();
    // The failure backs off only its status observation. It neither retries at
    // the immediate tick nor prevents other source/credit work from advancing.
    worker.tick(1001).await.unwrap();
    assert!(status_rx.try_recv().is_err());
    *fail.lock().unwrap() = None;
    gates[&jobs[0].id].add_permits(1);
    worker.tick(2000).await.unwrap();
    assert_eq!(status_rx.try_recv().unwrap(), jobs[0].id);
    assert!(status_rx.try_recv().is_err());
    for job in jobs {
        let facts = store
            .call(move |s| s.funding_facts(&job.id, &job.operation_id))
            .await
            .unwrap();
        assert!(facts.provider_success);
        assert_eq!(facts.source_attempts, 1);
        assert!(!facts.initial_credit_recorded);
    }
    assert!(credits.load(Ordering::SeqCst) >= 4);
    drop(worker);
    drop(store);
    actor.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn continuous_status_cadence_keeps_rolling_while_other_lanes_stay_owned() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut store,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let mut jobs = store.funding_jobs().unwrap();
    jobs.sort_by(|a, b| a.id.cmp(&b.id));
    submitted(&mut store, &jobs[1]);
    let (store, actor) = StoreHandle::spawn(store);
    let (status_tx, mut status_rx) = mpsc::unbounded_channel();
    let (source_tx, mut source_rx) = mpsc::unbounded_channel();
    let source_gate = Arc::new(Semaphore::new(0));
    let credit_calls = Arc::new(AtomicUsize::new(0));
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: Arc::new(Semaphore::new(0)),
                credit_calls: credit_calls.clone(),
                statuses: status_tx,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: true,
                quotes: None,
            },
            gate: source_gate.clone(),
            started: source_tx,
        },
        1,
    );
    let stop = CancellationToken::new();
    let task = tokio::spawn(worker.run(stop.clone()));
    let (finished, watchdog) = std::sync::mpsc::channel::<()>();
    let watchdog = tokio::task::spawn_blocking(move || {
        watchdog.recv_timeout(std::time::Duration::from_secs(5))
    });
    tokio::select! {
        _ = watchdog => panic!("status cadence test stalled"),
        () = async {
            source_rx.recv().await.unwrap();
            assert_eq!(status_rx.recv().await.unwrap(), jobs[1].id);
            // Persisted health is written after the scheduler anchors the cooldown.
            loop {
                let id = jobs[1].id.clone();
                if store
                    .call(move |s| Ok(s.funding_job(&id)?.unwrap().next_poll > 0))
                    .await
                    .unwrap()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
            tokio::time::advance(std::time::Duration::from_millis(500)).await;
            assert!(status_rx.try_recv().is_err());
            // A successful check uses the configured second plus up to one
            // second of jitter. Let the next inventory pass see the due record.
            tokio::time::advance(std::time::Duration::from_millis(2500)).await;
            assert_eq!(status_rx.recv().await.unwrap(), jobs[1].id);
        } => {}
    }
    drop(finished);
    tokio::time::resume();
    // The unprepared sibling owns source work but has no credit work yet.
    assert_eq!(credit_calls.load(Ordering::SeqCst), 1);
    stop.cancel();
    source_gate.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let job = jobs[1].clone();
    let facts = store
        .call(move |s| s.funding_facts(&job.id, &job.operation_id))
        .await
        .unwrap();
    assert_eq!(facts.source_attempts, 1);
    assert!(!facts.provider_success);
    assert!(!facts.initial_credit_recorded);
    drop(store);
    actor.await.unwrap();
}

/// Each read announces admission and stays pending until the test supplies its
/// result. No elapsed-time assumption controls completion ordering.
#[derive(Debug)]
struct QuoteRead {
    job: String,
    finish: tokio::sync::oneshot::Sender<Result<()>>,
}

async fn event<T>(receiver: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
        .await
        .expect("scheduler event stalled")
        .expect("scheduler event channel closed")
}

#[tokio::test]
async fn quote_saturation_releases_failed_slot_and_single_pass_drains_all_reads() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    for index in 0..3 {
        crate::rotation::store::test_support::declare_two_reserves(
            &mut raw,
            &format!("pool{index}"),
            "5",
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
    }
    let mut jobs = raw.funding_jobs().unwrap();
    jobs.sort_by(|a, b| a.id.cmp(&b.id));
    let submitted_job = jobs.last().unwrap().clone();
    submitted(&mut raw, &submitted_job);
    let (store, actor) = StoreHandle::spawn(raw);
    let (statuses, mut status_events) = mpsc::unbounded_channel();
    let (started, mut source_events) = mpsc::unbounded_channel();
    let (quotes, mut quote_events) = mpsc::unbounded_channel();
    let credit_calls = Arc::new(AtomicUsize::new(0));
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: Arc::new(Semaphore::new(jobs.len())),
                credit_calls: credit_calls.clone(),
                statuses,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: false,
                quotes: Some(quotes),
            },
            gate: Arc::new(Semaphore::new(jobs.len())),
            started,
        },
        60,
    );
    let task = tokio::spawn({
        let worker = worker.clone();
        async move { worker.tick(1000).await }
    });
    let mut pending = Vec::new();
    for _ in 0..QUOTE_READS {
        pending.push(event(&mut quote_events).await);
    }
    assert_eq!(event(&mut status_events).await, submitted_job.id);
    // Unsigned quote work must not create destination balance polling.
    wait_until(|| credit_calls.load(Ordering::SeqCst) == 1).await;
    assert!(
        !task.is_finished(),
        "once must retain outstanding quote reads"
    );
    assert!(worker.tick(1000).await.unwrap_err().is::<AlreadyOwned>());
    assert!(quote_events.try_recv().is_err());

    // Complete the most recently admitted read first, with an unsigned outage.
    // Its slot must become usable while all earlier reads remain blocked.
    let failed = pending.pop().unwrap();
    let failed_id = failed.job.clone();
    failed
        .finish
        .send(Err(anyhow::anyhow!("fixture quote outage")))
        .unwrap();
    pending.push(event(&mut quote_events).await);
    let mut seen = BTreeSet::from([failed_id.clone()]);
    for read in &pending {
        assert!(seen.insert(read.job.clone()), "duplicate quote admission");
    }
    assert_eq!(seen.len(), jobs.len() - 1);
    assert!(!task.is_finished());
    for read in pending.into_iter().rev() {
        read.finish.send(Ok(())).unwrap();
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        quote_events.try_recv().is_err(),
        "single pass must not retry failed quotes"
    );
    let mut sources = BTreeSet::new();
    while let Ok(id) = source_events.try_recv() {
        assert!(sources.insert(id), "duplicate source admission");
    }
    assert_eq!(sources.len(), jobs.len());
    for job in jobs {
        let was_submitted = job.id == submitted_job.id;
        let failed = job.id == failed_id;
        store
            .call(move |s| {
                let facts = s.funding_facts(&job.id, &job.operation_id)?;
                assert_eq!(facts.accepted_quote, !failed);
                assert_eq!(facts.source_attempts, u32::from(was_submitted));
                assert_eq!(facts.provider_success, was_submitted);
                if failed {
                    let current = s.funding_job(&job.id)?.unwrap();
                    assert!(!current.quoted && !current.complete);
                    assert_eq!(current.attempts, 0);
                    assert!(current.error_streak > 0);
                    assert!(current.next_poll > 1000);
                }
                Ok(())
            })
            .await
            .unwrap();
    }
    drop(worker);
    drop(store);
    actor.await.unwrap();
}

#[tokio::test]
async fn cancellation_drains_owned_prerequisite_without_starting_quote_or_next_source() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut raw,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let jobs = raw.funding_jobs().unwrap();
    let (store, actor) = StoreHandle::spawn(raw);
    let (statuses, mut status_events) = mpsc::unbounded_channel();
    let (started, mut source_events) = mpsc::unbounded_channel();
    let (quotes, mut quote_events) = mpsc::unbounded_channel();
    let source_gate = Arc::new(Semaphore::new(0));
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: Arc::new(Semaphore::new(0)),
                credit_calls: Arc::new(AtomicUsize::new(0)),
                statuses,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: false,
                quotes: Some(quotes),
            },
            gate: source_gate.clone(),
            started,
        },
        60,
    );
    let stop = CancellationToken::new();
    let waiter = tokio::spawn({
        let worker = worker.clone();
        let stop = stop.clone();
        async move { worker.schedule(1000, stop, true).await }
    });
    let accepted = event(&mut source_events).await;
    stop.cancel();
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    assert!(worker.tick(1000).await.unwrap_err().is::<AlreadyOwned>());
    assert!(quote_events.try_recv().is_err());
    source_gate.add_permits(1);
    // Acquiring the actual owner gate proves the detached scheduler and source
    // have drained. Keep it held while inspecting forbidden follow-up effects.
    let lease = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        store.funding_owner().lock_owned(),
    )
    .await
    .unwrap();
    assert!(source_events.try_recv().is_err());
    assert!(quote_events.try_recv().is_err());
    assert!(status_events.try_recv().is_err());
    let accepted_job = jobs.iter().find(|job| job.id == accepted).unwrap();
    {
        let state = lease.state.lock().unwrap();
        let record = state
            .records
            .get(&Key {
                operation: accepted_job.operation_id.clone(),
                kind: Kind::Source,
            })
            .expect("accepted source ownership lost");
        assert!(
            record.due > 1000,
            "accepted source completion was not published"
        );
        assert!(record.error.is_none());
    }
    for job in jobs {
        store
            .call(move |s| {
                let facts = s.funding_facts(&job.id, &job.operation_id)?;
                assert!(!facts.accepted_quote);
                assert_eq!(facts.source_attempts, 0);
                let current = s.funding_job(&job.id)?.unwrap();
                assert!(!current.quoted && !current.complete);
                assert_eq!(current.attempts, 0);
                Ok(())
            })
            .await
            .unwrap();
    }
    drop(lease);
    drop(worker);
    drop(store);
    actor.await.unwrap();
}

#[tokio::test]
async fn fatal_store_error_retains_active_source_lease_and_signed_liability() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state");
    let key_path = dir.path().join("key");
    let mut raw = Store::create(&state_path, &key_path, 1, b"fixture").unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut raw,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let job = raw.funding_jobs().unwrap().remove(0);
    submitted(&mut raw, &job);
    let treasury = raw.id().to_owned();
    let (store, actor) = StoreHandle::spawn(raw);
    let (statuses, _status_events) = mpsc::unbounded_channel();
    let (started, mut source_events) = mpsc::unbounded_channel();
    let source_gate = Arc::new(Semaphore::new(0));
    let credit_gate = Arc::new(Semaphore::new(0));
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: credit_gate.clone(),
                credit_calls: Default::default(),
                statuses,
                status_gates: Arc::new(std::collections::BTreeMap::from([(
                    job.id.clone(),
                    Arc::new(Semaphore::new(0)),
                )])),
                failed_job: Default::default(),
                processing: false,
                quotes: None,
            },
            gate: source_gate.clone(),
            started,
        },
        60,
    );
    let task = tokio::spawn({
        let worker = worker.clone();
        async move { worker.tick(1000).await }
    });
    assert_eq!(event(&mut source_events).await, job.id);
    // Fail completion publication, only after mutable reconciliation owns its lease.
    let db = rusqlite::Connection::open(state_path.join("state.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER reject_completion BEFORE UPDATE ON funding_progress BEGIN SELECT RAISE(ABORT,'fixture storage failure'); END;").unwrap();
    credit_gate.add_permits(1);
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.is::<rusqlite::Error>());
    assert!(worker.tick(1001).await.unwrap_err().is::<AlreadyOwned>());
    db.execute_batch("DROP TRIGGER reject_completion").unwrap();
    drop(db);
    source_gate.add_permits(1);
    let lease = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        store.funding_owner().lock_owned(),
    )
    .await
    .unwrap();
    assert!(
        source_events.try_recv().is_err(),
        "fatal error cannot admit replacement source work"
    );
    drop(lease);
    drop(worker);
    drop(store);
    actor.await.unwrap();
    let reopened = Store::open(&state_path, &key_path, &treasury).unwrap();
    assert_eq!(
        reopened.funding_job(&job.id).unwrap().unwrap().operation_id,
        job.operation_id
    );
    assert_eq!(
        reopened
            .prepared_bytes(&job.operation_id)
            .unwrap()
            .as_slice(),
        crate::rotation::store::test_support::transaction_raw(100).as_slice()
    );
    assert!(reopened.operation_pending(&job.operation_id).unwrap());
    let operation = reopened.operation(&job.operation_id).unwrap();
    assert_eq!(operation.attempts, 1);
    assert_eq!(operation.submission, "BROADCAST_REQUESTED");
}

#[tokio::test]
async fn cancellation_drops_unsigned_quotes_without_accepting_or_retrying_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut raw,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let jobs = raw.funding_jobs().unwrap();
    let (store, actor) = StoreHandle::spawn(raw);
    let (statuses, mut status_events) = mpsc::unbounded_channel();
    let (started, mut source_events) = mpsc::unbounded_channel();
    let (quotes, mut quote_events) = mpsc::unbounded_channel();
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: Arc::new(Semaphore::new(0)),
                credit_calls: Default::default(),
                statuses,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: false,
                quotes: Some(quotes),
            },
            gate: Arc::new(Semaphore::new(jobs.len())),
            started,
        },
        60,
    );
    let stop = CancellationToken::new();
    let task = tokio::spawn({
        let worker = worker.clone();
        let stop = stop.clone();
        async move { worker.schedule(1000, stop, true).await }
    });
    let mut outstanding = Vec::new();
    for _ in &jobs {
        outstanding.push(event(&mut quote_events).await);
    }
    let mut accepted = BTreeSet::new();
    for _ in &jobs {
        assert!(accepted.insert(event(&mut source_events).await));
    }
    stop.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let lease = store
        .funding_owner()
        .try_lock_owned()
        .expect("unsigned observations must not retain owner");
    for read in outstanding {
        assert!(
            read.finish.is_closed(),
            "cancelled quote future remains alive"
        );
    }
    assert!(source_events.try_recv().is_err());
    assert!(quote_events.try_recv().is_err());
    assert!(status_events.try_recv().is_err());
    for job in jobs {
        store
            .call(move |s| {
                let facts = s.funding_facts(&job.id, &job.operation_id)?;
                assert!(!facts.accepted_quote);
                assert_eq!(facts.source_attempts, 0);
                let saved = s.funding_job(&job.id)?.unwrap();
                assert!(!saved.quoted && !saved.complete);
                assert_eq!(saved.attempts, 0);
                assert_eq!(saved.operation_id, job.operation_id);
                assert!(!facts.preparation_accepted && !facts.source_pending);
                Ok(())
            })
            .await
            .unwrap();
    }
    drop(lease);
    drop(worker);
    drop(store);
    actor.await.unwrap();
}

#[tokio::test]
async fn captured_inventory_excludes_new_rows_until_a_continuous_pass() {
    for once in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut raw = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        crate::rotation::store::test_support::declare_two_reserves(
            &mut raw,
            "initial",
            "5",
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
        let initial = raw.funding_jobs().unwrap();
        submitted(&mut raw, &initial[0]);
        raw.confirm_spend(&initial[0].operation_id).unwrap();
        let (store, actor) = StoreHandle::spawn(raw);
        let (statuses, mut status_events) = mpsc::unbounded_channel();
        let (started, mut source_events) = mpsc::unbounded_channel();
        let credits = Arc::new(AtomicUsize::new(0));
        let source_gate = Arc::new(Semaphore::new(if once { initial.len() } else { 0 }));
        let mut worker = FundingWorker::new(
            store.clone(),
            Source {
                store: store.clone(),
                reads: Reads {
                    credits: Arc::new(Semaphore::new(64)),
                    credit_calls: credits.clone(),
                    statuses,
                    status_gates: Default::default(),
                    failed_job: Default::default(),
                    processing: true,
                    quotes: None,
                },
                gate: source_gate.clone(),
                started,
            },
            1,
        );
        let (captured, captured_rx) = tokio::sync::oneshot::channel();
        let (resume, resume_rx) = tokio::sync::oneshot::channel();
        worker.inventory_test_hook = Some(Arc::new(InventoryTestHook {
            lane: Kind::Credit,
            barrier: Mutex::new(Some((captured, resume_rx))),
        }));
        let stop = CancellationToken::new();
        let task = tokio::spawn({
            let worker = worker.clone();
            let stop = stop.clone();
            async move { worker.schedule(1000, stop, once).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), captured_rx)
            .await
            .unwrap()
            .unwrap();
        let added = store
            .call(|s| {
                crate::rotation::store::test_support::declare_two_reserves(
                    s,
                    "added",
                    "5",
                    Some(alloy_primitives::U256::from(1_000_000)),
                    0,
                )?;
                let added: Vec<_> = s
                    .funding_jobs()?
                    .into_iter()
                    .filter(|job| job.pool_name == "added")
                    .collect();
                for job in &added {
                    submitted(s, job);
                    s.confirm_spend(&job.operation_id)?;
                }
                Ok(added)
            })
            .await
            .unwrap();
        resume.send(()).unwrap();
        if once {
            tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let mut observed = BTreeSet::new();
            while let Ok(id) = status_events.try_recv() {
                assert!(observed.insert(id));
            }
            assert_eq!(observed, BTreeSet::from([initial[0].id.clone()]));
            assert_eq!(credits.load(Ordering::SeqCst), 1);
            let mut sources = BTreeSet::new();
            while let Ok(id) = source_events.try_recv() {
                assert!(sources.insert(id));
            }
            assert_eq!(sources, BTreeSet::from([initial[1].id.clone()]));
        } else {
            // An occupied mutable lane cannot prevent exhausted observation lanes
            // from capturing the new upper boundary on their next pass.
            let active = event(&mut source_events).await;
            assert!(initial.iter().any(|job| job.id == active));
            let expected: BTreeSet<_> = added.iter().map(|job| job.id.clone()).collect();
            let mut seen = BTreeSet::new();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !expected.is_subset(&seen) {
                    seen.insert(event(&mut status_events).await);
                }
            })
            .await
            .expect("continuous pass failed to include new inventory");
            assert!(source_events.try_recv().is_err());
            stop.cancel();
            source_gate.add_permits(1);
            tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(source_events.try_recv().is_err());
        }
        for job in added {
            store
                .call(move |s| {
                    assert_eq!(
                        s.funding_facts(&job.id, &job.operation_id)?.source_attempts,
                        1
                    );
                    assert!(!s.operation_pending(&job.operation_id)?);
                    assert_eq!(
                        s.prepared_bytes(&job.operation_id)?.as_slice(),
                        crate::rotation::store::test_support::transaction_raw(100).as_slice()
                    );
                    Ok(())
                })
                .await
                .unwrap();
        }
        drop(worker);
        drop(store);
        actor.await.unwrap();
    }
}

#[test]
fn sibling_observations_report_current_phase_once_per_operation() {
    let mut state = State::default();
    let record = || Record {
        reported_stage: None,
        reported_status: None,
        due: 0,
        streak: 0,
        error: None,
        condition: None,
    };
    state.records.insert(
        Key {
            operation: "first".into(),
            kind: Kind::Source,
        },
        record(),
    );
    assert_eq!(
        state.report_stage("first", "quoted"),
        Some(StageReport::Initial)
    );
    // A slower sibling starts/finishes with an old snapshot, but reports the
    // same durable phase; adding its record must not cause a duplicate message.
    state.records.insert(
        Key {
            operation: "first".into(),
            kind: Kind::Credit,
        },
        record(),
    );
    assert_eq!(state.report_stage("first", "quoted"), None);
    assert_eq!(
        state.report_stage("first", "prepared"),
        Some(StageReport::Changed)
    );
    assert_eq!(state.report_stage("first", "prepared"), None);
    state.records.insert(
        Key {
            operation: "replacement".into(),
            kind: Kind::Source,
        },
        record(),
    );
    assert_eq!(
        state.report_stage("replacement", "quoted"),
        Some(StageReport::Initial)
    );
    assert_eq!(state.report_stage("first", "prepared"), None);
    // Real durable recovery changes remain visible; we do not impose a fake
    // monotonic ordering on the funding state machine just to tidy the logs.
    assert_eq!(
        state.report_stage("first", "expired"),
        Some(StageReport::Changed)
    );
}

#[tokio::test]
async fn advisory_inventory_and_post_capture_fields_preserve_sources_and_drain_siblings() {
    for (table, field, value) in [
        ("funding_progress", "phase", "'invalid'"),
        ("funding_health", "error_streak", "'invalid'"),
        ("funding_progress", "next_poll", "-1"),
    ] {
        for after_capture in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let state_path = dir.path().join("state");
            let key_path = dir.path().join("key");
            let mut raw = Store::create(&state_path, &key_path, 1, b"fixture").unwrap();
            for name in ["same_pool", "other_pool"] {
                crate::rotation::store::test_support::declare_two_reserves(
                    &mut raw,
                    name,
                    "5",
                    Some(alloy_primitives::U256::from(1_000_000)),
                    0,
                )
                .unwrap();
            }
            let jobs = raw.funding_jobs().unwrap();
            for (index, job) in jobs.iter().enumerate() {
                submitted(&mut raw, job);
                if index + 1 < jobs.len() {
                    raw.confirm_spend(&job.operation_id).unwrap();
                }
            }
            let bad = jobs[0].clone();
            let treasury = raw.id().to_owned();
            let db = rusqlite::Connection::open(state_path.join("state.sqlite")).unwrap();
            let corrupt = || {
                db.execute(
                    &format!("UPDATE {table} SET {field}={value} WHERE job_id=?1"),
                    [&bad.id],
                )
                .unwrap();
            };
            if !after_capture {
                corrupt();
            }
            let (store, actor) = StoreHandle::spawn(raw);
            let (statuses, mut status_events) = mpsc::unbounded_channel();
            let (started, mut source_events) = mpsc::unbounded_channel();
            let credit_calls = Arc::new(AtomicUsize::new(0));
            let mut worker = FundingWorker::new(
                store.clone(),
                Source {
                    store: store.clone(),
                    reads: Reads {
                        credits: Arc::new(Semaphore::new(64)),
                        credit_calls: credit_calls.clone(),
                        statuses,
                        status_gates: Default::default(),
                        failed_job: Default::default(),
                        processing: true,
                        quotes: None,
                    },
                    gate: Arc::new(Semaphore::new(64)),
                    started,
                },
                1,
            );
            let (captured, captured_rx) = tokio::sync::oneshot::channel();
            let (resume, resume_rx) = tokio::sync::oneshot::channel();
            if after_capture {
                worker.inventory_test_hook = Some(Arc::new(InventoryTestHook {
                    lane: Kind::Credit,
                    barrier: Mutex::new(Some((captured, resume_rx))),
                }));
            }
            let waiter = tokio::spawn({
                let worker = worker.clone();
                async move { worker.tick(1000).await }
            });
            if after_capture {
                captured_rx.await.unwrap();
                corrupt();
                resume.send(()).unwrap();
            }
            tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(credit_calls.load(Ordering::SeqCst), 4);
            let mut observed = BTreeSet::new();
            while let Ok(id) = source_events.try_recv() {
                assert_ne!(id, bad.id);
                observed.insert(id);
            }
            assert_eq!(observed.len(), 1);
            observed.clear();
            while let Ok(id) = status_events.try_recv() {
                observed.insert(id);
            }
            assert_eq!(observed.len(), 4);
            drop(db);
            drop(worker);
            drop(store);
            actor.await.unwrap();
            let reopened = Store::open(&state_path, &key_path, &treasury).unwrap();
            for job in &jobs {
                assert_eq!(reopened.operation(&job.operation_id).unwrap().attempts, 1);
                assert_eq!(
                    reopened.operation_pending(&job.operation_id).unwrap(),
                    job.id == jobs.last().unwrap().id
                );
                assert_eq!(
                    reopened
                        .prepared_bytes(&job.operation_id)
                        .unwrap()
                        .as_slice(),
                    crate::rotation::store::test_support::transaction_raw(100).as_slice()
                );
            }
            let page = reopened
                .funding_work_page("", reopened.funding_work_boundary().unwrap())
                .unwrap();
            assert_eq!(page.len(), 4);
            assert!(
                page.into_iter()
                    .find(|(id, _)| id == &bad.id)
                    .unwrap()
                    .1
                    .is_ok()
            );
        }
    }
}

#[tokio::test]
async fn transient_settlement_failure_leaves_sibling_status_and_retries_local_completion() {
    use crate::rotation::store::inventory::Read;
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut state,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let mut jobs = state.funding_jobs().unwrap().into_iter();
    let settling = jobs.next().unwrap();
    let sibling = jobs.next().unwrap();
    submitted(&mut state, &settling);
    state
        .record_provider_outcome(
            &settling.id,
            &settling.operation_id,
            &SwapStatus::Success,
            999,
        )
        .unwrap();
    state
        .finish_balance(
            &settling.pool_id,
            &settling.wallet_id,
            Some(alloy_primitives::U256::ONE),
        )
        .unwrap();
    assert!(!state.funding_job(&settling.id).unwrap().unwrap().complete);
    submitted(&mut state, &sibling);
    state.fail_next_inventory_read(Read::FundingSettlement, rusqlite::ffi::SQLITE_BUSY);
    let (store, actor) = StoreHandle::spawn(state);
    let (statuses, mut status_events) = mpsc::unbounded_channel();
    let (started, mut source_events) = mpsc::unbounded_channel();
    let gate = Arc::new(Semaphore::new(0));
    let worker = FundingWorker::new(
        store.clone(),
        Source {
            store: store.clone(),
            reads: Reads {
                credits: Arc::new(Semaphore::new(0)),
                credit_calls: Default::default(),
                statuses,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: true,
                quotes: None,
            },
            gate: gate.clone(),
            started,
        },
        1,
    );
    let stop = CancellationToken::new();
    let task = tokio::spawn({
        let stop = stop.clone();
        async move { worker.schedule(1000, stop, false).await }
    });
    assert_eq!(event(&mut status_events).await, sibling.id);
    assert_eq!(event(&mut source_events).await, sibling.id);
    let completed_id = settling.id.clone();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let id = completed_id.clone();
            if store
                .call(move |s| Ok(s.funding_job(&id)?.unwrap().complete))
                .await
                .unwrap()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(source_events.try_recv().is_err());
    stop.cancel();
    gate.add_permits(1);
    task.await.unwrap().unwrap();
    store
        .call(move |s| {
            assert!(!s.inventory_fault_pending());
            assert_eq!(
                s.funding_job(&settling.id)?.unwrap().operation_id,
                settling.operation_id
            );
            Ok(())
        })
        .await
        .unwrap();
    drop(store);
    actor.await.unwrap();
}

#[tokio::test]
async fn transient_funding_inventory_preserves_source_owner_and_lane_progress() {
    use crate::rotation::store::inventory::{Read, transient_read};
    for read in [Read::FundingBoundary, Read::FundingPage] {
        for once in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut raw = Store::create(
                &dir.path().join("state"),
                &dir.path().join("key"),
                1,
                b"fixture",
            )
            .unwrap();
            crate::rotation::store::test_support::declare_two_reserves(
                &mut raw,
                "pool",
                "5",
                Some(alloy_primitives::U256::from(1_000_000)),
                0,
            )
            .unwrap();
            let jobs = raw.funding_jobs().unwrap();
            submitted(&mut raw, &jobs[0]);
            raw.confirm_spend(&jobs[0].operation_id).unwrap();
            submitted(&mut raw, &jobs[1]);
            let treasury = raw.id().to_owned();
            raw.fail_next_inventory_read(read, rusqlite::ffi::SQLITE_LOCKED);
            let (store, actor) = StoreHandle::spawn(raw);
            let (statuses, mut status_events) = mpsc::unbounded_channel();
            let (started, mut source_events) = mpsc::unbounded_channel();
            let credits = Arc::new(AtomicUsize::new(0));
            let gate = Arc::new(Semaphore::new(if once { 1 } else { 0 }));
            let worker = FundingWorker::new(
                store.clone(),
                Source {
                    store: store.clone(),
                    reads: Reads {
                        credits: Arc::new(Semaphore::new(if once { 64 } else { 0 })),
                        credit_calls: credits.clone(),
                        statuses,
                        status_gates: Default::default(),
                        failed_job: Default::default(),
                        processing: true,
                        quotes: None,
                    },
                    gate: gate.clone(),
                    started,
                },
                1,
            );
            let stop = CancellationToken::new();
            let waiter = tokio::spawn({
                let worker = worker.clone();
                let stop = stop.clone();
                async move { worker.schedule(1000, stop, once).await }
            });
            if once {
                let error = tokio::time::timeout(std::time::Duration::from_secs(4), waiter)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap_err();
                assert!(transient_read(&error));
                if read == Read::FundingPage {
                    assert_eq!(source_events.try_recv().unwrap(), jobs[1].id);
                    let observed = event(&mut status_events).await;
                    assert!(jobs.iter().any(|job| job.id == observed));
                }
            } else {
                assert_eq!(event(&mut source_events).await, jobs[1].id);
                wait_until(|| credits.load(Ordering::SeqCst) >= 2).await;
                let mut first_statuses = BTreeSet::new();
                while first_statuses.len() < jobs.len() {
                    let observed = event(&mut status_events).await;
                    assert!(jobs.iter().any(|job| job.id == observed));
                    assert!(first_statuses.insert(observed));
                }
                // Health publication follows State::complete; provider outcome
                // publication alone does not establish the cooldown anchor.
                let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        let published: i64 = db
                            .query_row(
                                "SELECT count(*) FROM funding_progress WHERE next_poll>0",
                                [],
                                |row| row.get(0),
                            )
                            .unwrap();
                        if published == jobs.len() as i64 {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                drop(db);
                let before = credits.load(Ordering::SeqCst);
                while status_events.try_recv().is_ok() {}
                store
                    .call(|s| {
                        s.fail_next_inventory_read(
                            Read::FundingBoundary,
                            rusqlite::ffi::SQLITE_BUSY,
                        );
                        Ok(())
                    })
                    .await
                    .unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while store
                        .call(|s| Ok(s.inventory_fault_pending()))
                        .await
                        .unwrap()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                // Healthy status reads may already be due during real Store
                // fault recovery. Observe fresh progress after it, independently
                // of the retained source and credit acquisitions.
                while status_events.try_recv().is_ok() {}
                tokio::time::pause();
                // Cross the independent credit window too: held acquisitions
                // must not duplicate even while provider status progresses.
                tokio::time::advance(std::time::Duration::from_secs(61)).await;
                tokio::time::resume();
                let observed = event(&mut status_events).await;
                assert!(jobs.iter().any(|job| job.id == observed));
                assert_eq!(credits.load(Ordering::SeqCst), before);
                assert!(worker.tick(1001).await.unwrap_err().is::<AlreadyOwned>());
                assert!(source_events.try_recv().is_err());
                stop.cancel();
                assert!(worker.tick(1002).await.unwrap_err().is::<AlreadyOwned>());
                gate.add_permits(1);
                tokio::time::timeout(std::time::Duration::from_secs(4), waiter)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            }
            // Permanent store corruption never enters inventory retry.
            store
                .call(|s| {
                    s.fail_next_inventory_read(
                        Read::FundingBoundary,
                        rusqlite::ffi::SQLITE_CORRUPT,
                    );
                    Ok(())
                })
                .await
                .unwrap();
            let error = tokio::time::timeout(std::time::Duration::from_secs(2), worker.tick(1003))
                .await
                .unwrap()
                .unwrap_err();
            assert!(!transient_read(&error));
            drop(worker);
            drop(store);
            actor.await.unwrap();
            let reopened = Store::open(
                &dir.path().join("state"),
                &dir.path().join("key"),
                &treasury,
            )
            .unwrap();
            for job in &jobs {
                assert_eq!(
                    reopened.funding_job(&job.id).unwrap().unwrap().operation_id,
                    job.operation_id
                );
                assert_eq!(reopened.operation(&job.operation_id).unwrap().attempts, 1);
                assert_eq!(
                    reopened
                        .prepared_bytes(&job.operation_id)
                        .unwrap()
                        .as_slice(),
                    crate::rotation::store::test_support::transaction_raw(100).as_slice()
                );
            }
            assert!(reopened.operation_pending(&jobs[1].operation_id).unwrap());
        }
    }
}

struct ExitingSource {
    reads: Reads,
    owners: mpsc::UnboundedSender<tokio::task::Id>,
    first: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
struct InterruptedReads {
    reads: Reads,
    interrupt: Arc<std::sync::atomic::AtomicBool>,
    gate: Arc<Semaphore>,
    exited: mpsc::UnboundedSender<()>,
}
impl FundingObservations for InterruptedReads {
    type QuoteRequest = Quote;
    async fn quote(&self, quote: Quote) -> Result<Quote> {
        self.reads.quote(quote).await
    }
    async fn status_observation(
        &self,
        quote: Quote,
    ) -> Result<crate::rotation::near::StatusObservation> {
        self.reads.status_observation(quote).await
    }
    async fn credit_observation_until(
        &self,
        job: FundingJob,
        preparing: bool,
        stop: tokio_util::sync::CancellationToken,
    ) -> Option<crate::rotation::funding::CreditObservation> {
        if !preparing && self.interrupt.swap(false, Ordering::SeqCst) {
            return crate::credit_observation::observe(preparing, stop, async move {
                self.gate.acquire().await.unwrap().forget();
                self.exited.send(()).unwrap();
                panic!("fixture observation interrupted while source remains owned");
            })
            .await;
        }
        self.reads
            .credit_observation_until(job, preparing, stop)
            .await
    }
}
struct RetainedSource {
    source: Source,
    reads: InterruptedReads,
    owners: mpsc::UnboundedSender<tokio::task::Id>,
}
impl FundingBackend for RetainedSource {
    type Observations = InterruptedReads;
    fn observations(&self) -> InterruptedReads {
        self.owners.send(tokio::task::id()).unwrap();
        self.reads.clone()
    }
    async fn quote_prerequisite(&mut self, _: &FundingJob) -> Result<Quote> {
        panic!("unexpected new quote")
    }
    async fn prepare(&mut self, _: &FundingJob, _: &Quote) -> Result<()> {
        panic!("unexpected new calculation")
    }
    async fn submit(&mut self, _: &FundingJob) -> Result<()> {
        panic!("unexpected new submission")
    }
    async fn reconcile(&mut self, job: &FundingJob) -> Result<bool> {
        self.source.reconcile(job).await
    }
}

#[tokio::test]
async fn scheduler_replacement_waits_for_retained_source_and_preserves_backoff() {
    for stop_before_release in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut raw = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        crate::rotation::store::test_support::declare_two_reserves(
            &mut raw,
            "pool",
            "5",
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
        let jobs = raw.funding_jobs().unwrap();
        let job = jobs[0].clone();
        submitted(&mut raw, &job);
        for other in jobs.into_iter().skip(1) {
            raw.record_credit(&other.wallet_id, "1", "fixture", 100)
                .unwrap();
        }
        let (store, actor) = StoreHandle::spawn(raw);
        let (statuses, _status_events) = mpsc::unbounded_channel();
        let reads = Reads {
            credits: Arc::new(Semaphore::new(0)),
            credit_calls: Default::default(),
            statuses,
            status_gates: Arc::new(BTreeMap::from([(
                job.id.clone(),
                Arc::new(Semaphore::new(0)),
            )])),
            failed_job: Default::default(),
            processing: false,
            quotes: None,
        };
        let (started, mut sources) = mpsc::unbounded_channel();
        let source_gate = Arc::new(Semaphore::new(0));
        let interrupt_gate = Arc::new(Semaphore::new(0));
        let (exited, mut exits) = mpsc::unbounded_channel();
        let (owners, mut tasks) = mpsc::unbounded_channel();
        {
            let gate = store.funding_owner();
            let lease = gate.lock().await;
            lease.state.lock().unwrap().records.insert(
                Key {
                    operation: "backoff".into(),
                    kind: Kind::Quote,
                },
                Record {
                    reported_stage: None,
                    reported_status: None,
                    due: u64::MAX,
                    streak: 3,
                    error: Some("retained outage".into()),
                    condition: None,
                },
            );
        }
        let worker = FundingWorker::new(
            store.clone(),
            RetainedSource {
                source: Source {
                    store: store.clone(),
                    reads: reads.clone(),
                    gate: source_gate.clone(),
                    started,
                },
                reads: InterruptedReads {
                    reads,
                    interrupt: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                    gate: interrupt_gate.clone(),
                    exited,
                },
                owners,
            },
            1,
        );
        let stop = CancellationToken::new();
        let running = tokio::spawn(worker.clone().run(stop.clone()));
        let first = event(&mut tasks).await;
        assert_eq!(event(&mut sources).await, job.id);
        interrupt_gate.add_permits(1);
        event(&mut exits).await;
        assert!(worker.tick(1000).await.unwrap_err().is::<AlreadyOwned>());
        assert!(
            tasks.try_recv().is_err(),
            "retained source excludes replacement"
        );
        assert!(sources.try_recv().is_err(), "no overlapping source");
        if stop_before_release {
            stop.cancel();
        }
        // A replacement may observe the same unresolved operation again, but
        // only after the original source releases ownership. Let it drain too.
        source_gate.add_permits(2);
        if !stop_before_release {
            assert_ne!(
                first,
                event(&mut tasks).await,
                "a new scheduler must resume after release"
            );
            stop.cancel();
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let lease = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            store.funding_owner().lock_owned(),
        )
        .await
        .unwrap();
        assert!(tasks.try_recv().is_err());
        if stop_before_release {
            assert!(
                sources.try_recv().is_err(),
                "shutdown forbids replacement source"
            );
        }
        {
            let state = lease.state.lock().unwrap();
            let backoff = state
                .records
                .get(&Key {
                    operation: "backoff".into(),
                    kind: Kind::Quote,
                })
                .unwrap();
            assert_eq!(
                (backoff.due, backoff.streak, backoff.error.as_deref()),
                (u64::MAX, 3, Some("retained outage"))
            );
        }
        let operation = job.operation_id.clone();
        store
            .call(move |s| {
                assert_eq!(
                    s.prepared_bytes(&operation)?.as_slice(),
                    crate::rotation::store::test_support::transaction_raw(100).as_slice()
                );
                assert!(s.operation_pending(&operation)?);
                assert_eq!(s.operation(&operation)?.attempts, 1);
                Ok(())
            })
            .await
            .unwrap();
        drop(lease);
        drop(worker);
        drop(store);
        actor.await.unwrap();
    }
}
impl FundingBackend for ExitingSource {
    type Observations = Reads;
    fn observations(&self) -> Reads {
        self.owners.send(tokio::task::id()).unwrap();
        assert!(
            !self.first.swap(false, Ordering::SeqCst),
            "fixture owner exit"
        );
        self.reads.clone()
    }
    async fn quote_prerequisite(&mut self, _: &FundingJob) -> Result<Quote> {
        panic!("unexpected quote")
    }
    async fn prepare(&mut self, _: &FundingJob, _: &Quote) -> Result<()> {
        panic!("unexpected calculation")
    }
    async fn submit(&mut self, _: &FundingJob) -> Result<()> {
        panic!("unexpected submission")
    }
    async fn reconcile(&mut self, _: &FundingJob) -> Result<bool> {
        panic!("unexpected reconciliation")
    }
}
#[tokio::test]
async fn exited_funding_task_is_replaced_with_same_store_and_shutdown_stops_replacement() {
    for stop_before_retry in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let (store, actor) = StoreHandle::spawn(state);
        let (owners, mut tasks) = mpsc::unbounded_channel();
        let (statuses, _) = mpsc::unbounded_channel();
        let source = ExitingSource {
            reads: Reads {
                credits: Arc::new(Semaphore::new(0)),
                credit_calls: Default::default(),
                statuses,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: false,
                quotes: None,
            },
            owners,
            first: std::sync::atomic::AtomicBool::new(true),
        };
        let worker = FundingWorker::new(store.clone(), source, 1);
        let stop = CancellationToken::new();
        let running = tokio::spawn(worker.run(stop.clone()));
        let first = event(&mut tasks).await;
        if !stop_before_retry {
            let second = event(&mut tasks).await;
            assert_ne!(
                first, second,
                "real task replacement, not retained future retry"
            );
        }
        stop.cancel();
        running.await.unwrap().unwrap();
        assert!(tasks.try_recv().is_err());
        store
            .call(|s| {
                assert!(s.status()?.treasury_operations.is_empty());
                Ok(())
            })
            .await
            .unwrap();
        drop(store);
        actor.await.unwrap();
    }
}

#[path = "credit_polling_tests.rs"]
mod credit_polling;

#[path = "diagnostic_tests.rs"]
mod diagnostics;

#[test]
fn source_and_status_polling_and_failed_source_backoff_survive_local_wakes() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut raw,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let job = raw.funding_jobs().unwrap().remove(0);
    let mut state = State::default();
    let active = BTreeSet::new();
    for kind in [Kind::Source, Kind::Status, Kind::Credit, Kind::Quote] {
        let key = Key {
            operation: job.operation_id.clone(),
            kind,
        };
        assert_eq!(state.admit(&key, false, 1000, &active), Admission::Ready);
        state.complete(
            (&job.id, &job.operation_id),
            kind,
            1000,
            RetrySchedule::Poll(5, true),
            None,
            None,
        );
        let jitter = job.id.bytes().map(u64::from).sum::<u64>() % 6;
        // Quote timeout remains independent of faster successful source/status polls.
        let due =
            1000 + if matches!(kind, Kind::Credit | Kind::Quote) {
                60
            } else {
                5
            } + jitter;
        assert_eq!(state.records[&key].due, due);
        assert_eq!(
            state.admit(&key, false, due - 1, &active),
            Admission::NotDue
        );
        assert_eq!(state.admit(&key, false, due, &active), Admission::Ready);
    }
    let source = Key {
        operation: job.operation_id.clone(),
        kind: Kind::Source,
    };
    state.complete(
        (&job.id, &job.operation_id),
        Kind::Source,
        1100,
        RetrySchedule::Poll(5, false),
        Some("source observation unavailable".into()),
        None,
    );
    let due = state.records[&source].due;
    let jitter = job.id.bytes().map(u64::from).sum::<u64>() % 6;
    assert_eq!(due, 1160 + jitter);
    state.complete(
        (&job.id, &job.operation_id),
        Kind::Status,
        1101,
        RetrySchedule::Poll(1, false),
        None,
        None,
    );
    state.complete(
        (&job.id, &job.operation_id),
        Kind::Quote,
        1102,
        RetrySchedule::Poll(1, false),
        None,
        None,
    );
    state.advance_source(&job.operation_id, 1102);
    assert_eq!(state.records[&source].due, due);
    assert_eq!(state.records[&source].streak, 1);
    assert_eq!(
        state.records[&source].error.as_deref(),
        Some("source observation unavailable")
    );
    assert_eq!(
        state.admit(&source, false, due - 1, &active),
        Admission::NotDue
    );
    state.complete(
        (&job.id, &job.operation_id),
        Kind::Source,
        due,
        RetrySchedule::Poll(5, false),
        Some("source observation unavailable".into()),
        None,
    );
    // The second exponential step is still below the existing 60-second floor.
    assert_eq!(state.records[&source].due, due + 60 + jitter);
    assert_eq!(state.records[&source].streak, 2);
    let due = state.records[&source].due;
    // Only a successful completion of this exact source clears its failure.
    state.complete(
        (&job.id, &job.operation_id),
        Kind::Source,
        due,
        RetrySchedule::Poll(1, false),
        None,
        None,
    );
    state.advance_source(&job.operation_id, due);
    assert_eq!(state.admit(&source, false, due, &active), Admission::Ready);
}

struct LocalHandoff {
    store: StoreHandle,
    reads: Reads,
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    commit_preparation: bool,
}
impl FundingBackend for LocalHandoff {
    type Observations = Reads;
    fn observations(&self) -> Reads {
        self.reads.clone()
    }
    async fn quote_prerequisite(&mut self, job: &FundingJob) -> Result<Quote> {
        self.events.lock().unwrap().push("prerequisite");
        let (id, operation, target) =
            (job.id.clone(), job.operation_id.clone(), job.target.clone());
        self.store
            .call(move |s| s.select_quote_terms_for_attempt(&id, &operation, &target))
            .await?;
        Ok(quote(job))
    }
    async fn prepare(&mut self, job: &FundingJob, _: &Quote) -> Result<()> {
        if self
            .store
            .call(|s| Ok(s.input_exclusions()?.blocks_spendability()))
            .await?
        {
            return Ok(());
        }
        self.events.lock().unwrap().push("prepare");
        if !self.commit_preparation {
            return Ok(());
        }
        let job = job.clone();
        self.store
            .call(move |s| {
                s.accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)?;
                let revision = s.snapshot()?.0;
                s.prepare_with_facts(
                    &job.operation_id,
                    revision,
                    b"next",
                    crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                    Some(TransactionFacts {
                        txid: crate::rotation::store::test_support::transaction_txid(100),
                        expiry_height: 100,
                        amount_zatoshis: 50,
                        fee_zatoshis: 10,
                        deadline: Some(u64::MAX),
                    }),
                )?;
                Ok(())
            })
            .await
    }
    async fn submit(&mut self, job: &FundingJob) -> Result<()> {
        self.events.lock().unwrap().push("submit");
        let job = job.clone();
        self.store
            .call(move |s| {
                s.request_broadcast(&job.operation_id, now()?, 1, false)?;
                s.finish_funding_if_proven(&job.id, &job.operation_id)
                    .map(|_| ())
            })
            .await
    }
    async fn reconcile(&mut self, _: &FundingJob) -> Result<bool> {
        self.events.lock().unwrap().push("source");
        Ok(false)
    }
}

#[tokio::test(start_paused = true)]
async fn successful_quote_prepare_submit_handoffs_do_not_wait_for_observation_cooldown() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut raw,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let mut jobs = raw.funding_jobs().unwrap();
    let job = jobs.remove(0);
    for other in jobs {
        raw.record_credit(&other.wallet_id, "1", "fixture", 100)
            .unwrap();
    }
    let (store, actor) = StoreHandle::spawn(raw);
    let (statuses, _status_events) = mpsc::unbounded_channel();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let worker = FundingWorker::new(
        store.clone(),
        LocalHandoff {
            store: store.clone(),
            events: events.clone(),
            commit_preparation: true,
            reads: Reads {
                credits: Arc::new(Semaphore::new(100)),
                credit_calls: Default::default(),
                statuses,
                status_gates: Default::default(),
                failed_job: Default::default(),
                processing: true,
                quotes: None,
            },
        },
        1,
    );
    worker.tick(1000).await.unwrap();
    assert_eq!(*events.lock().unwrap(), ["prerequisite"]);
    worker.tick(1000).await.unwrap();
    assert_eq!(*events.lock().unwrap(), ["prerequisite", "prepare"]);
    worker.tick(1000).await.unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        ["prerequisite", "prepare", "submit"]
    );
    let before = events.lock().unwrap().len();
    let poll = worker.poll_seconds.max(1);
    let due = 1000 + poll + job.id.bytes().map(u64::from).sum::<u64>() % (poll + 1);
    for epoch in [1000, due - 1] {
        worker.tick(epoch).await.unwrap();
        assert_eq!(events.lock().unwrap().len(), before);
    }
    worker.tick(due).await.unwrap();
    assert_eq!(events.lock().unwrap().last(), Some(&"source"));
    let operation = job.operation_id.clone();
    store
        .call(move |s| {
            assert_eq!(s.operation(&operation)?.attempts, 1);
            Ok(())
        })
        .await
        .unwrap();
    drop(worker);
    drop(store);
    actor.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn successful_no_progress_keeps_configured_source_polling_due() {
    for blocked_by_owner in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut raw = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        crate::rotation::store::test_support::declare_two_reserves(
            &mut raw,
            "pool",
            "5",
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
        let mut jobs = raw.funding_jobs().unwrap();
        let job = jobs.remove(0);
        for other in jobs {
            raw.record_credit(&other.wallet_id, "1", "fixture", 100)
                .unwrap();
        }
        let (store, owner) = StoreHandle::spawn(raw);
        let (statuses, _status_events) = mpsc::unbounded_channel();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let worker = FundingWorker::new(
            store.clone(),
            LocalHandoff {
                store: store.clone(),
                events: events.clone(),
                commit_preparation: false,
                reads: Reads {
                    credits: Arc::new(Semaphore::new(100)),
                    credit_calls: Default::default(),
                    statuses,
                    status_gates: Default::default(),
                    failed_job: Default::default(),
                    processing: true,
                    quotes: None,
                },
            },
            1,
        );
        let poll = worker.poll_seconds.max(1);
        let due = 1000 + poll + job.id.bytes().map(u64::from).sum::<u64>() % (poll + 1);
        worker.tick(1000).await.unwrap();
        if blocked_by_owner {
            store
                .call(|s| {
                    let id = "unrelated-owned-calculation";
                    s.accept_preparation(id, None, 60, None)?;
                    s.prepare_with_facts(
                        id,
                        s.snapshot()?.0,
                        b"owned SDK snapshot",
                        b"owned signed result",
                        None,
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        // A blocked preparation and a backend's successful no-op are both
        // successful local returns, but neither produced a signed source handoff.
        worker.tick(1000).await.unwrap();
        let expected = if blocked_by_owner {
            vec!["prerequisite"]
        } else {
            vec!["prerequisite", "prepare"]
        };
        assert_eq!(*events.lock().unwrap(), expected);
        {
            let lease = store.funding_owner().lock_owned().await;
            let state = lease.state.lock().unwrap();
            let key = Key {
                operation: job.operation_id.clone(),
                kind: Kind::Source,
            };
            assert_eq!(state.records[&key].due, due);
        }
        for epoch in [1000, due - 1] {
            worker.tick(epoch).await.unwrap();
            assert_eq!(*events.lock().unwrap(), expected);
        }
        worker.tick(due).await.unwrap();
        if blocked_by_owner {
            assert_eq!(*events.lock().unwrap(), expected);
        } else {
            assert_eq!(
                *events.lock().unwrap(),
                ["prerequisite", "prepare", "prepare"]
            );
        }
        let operation = job.operation_id.clone();
        store
            .call(move |s| {
                s.require_unstarted_preparation(&operation)?;
                assert!(!s.operation_pending(&operation)?);
                Ok(())
            })
            .await
            .unwrap();
        drop(worker);
        drop(store);
        owner.await.unwrap();
    }
}

/// Records only the local recovery decision; it cannot perform network/source work.
struct ExpiryDecision {
    recovered: Arc<Mutex<Vec<bool>>>,
    reconciled: Arc<AtomicUsize>,
}
impl FundingBackend for ExpiryDecision {
    type Observations = Reads;
    fn observations(&self) -> Reads {
        panic!("source-only fixture")
    }
    async fn quote_prerequisite(&mut self, _: &FundingJob) -> Result<Quote> {
        panic!("no new quote")
    }
    async fn prepare(&mut self, _: &FundingJob, _: &Quote) -> Result<()> {
        panic!("no new calculation")
    }
    async fn submit(&mut self, _: &FundingJob) -> Result<()> {
        panic!("no new disclosure")
    }
    async fn reconcile(&mut self, _: &FundingJob) -> Result<bool> {
        self.reconciled.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }
    async fn recover_with_policy(
        &mut self,
        _: &FundingJob,
        allow_new_attempt: bool,
    ) -> Result<Option<crate::treasury::recovery::RecoveryObservation>> {
        self.recovered.lock().unwrap().push(allow_new_attempt);
        Ok(Some(crate::treasury::recovery::RecoveryObservation {
            outcome: crate::treasury::recovery::RecoveryOutcome::Waiting("fixture_pending"),
            source_observed: true,
            confirmation: None,
        }))
    }
}

#[tokio::test]
async fn bootstrap_observes_scoped_original_without_first_disclosure_or_reauthorization() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut state,
        "unselected",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let job = state.funding_jobs().unwrap().remove(0);
    prepared(&mut state, &job);
    let signed = state.prepared_bytes(&job.operation_id).unwrap();
    let recovered = Arc::new(Mutex::new(Vec::new()));
    let (store, actor) = StoreHandle::spawn(state);
    let clock = TickClock {
        epoch: 1,
        started: tokio::time::Instant::now(),
    };
    for explicit in [true, false] {
        let worker = FundingWorker::new(
            store.clone(),
            ExpiryDecision {
                recovered: recovered.clone(),
                reconciled: Default::default(),
            },
            60,
        );
        let worker = if explicit {
            worker.with_allocation_selection(["selected".into()].into())
        } else {
            worker.with_bootstrap_participants(["unselected".into()].into())
        };
        assert!(matches!(
            worker.source_step(&job, &clock, false).await.unwrap(),
            Observation::None
        ));
    }
    assert_eq!(*recovered.lock().unwrap(), [false, false]);
    store
        .call(move |s| {
            assert_eq!(
                s.funding_current_operation(&job.id)?.as_deref(),
                Some(job.operation_id.as_str())
            );
            assert_eq!(s.operation(&job.operation_id)?.attempts, 0);
            assert_eq!(s.prepared_bytes(&job.operation_id)?, signed);
            Ok(())
        })
        .await
        .unwrap();
    drop(store);
    actor.await.unwrap();
}

#[tokio::test]
async fn submitted_finite_expiry_runs_recovery_without_timeout_or_error_health() {
    use crate::rotation::store::{SyncObservation, SyncPhase};
    for (height, projected_expiry) in [(101, 100), (101, 1), (102, 0), (102, 10_000)] {
        let dir = tempfile::tempdir().unwrap();
        let mut raw = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        crate::rotation::store::test_support::declare_two_reserves(
            &mut raw,
            "pool",
            "5",
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .unwrap();
        let job = raw.funding_jobs().unwrap().remove(0);
        submitted(&mut raw, &job);
        // Only public projections are damaged: the encrypted original still
        // carries expiry100. Scheduler routing must consume that signed value.
        let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
        db.execute(
            "UPDATE treasury_operations SET facts=json_set(facts,'$.expiry_height',?2,'$.txid','stale projection') WHERE id=?1",
            rusqlite::params![job.operation_id, projected_expiry],
        ).unwrap();
        let job = raw.funding_job(&job.id).unwrap().unwrap();
        assert!(!job.timed_out && job.error_streak == 0);
        assert!(
            !raw.funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .recovery_due()
        );
        let raw_bytes = raw.prepared_bytes(&job.operation_id).unwrap();
        let revision = raw.snapshot().unwrap().0;
        raw.save_sync_snapshot(
            revision,
            b"scanned",
            Some(SyncObservation {
                phase: SyncPhase::Ready,
                last_error: None,
                snapshot_revision: revision,
                started_snapshot_revision: None,
                checked_at: Some(1),
                checkpoint_at: 1,
                scanned_blocks: height,
                target_height: Some(u64::from(height)),
                observed_tip_height: Some(u64::from(height)),
                height: Some(u64::from(height)),
                confirmations: 2,
                confirmed_pool_balances_zatoshis: None,
                confirmed_shielded_zatoshis: 1000,
                spendable_shielded_zatoshis: 1000,
            }),
        )
        .unwrap();
        let recovered = Arc::new(Mutex::new(Vec::new()));
        let reconciled = Arc::new(AtomicUsize::new(0));
        let (store, actor) = StoreHandle::spawn(raw);
        let worker = FundingWorker::new(
            store.clone(),
            ExpiryDecision {
                recovered: recovered.clone(),
                reconciled: reconciled.clone(),
            },
            60,
        );
        worker
            .source_step(
                &job,
                &TickClock {
                    epoch: 1,
                    started: tokio::time::Instant::now(),
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            *recovered.lock().unwrap(),
            if height == 102 { vec![true] } else { vec![] }
        );
        assert_eq!(
            reconciled.load(Ordering::SeqCst),
            usize::from(height == 101)
        );
        let operation = job.operation_id.clone();
        let inspected_job = job.clone();
        store
            .call(move |s| {
                assert_eq!(s.operation(&inspected_job.operation_id)?.attempts, 1);
                assert_eq!(s.funding_jobs()?.len(), 2, "no replacement allocation");
                assert_eq!(
                    s.status()?.treasury_operations.len(),
                    1,
                    "no new source journal"
                );
                Ok(())
            })
            .await
            .unwrap();
        let stored_expiry: u32 = db
            .query_row(
                "SELECT json_extract(facts,'$.expiry_height') FROM treasury_operations WHERE id=?1",
                [&job.operation_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            stored_expiry, projected_expiry,
            "observation does not rewrite audit projections"
        );
        assert_eq!(
            store
                .call(move |s| s.prepared_bytes(&operation))
                .await
                .unwrap(),
            raw_bytes
        );
        drop(worker);
        drop(store);
        actor.await.unwrap();
    }
}

// Model the actual treasury's typed reply after its durable publisher has closed
// the bound claim. The publisher's own regressions cover the real SDK snapshot.
struct FulfilledSource {
    inner: Source,
    calls: Arc<AtomicUsize>,
}
impl FundingBackend for FulfilledSource {
    type Observations = Reads;
    fn observations(&self) -> Reads {
        self.inner.observations()
    }
    async fn quote_prerequisite(&mut self, job: &FundingJob) -> Result<Quote> {
        self.inner.quote_prerequisite(job).await
    }
    async fn prepare(&mut self, job: &FundingJob, _: &Quote) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let job = job.clone();
        self.inner
            .store
            .call(move |s| {
                s.accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)?;
                s.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 2)?;
                let revision = s.snapshot()?.0;
                s.prepare_with_facts(
                    &job.operation_id,
                    revision,
                    b"fixture completed snapshot",
                    &crate::rotation::store::test_support::transaction_raw(100),
                    Some(TransactionFacts {
                        txid: crate::rotation::store::test_support::transaction_txid(100),
                        expiry_height: 100,
                        amount_zatoshis: 50,
                        fee_zatoshis: 10,
                        deadline: None,
                    }),
                )?;
                Ok(())
            })
            .await?;
        anyhow::bail!(crate::rotation::transaction::PreparationAlreadyFulfilled)
    }
    async fn submit(&mut self, _: &FundingJob) -> Result<()> {
        panic!("fulfilled source must not submit")
    }
    async fn reconcile(&mut self, _: &FundingJob) -> Result<bool> {
        panic!("fulfilled source needs no source observation")
    }
}

#[tokio::test]
async fn fulfilled_publication_reply_is_successful_progress_without_source_retry_or_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::store::test_support::declare_two_reserves(
        &mut state,
        "pool",
        "5",
        Some(alloy_primitives::U256::from(1_000_000)),
        0,
    )
    .unwrap();
    let job = state.funding_jobs().unwrap().remove(0);
    state
        .save_fixture_quote(&job, &serde_json::to_vec(&quote(&job)).unwrap())
        .unwrap();
    let (store, actor) = StoreHandle::spawn(state);
    let (statuses, _status_events) = mpsc::unbounded_channel();
    let (started, _source_events) = mpsc::unbounded_channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let worker = FundingWorker::new(
        store.clone(),
        FulfilledSource {
            inner: Source {
                store: store.clone(),
                reads: Reads {
                    credits: Arc::new(Semaphore::new(0)),
                    credit_calls: Default::default(),
                    statuses,
                    status_gates: Default::default(),
                    failed_job: Default::default(),
                    processing: true,
                    quotes: None,
                },
                gate: Arc::new(Semaphore::new(0)),
                started,
            },
            calls: calls.clone(),
        },
        60,
    );
    let clock = TickClock {
        epoch: 1000,
        started: tokio::time::Instant::now(),
    };
    assert!(matches!(
        worker.prepare_quoted(&job, &clock).await.unwrap(),
        Observation::None
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let id = job.id.clone();
    let current = store
        .call(move |s| {
            let current = s.funding_job(&id)?.unwrap();
            let facts = s.funding_facts(&id, &current.operation_id)?;
            assert!(facts.provider_success && facts.credit_needed());
            assert_eq!(applicable_work(&facts, true), [true, false, false, false]);
            assert_eq!(s.operation(&current.operation_id)?.attempts, 0);
            assert!(
                s.request_broadcast(&current.operation_id, 1, 1, false)
                    .is_err()
            );
            Ok(current)
        })
        .await
        .unwrap();
    assert_eq!(current.operation_id, job.operation_id);
    assert!(matches!(
        worker.source_step(&current, &clock, true).await.unwrap(),
        Observation::None
    ));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "settled source cannot re-enter preparation"
    );
    drop(worker);
    drop(store);
    actor.await.unwrap();
}
