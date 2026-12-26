use super::*;
use crate::rotation::store::Store;

async fn fund_captured(
    store: &StoreHandle,
    names: &BTreeSet<String>,
    captured: &CapturedClaims,
) -> Result<StartupProgress> {
    poll_startup(
        store,
        names,
        captured,
        false,
        Some(&CancellationToken::new()),
    )
    .await
}

fn allocated_readiness_fixture() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::test_capacity::declare_and_allocate!(
        state,
        "web",
        crate::rotation::test_capacity::two_reserves("5"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )
    .unwrap();
    (dir, state)
}

#[tokio::test]
async fn captured_completion_survives_current_claim_generation_advancement() {
    let (dir, state) = allocated_readiness_fixture();
    let jobs = state.funding_jobs().unwrap();
    let (store, worker) = StoreHandle::spawn(state);
    let names = BTreeSet::from(["web".to_owned()]);

    let captured = capture_startup(&store, &names).await.unwrap();
    assert!(
        !check_startup(&store, &names, &captured, false)
            .await
            .unwrap()
    );
    store
        .call(move |s| {
            for job in jobs {
                s.record_credit(&job.wallet_id, &job.target, "fixture", 100)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    // Advance the current reserve slots while retaining completed historical
    // jobs. This creates no replacement allocation or new spending authority.
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE reserve_claims SET wallet_id=NULL,generation=generation+1",
            []
        )
        .unwrap(),
        2
    );
    let current = capture_startup(&store, &names).await.unwrap();
    for (old, new) in captured["web"].iter().zip(&current["web"]) {
        assert_eq!(old.slot, new.slot);
        assert_eq!(old.generation + 1, new.generation);
    }
    for progress in [false, true] {
        assert!(
            check_startup(&store, &names, &captured, progress)
                .await
                .unwrap()
        );
        assert!(
            !check_startup(&store, &names, &current, progress)
                .await
                .unwrap()
        );
    }
    drop(store);
    worker.await.unwrap();
}

#[tokio::test]
async fn startup_old_recovery_history_does_not_obstruct_unfilled_claims() {
    let (dir, state) = allocated_readiness_fixture();
    let jobs = state.funding_jobs().unwrap();
    let id = state.id().to_owned();
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    let mut expected = Vec::new();
    for job in &jobs {
        for index in 0..8 {
            let operation = format!("history-{}-{index}", job.id);
            db.execute("INSERT INTO funding_recovery(operation_id,job_id,phase) VALUES (?1,?2,'\"ALLOCATED\"')", rusqlite::params![operation, job.id]).unwrap();
            expected.push(operation);
        }
    }
    expected.sort();
    drop(db);
    drop(state);
    let state = Store::open(&dir.path().join("state"), &dir.path().join("key"), &id).unwrap();
    let (store, worker) = StoreHandle::spawn(state);
    let names = BTreeSet::from(["web".to_owned()]);
    let captured = capture_startup(&store, &names).await.unwrap();
    for progress in [false, true] {
        assert!(
            !check_startup(&store, &names, &captured, progress)
                .await
                .unwrap(),
            "unfilled claims remain pending rather than obstructed by old history"
        );
    }
    store
        .call(move |s| {
            for job in jobs {
                assert_eq!(
                    s.funding_job(&job.id)?.unwrap().operation_id,
                    job.operation_id
                );
                s.record_credit(&job.wallet_id, &job.target, "fixture", 100)?;
            }
            assert!(s.status()?.treasury_operations.is_empty());
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        check_startup(&store, &names, &captured, false)
            .await
            .unwrap()
    );
    drop(store);
    worker.await.unwrap();
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    let mut query = db
        .prepare("SELECT operation_id FROM funding_recovery ORDER BY operation_id")
        .unwrap();
    let saved = query
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(saved, expected, "original financial history is preserved");
}

#[tokio::test]
async fn paged_vacancies_remain_incomplete_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let names: BTreeSet<_> = (0..GROUP_PAGE + 1)
        .map(|i| format!("group_{i:02}"))
        .collect();
    for name in &names {
        state
            .ensure_capacity_group(
                name,
                &crate::rotation::test_capacity::two_reserves("5"),
                Some(alloy_primitives::U256::from(1_000_000u64)),
                0,
            )
            .unwrap();
    }
    let observer = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    let version = || {
        observer
            .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    let (store, worker) = StoreHandle::spawn(state);
    let captured = capture_startup(&store, &names).await.unwrap();
    assert_eq!(captured.len(), GROUP_PAGE + 1);
    assert!(
        !check_startup(&store, &names, &captured, true)
            .await
            .unwrap()
    );
    assert_eq!(
        before,
        version(),
        "readiness assessment committed a mutation"
    );
    assert_eq!(
        observer
            .query_row("SELECT COUNT(*) FROM funding_jobs", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    drop(store);
    worker.await.unwrap();
}

#[tokio::test]
async fn serving_readiness_does_not_substitute_for_captured_claim_completion() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    crate::rotation::test_capacity::declare_and_allocate!(
        state,
        "web",
        crate::rotation::test_capacity::two_reserves("5"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )
    .unwrap();
    let jobs = state.funding_jobs().unwrap();
    state
        .record_credit(&jobs[0].wallet_id, &jobs[0].target, "fixture", 100)
        .unwrap();
    let (store, worker) = StoreHandle::spawn(state);
    let names = BTreeSet::from(["web".to_owned()]);

    let captured = capture_startup(&store, &names).await.unwrap();
    assert!(
        store
            .call(|s| Ok(s.startup_groups(&["web".into()])?.remove(0).serving_ready))
            .await
            .unwrap(),
        "current serving readiness does not complete the other captured claim"
    );
    assert!(
        !check_startup(&store, &names, &captured, false)
            .await
            .unwrap()
    );
    let missing_capture = poll_startup(&store, &names, &BTreeMap::new(), false, None)
        .await
        .unwrap();
    assert!(matches!(
        missing_capture.obstructed["web"],
        GroupObstruction::Damaged
    ));
    assert!(missing_capture.pending.is_empty());
    let mut missing = captured.clone();
    for claim in missing.get_mut("web").unwrap() {
        claim.generation += 100;
    }
    let missing = poll_startup(&store, &names, &missing, false, None)
        .await
        .unwrap();
    assert!(matches!(
        missing.obstructed["web"],
        GroupObstruction::Damaged
    ));
    let remaining = jobs[1].clone();
    store
        .call(move |s| s.record_credit(&remaining.wallet_id, &remaining.target, "fixture", 100))
        .await
        .unwrap();
    assert!(
        check_startup(&store, &names, &captured, true)
            .await
            .unwrap()
    );
    let observer = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    observer
        .execute("UPDATE pools SET enabled=0 WHERE name='web'", [])
        .unwrap();
    let disabled = poll_startup(&store, &names, &captured, false, None)
        .await
        .unwrap();
    assert!(matches!(
        disabled.obstructed["web"],
        GroupObstruction::Disabled
    ));
    drop(store);
    worker.await.unwrap();
}

#[tokio::test]
async fn concurrent_group_completion_is_scoped_paged_and_stable_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("state");
    let key = dir.path().join("key");
    let mut state = Store::create(&state_path, &key, 1, b"fixture").unwrap();
    let id = state.id().to_owned();
    let names: BTreeSet<_> = (0..GROUP_PAGE + 1)
        .map(|i| format!("group_{i:02}"))
        .collect();
    for name in names.iter().map(String::as_str).chain(["unselected"]) {
        crate::rotation::test_capacity::declare_and_allocate!(
            state,
            name,
            crate::rotation::test_capacity::two_reserves("5"),
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0
        )
        .unwrap();
    }
    let selected_pools: BTreeSet<_> = state
        .status()
        .unwrap()
        .pools
        .into_iter()
        .filter(|pool| names.contains(&pool.name))
        .map(|pool| pool.id)
        .collect();
    let mut jobs: Vec<_> = state
        .funding_jobs()
        .unwrap()
        .into_iter()
        .filter(|j| selected_pools.contains(&j.pool_id))
        .collect();
    assert_eq!(jobs.len(), names.len() * 2);
    // Keep a claim in the final page unfinished while all its siblings complete.
    let last_pool = state
        .startup_groups(&[names.last().unwrap().clone()])
        .unwrap()
        .remove(0)
        .pool;
    let last_index = jobs.iter().position(|j| j.pool_id == last_pool).unwrap();
    let last = jobs.remove(last_index);
    let (store, worker) = StoreHandle::spawn(state);
    let captured = capture_startup(&store, &names).await.unwrap();
    let mut completions = Vec::new();
    for job in jobs.into_iter().rev() {
        let store = store.clone();
        completions.push(tokio::spawn(async move {
            store
                .call(move |s| s.record_credit(&job.wallet_id, &job.target, "fixture", 100))
                .await
                .unwrap();
        }));
    }
    for task in completions {
        task.await.unwrap();
    }
    assert!(
        !check_startup(&store, &names, &captured, false)
            .await
            .unwrap(),
        "a complete first page cannot hide an unfinished final-page claim"
    );
    store
        .call(move |s| s.record_credit(&last.wallet_id, &last.target, "fixture", 100))
        .await
        .unwrap();
    assert!(
        check_startup(&store, &names, &captured, true)
            .await
            .unwrap()
    );
    let summary = bootstrap_summary(
        &store,
        &captured,
        poll_startup(&store, &names, &captured, false, None)
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        summary.captured_completed_groups,
        names.iter().cloned().collect::<Vec<_>>()
    );
    assert_eq!(
        summary.inventory_ready_groups,
        summary.captured_completed_groups
    );
    assert_eq!(summary.balance_estimates.len(), names.len() * 2);
    assert!(
        summary
            .balance_estimates
            .iter()
            .all(|b| b.balance_estimate_usdc == "5.000000")
    );
    let expected = serde_json::to_value(summary).unwrap();
    let before = store.call(|s| Ok(s.funding_jobs()?.len())).await.unwrap();
    drop(store);
    worker.await.unwrap();
    let state = Store::open(&state_path, &key, &id).unwrap();
    assert_eq!(state.funding_jobs().unwrap().len(), before);
    let (store, worker) = StoreHandle::spawn(state);
    assert!(
        check_startup(&store, &names, &captured, false)
            .await
            .unwrap()
    );
    assert_eq!(
        serde_json::to_value(
            bootstrap_summary(
                &store,
                &captured,
                poll_startup(&store, &names, &captured, false, None)
                    .await
                    .unwrap(),
            )
            .await
            .unwrap()
        )
        .unwrap(),
        expected
    );
    let other = BTreeSet::from(["unselected".to_owned()]);
    let unrelated = poll_startup(&store, &other, &captured, false, None)
        .await
        .unwrap();
    assert!(unrelated.completed.is_empty());
    assert!(matches!(
        unrelated.obstructed["unselected"],
        GroupObstruction::Damaged
    ));
    assert_eq!(
        store.call(|s| Ok(s.funding_jobs()?.len())).await.unwrap(),
        before
    );
    drop(store);
    worker.await.unwrap();
}

#[tokio::test]
async fn reopened_shortages_are_rechecked_for_captured_bootstrap() {
    let (dir, mut state) = allocated_readiness_fixture();
    let jobs = state.funding_jobs().unwrap();
    let identity = state.id().to_owned();
    let shortage = "treasury_insufficient_spendable_funds; previous owner";
    for job in &jobs {
        state
            .record_funding_observation_health(
                &job.id,
                &job.operation_id,
                u64::MAX / 2,
                1,
                Some(shortage),
            )
            .unwrap();
    }
    drop(state);
    let state = Store::open(
        &dir.path().join("state"),
        &dir.path().join("key"),
        &identity,
    )
    .unwrap();
    assert!(
        state
            .funding_jobs()
            .unwrap()
            .iter()
            .all(|job| job.last_error.as_deref() == Some(shortage))
    );
    let (store, worker) = StoreHandle::spawn(state);
    let names = BTreeSet::from(["web".to_owned()]);

    let captured = capture_startup(&store, &names).await.unwrap();
    // A saved diagnostic cannot stop captured bootstrap progress, even with
    // an old persisted backoff.
    assert!(
        !check_startup(&store, &names, &captured, false)
            .await
            .unwrap()
    );
    for (index, job) in jobs.iter().enumerate() {
        let job = job.clone();
        store
            .call(move |s| {
                // Archived callbacks cannot certify a current shortage.
                s.record_funding_observation_health(
                    &job.id,
                    "archived-operation",
                    0,
                    1,
                    Some(shortage),
                )?;
                s.observe_funding_condition(
                    &job.id,
                    "archived-operation",
                    Some(crate::rotation::error::FundingCondition::InsufficientFunds),
                )?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(
            !check_startup(&store, &names, &captured, false)
                .await
                .unwrap()
        );
        let job = jobs[index].clone();
        store
            .call(move |s| {
                s.record_funding_observation_health(
                    &job.id,
                    &job.operation_id,
                    0,
                    1,
                    Some(shortage),
                )?;
                s.observe_funding_condition(
                    &job.id,
                    &job.operation_id,
                    Some(crate::rotation::error::FundingCondition::InsufficientFunds),
                )
            })
            .await
            .unwrap();
    }
    let error = check_startup(&store, &names, &captured, false)
        .await
        .unwrap_err();
    assert!(
        error.is::<StartupObstructed>(),
        "a newly reproduced shortage still stops startup"
    );
    store
        .call(move |s| {
            for job in jobs {
                let current = s.funding_job(&job.id)?.unwrap();
                assert_eq!(current.operation_id, job.operation_id);
                assert_eq!(current.attempts, job.attempts);
                assert_eq!(
                    s.funding_job(&job.id)?.unwrap().operation_id,
                    job.operation_id
                );
                s.record_funding_observation_health(&job.id, &job.operation_id, 0, 0, None)?;
                s.record_credit(&job.wallet_id, &job.target, "fixture", 100)?;
            }
            assert!(s.status()?.treasury_operations.is_empty());
            assert!(!s.status()?.outgoing_pending);
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        check_startup(&store, &names, &captured, false)
            .await
            .unwrap()
    );
    drop(store);
    worker.await.unwrap();
}

#[tokio::test]
async fn obstructed_group_parks_new_work_while_sibling_completes_its_capture() -> Result<()> {
    use crate::rotation::error::FundingCondition;

    let (dir, mut state) = allocated_readiness_fixture();
    let blocked_pool = crate::rotation::test_capacity::declare_and_allocate!(
        state,
        "a_blocked",
        crate::rotation::test_capacity::two_reserves("5"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )?;
    let jobs = state.funding_jobs()?;
    let blocked: Vec<_> = jobs
        .iter()
        .filter(|job| job.pool_id == blocked_pool)
        .cloned()
        .collect();
    let web: Vec<_> = jobs
        .into_iter()
        .filter(|job| job.pool_name == "web")
        .collect();
    for job in &blocked {
        state.observe_funding_condition(
            &job.id,
            &job.operation_id,
            Some(FundingCondition::InsufficientFunds),
        )?;
    }
    let (store, worker) = StoreHandle::spawn(state);
    let names = BTreeSet::from(["a_blocked".into(), "web".into()]);
    let captured = capture_startup(&store, &names).await?;
    let progress = fund_captured(&store, &names, &captured).await?;
    assert!(matches!(
        progress.obstructed["a_blocked"],
        GroupObstruction::Funding(_)
    ));
    assert_eq!(progress.pending["web"], captured["web"]);

    let blocked_check = blocked[0].id.clone();
    let web_check = web[0].id.clone();
    store
        .call(move |s| {
            assert!(!s.bootstrap_job_selected(&blocked_check)?);
            assert!(s.require_funding_attempt(&blocked_check).is_err());
            assert!(s.bootstrap_job_selected(&web_check)?);
            Ok(())
        })
        .await?;

    // Publish the same first-credit fact the Base observer commits. Then move
    // its slot to a new generation while the other web reserve stays pending.
    let first = web[0].clone();
    let first_wallet = first.wallet_id.clone();
    store
        .call(move |s| s.record_credit(&first.wallet_id, &first.target, "fixture", 100))
        .await?;
    let observer = rusqlite::Connection::open(dir.path().join("state/state.sqlite"))?;
    observer.execute(
        "UPDATE wallets SET role='ACTIVE',balance='0' WHERE id=?1",
        [&first_wallet],
    )?;
    observer.execute(
        "UPDATE reserve_claims SET wallet_id=NULL,generation=generation+1 WHERE wallet_id=?1",
        [&first_wallet],
    )?;
    let progress = fund_captured(&store, &names, &captured).await?;
    assert_eq!(progress.pending["web"].len(), 1);
    let web_count = web.len();
    store
        .call(move |s| {
            assert_eq!(
                s.funding_jobs()?
                    .iter()
                    .filter(|job| job.pool_name == "web")
                    .count(),
                web_count
            );
            Ok(())
        })
        .await?;
    let displaced = &web[1];
    observer.execute(
        "UPDATE wallets SET role='RETAINED' WHERE id=?1",
        [&displaced.wallet_id],
    )?;
    observer.execute(
        "UPDATE reserve_claims SET wallet_id=NULL,generation=generation+1 WHERE wallet_id=?1",
        [&displaced.wallet_id],
    )?;
    let progress = fund_captured(&store, &names, &captured).await?;
    let [successor] = progress.pending["web"].as_slice() else {
        panic!("expected one successor claim")
    };
    let original = captured["web"]
        .iter()
        .find(|claim| claim.slot == successor.slot)
        .unwrap();
    assert_eq!(successor.generation, original.generation + 1);
    let displaced_id = displaced.id.clone();
    let first_id = web[0].id.clone();
    store
        .call(move |s| {
            let replacement = s
                .funding_jobs()?
                .into_iter()
                .find(|job| job.pool_name == "web" && job.id != displaced_id && job.id != first_id)
                .expect("replacement for the uncredited generation");
            assert!(!s.bootstrap_job_selected(&displaced_id)?);
            assert!(s.bootstrap_job_selected(&replacement.id)?);
            s.record_credit(&replacement.wallet_id, &replacement.target, "fixture", 100)
        })
        .await?;

    let progress = fund_captured(&store, &names, &captured).await?;
    assert!(progress.pending.is_empty());
    let failure = bootstrap_summary(&store, &captured, progress)
        .await
        .err()
        .unwrap();
    let failure = failure.downcast_ref::<StartupObstructed>().unwrap();
    assert_eq!(failure.completed, ["web"]);
    assert!(matches!(
        failure.obstructed["a_blocked"],
        GroupObstruction::Funding(_)
    ));

    for job in blocked {
        store
            .call(move |s| s.record_credit(&job.wallet_id, &job.target, "fixture", 100))
            .await?;
    }
    let progress = fund_captured(&store, &names, &captured).await?;
    let summary = bootstrap_summary(&store, &captured, progress).await?;
    assert_eq!(summary.captured_completed_groups, ["a_blocked", "web"]);
    assert_eq!(summary.inventory_ready_groups, ["a_blocked"]);
    drop(store);
    worker.await?;
    Ok(())
}

#[tokio::test]
async fn bootstrap_scopes_group_decoding_but_returns_shared_sql_failure() -> Result<()> {
    let (dir, mut state) = allocated_readiness_fixture();
    for name in ["a_bad_capture", "b_bad_funding", "c_bad_summary"] {
        crate::rotation::test_capacity::declare_and_allocate!(
            state,
            name,
            crate::rotation::test_capacity::two_reserves("5"),
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0
        )?;
    }
    let jobs = state.funding_jobs()?;
    let damaged = jobs
        .iter()
        .find(|job| job.pool_name == "b_bad_funding")
        .unwrap();
    let (store, worker) = StoreHandle::spawn(state);
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite"))?;
    db.execute(
        "UPDATE reserve_claims SET generation='damaged' WHERE pool_id=(SELECT id FROM pools WHERE name='a_bad_capture')",
        [],
    )?;
    let names = BTreeSet::from([
        "a_bad_capture".into(),
        "b_bad_funding".into(),
        "c_bad_summary".into(),
        "web".into(),
    ]);
    let captured = capture_startup(&store, &names).await?;
    assert!(!captured.contains_key("a_bad_capture"));
    db.execute_batch("DROP TRIGGER immutable_allocation")?;
    db.execute(
        "UPDATE funding_jobs SET target=X'00' WHERE id=?1",
        [&damaged.id],
    )?;
    let progress = fund_captured(&store, &names, &captured).await?;
    assert!(matches!(
        progress.obstructed["a_bad_capture"],
        GroupObstruction::Damaged
    ));
    assert!(matches!(
        progress.obstructed["b_bad_funding"],
        GroupObstruction::Damaged
    ));
    assert_eq!(
        progress
            .pending
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["c_bad_summary", "web"]
    );

    store
        .call(move |s| {
            for job in jobs
                .into_iter()
                .filter(|job| matches!(job.pool_name.as_str(), "web" | "c_bad_summary"))
            {
                s.record_credit(&job.wallet_id, &job.target, "fixture", 100)?;
            }
            Ok(())
        })
        .await?;
    let progress = fund_captured(&store, &names, &captured).await?;
    assert_eq!(progress.completed, ["c_bad_summary", "web"]);
    db.execute(
        "UPDATE wallets SET balance=X'00' WHERE pool_id=(SELECT id FROM pools WHERE name='c_bad_summary')",
        [],
    )?;
    let failure = bootstrap_summary(&store, &captured, progress)
        .await
        .err()
        .unwrap();
    let failure = failure.downcast_ref::<StartupObstructed>().unwrap();
    assert_eq!(failure.completed, ["web"]);
    assert!(matches!(
        failure.obstructed["c_bad_summary"],
        GroupObstruction::Damaged
    ));

    db.execute_batch("ALTER TABLE funding_progress RENAME TO unavailable_progress")?;
    let error = fund_captured(&store, &names, &captured)
        .await
        .err()
        .unwrap();
    assert!(error.is::<rusqlite::Error>());
    assert!(!startup_local_error(&error));
    drop(store);
    worker.await?;
    Ok(())
}

#[tokio::test]
async fn bootstrap_excludes_a_malformed_unsigned_recipient_while_the_other_slot_advances()
-> Result<()> {
    let (dir, state) = allocated_readiness_fixture();
    let jobs = state.funding_jobs()?;
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite"))?;
    let (store, worker) = StoreHandle::spawn(state);
    let names = BTreeSet::from(["web".to_owned()]);
    let captured = capture_startup(&store, &names).await?;
    db.execute(
        "UPDATE wallets SET address='invalid' WHERE id=?1",
        [&jobs[0].wallet_id],
    )?;

    let progress = fund_captured(&store, &names, &captured).await?;
    assert_eq!(progress.pending["web"].len(), 1);
    let malformed = jobs[0].id.clone();
    let healthy = jobs[1].clone();
    store
        .call(move |s| {
            assert!(!s.bootstrap_job_selected(&malformed)?);
            assert!(s.bootstrap_job_selected(&healthy.id)?);
            s.record_credit(&healthy.wallet_id, &healthy.target, "fixture", 100)
        })
        .await?;
    let progress = fund_captured(&store, &names, &captured).await?;
    assert!(progress.pending.is_empty());
    let GroupObstruction::Funding(reasons) = &progress.obstructed["web"] else {
        panic!("expected a destination support obstruction");
    };
    assert_eq!(
        reasons,
        &[(
            jobs[0].id.clone(),
            crate::rotation::store::bootstrap::StartupObstruction::DestinationSupportRequiresReview
        )]
    );
    drop(store);
    worker.await?;
    Ok(())
}

#[tokio::test]
async fn bootstrap_entry_reports_group_setup_damage_alongside_completed_groups() -> Result<()> {
    use crate::deployment::initialization_tests::{env, managed_config, write_spec};

    let dir = tempfile::tempdir()?;
    let state = dir.path().join("state");
    let key = dir.path().join("key");
    let owner = crate::treasury::Treasury::create(
        state.clone(),
        key,
        2_000_000,
        Some(zeroize::Zeroizing::new(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into(),
        )),
    ).await?;
    let store = owner.store_handle();
    store
        .call(move |s| {
            for (name, reserves) in [
                (
                    "selected",
                    crate::rotation::test_capacity::two_reserves("5"),
                ),
                (
                    "unselected",
                    crate::rotation::test_capacity::small_reserve("5"),
                ),
            ] {
                crate::rotation::test_capacity::declare_and_allocate!(
                    s,
                    name,
                    reserves,
                    Some(alloy_primitives::U256::from(5_000_000u64)),
                    0
                )?;
            }
            for job in s.funding_jobs()? {
                s.record_credit(&job.wallet_id, &job.target, "fixture", 100)?;
            }
            Ok(())
        })
        .await?;
    drop(store);
    owner.close().await?;

    let db = rusqlite::Connection::open(state.join("state.sqlite"))?;
    assert_eq!(db.execute(
        "UPDATE reserve_claims SET generation='invalid' WHERE slot='large' AND pool_id=(SELECT id FROM pools WHERE name='selected')",
        [],
    )?, 1);
    write_spec(dir.path());
    let path = dir.path().join("deployment.toml");
    std::fs::write(
        &path,
        managed_config().replace("auto_fund=false", "auto_fund=true"),
    )?;
    let deployment = Deployment::load(&path).await?;
    let error = deployment
        .bootstrap(&env())
        .await
        .err()
        .expect("malformed group setup");
    let issue = error
        .downcast_ref::<StartupObstructed>()
        .expect("aggregate bootstrap result");
    assert_eq!(issue.completed, ["unselected"]);
    assert!(matches!(
        issue.obstructed["selected"],
        GroupObstruction::Damaged
    ));
    let generation: String = db.query_row(
        "SELECT generation FROM reserve_claims WHERE slot='large' AND pool_id=(SELECT id FROM pools WHERE name='selected')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(generation, "invalid");
    Ok(())
}

#[tokio::test]
async fn bootstrap_allocation_damage_keeps_the_healthy_vacancy_progressing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let state_path = dir.path().join("state");
    let mut state = Store::create(&state_path, &dir.path().join("key"), 1, b"fixture")?;
    let names = BTreeSet::from(["a_damaged".to_owned(), "web".to_owned()]);
    for name in &names {
        state.ensure_capacity_group(
            name,
            &crate::rotation::test_capacity::small_reserve("5"),
            Some(alloy_primitives::U256::from(5_000_000)),
            0,
        )?;
    }
    let (store, worker) = StoreHandle::spawn(state);
    let captured = capture_startup(&store, &names).await?;
    let db = rusqlite::Connection::open(state_path.join("state.sqlite"))?;
    db.execute(
        "UPDATE reserve_claims SET target='invalid' WHERE pool_id=(SELECT id FROM pools WHERE name='a_damaged')",
        [],
    )?;
    let read = poll_startup(&store, &names, &captured, false, None).await?;
    assert_eq!(read.pending.len(), 2);
    let progress = fund_captured(&store, &names, &captured).await?;
    assert!(matches!(
        progress.obstructed["a_damaged"],
        GroupObstruction::Damaged
    ));
    assert_eq!(progress.pending["web"], captured["web"]);
    store
        .call(|s| {
            let jobs = s.funding_jobs()?;
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].pool_name, "web");
            assert!(s.bootstrap_job_selected(&jobs[0].id)?);
            assert!(!s.operation_pending(&jobs[0].operation_id)?);
            assert!(s.prepared_bytes(&jobs[0].operation_id).is_err());
            s.record_credit(&jobs[0].wallet_id, &jobs[0].target, "fixture", 100)
        })
        .await?;
    let progress = fund_captured(&store, &names, &captured).await?;
    assert!(progress.pending.is_empty());
    assert_eq!(progress.completed, ["web"]);
    assert!(matches!(
        progress.obstructed["a_damaged"],
        GroupObstruction::Damaged
    ));
    drop(store);
    worker.await?;
    Ok(())
}

#[tokio::test]
async fn bootstrap_propagates_a_shared_allocation_write_failure() -> Result<()> {
    use crate::rotation::store::test_vfs::{Failure, arm, install};

    let dir = tempfile::tempdir()?;
    let state_path = dir.path().join("state");
    let mut state = Store::create(&state_path, &dir.path().join("key"), 1, b"fixture")?;
    state.ensure_capacity_group(
        "web",
        &crate::rotation::test_capacity::small_reserve("5"),
        Some(alloy_primitives::U256::from(5_000_000)),
        0,
    )?;
    install(&mut state);
    let (store, worker) = StoreHandle::spawn(state);
    let fault = arm(&state_path.join("state.sqlite-wal"), Failure::Write);
    let names = BTreeSet::from(["web".to_owned()]);
    let captured = capture_startup(&store, &names).await?;
    let progress = poll_startup(&store, &names, &captured, false, None).await?;
    assert_eq!(progress.pending["web"], captured["web"]);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        poll_startup(&store, &names, &captured, false, Some(&cancelled))
            .await
            .is_err()
    );
    assert!(!fault.fired());
    let error = fund_captured(&store, &names, &captured)
        .await
        .err()
        .expect("shared wallet storage failure");
    assert!(fault.fired());
    assert_eq!(
        error
            .downcast_ref::<rusqlite::Error>()
            .unwrap()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::SystemIoFailure)
    );
    assert!(!startup_local_error(&error));
    drop(fault);
    store
        .call(|s| {
            assert!(s.funding_jobs()?.is_empty());
            assert!(!s.status()?.outgoing_pending);
            Ok(())
        })
        .await?;
    drop(store);
    worker.await?;
    Ok(())
}
