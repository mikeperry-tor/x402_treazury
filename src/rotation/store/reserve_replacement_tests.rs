use super::*;
use crate::rotation::{restriction::FundingRestriction, store::funding::FundingJob};

fn fixture() -> (tempfile::TempDir, Store, FundingJob) {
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
            &test_support::reserves("2"),
            Some(U256::from(1_000_000)),
            0,
        )
        .unwrap();
    store
        .allocate_capacity_kind(&pool, AllocationKind::Small, true)
        .unwrap();
    let job = store.funding_jobs().unwrap().remove(0);
    (dir, store, job)
}
fn complete(store: &Store, job: &FundingJob) {
    store
        .db
        .execute(
            "UPDATE funding_jobs SET state='COMPLETE' WHERE id=?1",
            [&job.id],
        )
        .unwrap();
    store.db.execute("UPDATE funding_progress SET phase='\"COMPLETE\"',last_error='settlement_unverified' WHERE job_id=?1", [&job.id]).unwrap();
    scheduling::migrate_legacy_fixture(&store.db).unwrap();
}
fn prepare(store: &mut Store, job: &FundingJob) {
    prepare_at(store, job, 100, 10000);
}

fn prepare_at(store: &mut Store, job: &FundingJob, expiry: u32, deadline: u64) {
    store
        .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
        .unwrap();
    let revision = store.snapshot().unwrap().0;
    store
        .prepare_with_facts(
            &job.operation_id,
            revision,
            b"next",
            crate::rotation::store::test_support::transaction_raw(expiry).as_slice(),
            Some(TransactionFacts {
                txid: crate::rotation::store::test_support::transaction_txid(expiry),
                expiry_height: expiry,
                amount_zatoshis: 50,
                fee_zatoshis: 10,
                deadline: Some(deadline),
            }),
        )
        .unwrap();
}
fn save_expiry(store: &mut Store, job: &FundingJob) {
    let revision = store.snapshot().unwrap().0;
    let revision = store
        .save_sync_snapshot(
            revision,
            b"canonical expiry fixture",
            Some(SyncObservation {
                phase: SyncPhase::Ready,
                last_error: None,
                snapshot_revision: revision,
                started_snapshot_revision: None,
                checked_at: Some(1),
                checkpoint_at: 1,
                scanned_blocks: 102,
                target_height: Some(102),
                observed_tip_height: Some(102),
                height: Some(102),
                confirmations: 2,
                confirmed_pool_balances_zatoshis: None,
                confirmed_shielded_zatoshis: 0,
                spendable_shielded_zatoshis: 0,
            }),
        )
        .unwrap();
    store
        .db
        .execute(
            "UPDATE outgoing SET state='RESOLVED' WHERE id=?1",
            [&job.operation_id],
        )
        .unwrap();
    store
        .db
        .execute(
            "INSERT INTO expired_operations(id,height,revision) VALUES (?1,102,?2)",
            params![job.operation_id, revision],
        )
        .unwrap();
}

fn binding(store: &Store, job: &FundingJob) -> (Option<String>, i64) {
    store
        .db
        .query_row(
            "SELECT wallet_id,generation FROM reserve_claims WHERE pool_id=?1 AND slot='small'",
            [&job.pool_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

fn assert_balance_demand(store: &mut Store, job: &FundingJob, expected: bool) -> Result<()> {
    for observe_credit in [false, true] {
        let row = store
            .observation_page(&job.pool_id, -1, observe_credit)?
            .into_iter()
            .find(|row| row.wallet.as_ref() == Some(&job.wallet_id))
            .unwrap();
        assert_eq!(row.work.is_some_and(|work| work.scalar_requested), expected);
    }
    Ok(())
}

#[test]
fn balance_maintenance_settles_a_credited_reserve_after_its_source_refund() {
    let (_dir, mut store, job) = fixture();
    store
        .save_fixture_quote(
            &job,
            &serde_json::to_vec(&serde_json::json!({
                "request": {"amount": job.target, "recipient": job.recipient},
            }))
            .unwrap(),
        )
        .unwrap();
    prepare(&mut store, &job);
    store.confirm_spend(&job.operation_id).unwrap();
    store
        .record_provider_outcome(
            &job.id,
            &job.operation_id,
            &crate::rotation::near::SwapStatus::Refunded,
            1,
        )
        .unwrap();
    store
        .finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(100)))
        .unwrap();
    assert!(!store.funding_job(&job.id).unwrap().unwrap().complete);
    let work = store.observation_page(&job.pool_id, -1, true).unwrap();
    assert!(
        work.iter()
            .all(|row| row.work.as_ref().is_none_or(|work| !work.scalar_requested))
    );
    assert!(store.funding_job(&job.id).unwrap().unwrap().complete);
}

#[test]
fn base_maintenance_and_relay_scope_unreadable_funding_job_ids() -> Result<()> {
    let (_dir, mut store, _) = fixture();
    let pool = crate::rotation::test_capacity::declare_and_allocate!(
        store,
        "two_reserves",
        crate::rotation::test_capacity::two_reserves("2"),
        Some(U256::from(1_000_000)),
        0
    )?;
    let mut jobs = store.funding_jobs()?;
    jobs.retain(|job| job.pool_id == pool);
    let (damaged, sibling) = if store.funding_wallet_type(&jobs[0].id)? == "small" {
        (&jobs[0], &jobs[1])
    } else {
        (&jobs[1], &jobs[0])
    };
    store.db.pragma_update(None, "foreign_keys", false)?;
    store.db.execute(
        "UPDATE funding_jobs SET id=X'00' WHERE id=?1",
        [&damaged.id],
    )?;
    store.db.execute(
        "UPDATE wallets SET refresh_pending=1 WHERE id IN (?1,?2)",
        [&damaged.wallet_id, &sibling.wallet_id],
    )?;

    let rows = store.observation_page(&pool, -1, true)?;
    for wallet in [&damaged.wallet_id, &sibling.wallet_id] {
        assert!(rows.iter().any(|row| row.wallet.as_ref() == Some(wallet)
            && row.work.as_ref().is_some_and(|work| work.scalar_requested)));
    }
    assert_eq!(store.relay_funding_obstruction(&pool, false)?, None);
    assert!(store.source_observation(&damaged.operation_id)?.is_none());

    store.db.execute(
        "UPDATE funding_jobs SET completion_outcome='LEGACY_UNCREDITED' WHERE pool_id=?1",
        [&pool],
    )?;
    assert!(store.replaceable_blocked_job(&pool, "small")?.is_none());
    assert_eq!(
        store.replaceable_blocked_job(&pool, "large")?.as_deref(),
        Some(sibling.id.as_str())
    );
    assert!(store.has_refill_vacancy(&pool)?);
    store.finish_balance(&pool, &damaged.wallet_id, Some(U256::ONE))?;
    assert!(funding::initial_credit_recorded(
        &store.db,
        &damaged.wallet_id
    )?);
    assert_eq!(
        store.db.query_row(
            "SELECT role FROM wallets WHERE id=?1",
            [&damaged.wallet_id],
            |row| row.get::<_, String>(0),
        )?,
        "READY"
    );
    assert!(store.source_observation(&damaged.operation_id)?.is_none());
    Ok(())
}

#[test]
fn release_receipt_with_missing_job_binding_still_counts_against_limit() -> Result<()> {
    let (_dir, mut store, original) = fixture();
    let pool = &original.pool_id;
    let policy = ReserveRecoveryPolicy {
        timeout: 5,
        max_unresolved: 1,
    };
    store.save_fixture_quote(
        &original,
        &crate::test_funding_quote::bound(&original.target, &original.recipient, "reserve"),
    )?;
    prepare(&mut store, &original);
    store.request_broadcast(&original.operation_id, 1, 1, false)?;
    store.release_stalled_reserves("pool", pool, 6, policy)?;
    // Confirmation resolves the source input fence while its USDC delivery is pending.
    store.confirm_spend(&original.operation_id)?;
    assert!(!store.reserve_release_available(pool, 1)?);
    let created = store
        .allocate_capacity_kind(pool, AllocationKind::Small, true)?
        .unwrap();
    let replacement = store.funding_job(&created)?.unwrap();
    store.save_fixture_quote(
        &replacement,
        &crate::test_funding_quote::bound(&replacement.target, &replacement.recipient, "reserve"),
    )?;
    prepare_at(&mut store, &replacement, 101, 10_000);
    store.request_broadcast(&replacement.operation_id, 7, 2, false)?;
    let slot = binding(&store, &replacement);
    store.db.pragma_update(None, "foreign_keys", false)?;
    store.db.execute(
        "UPDATE funding_jobs SET id=X'00' WHERE id=?1",
        [&original.id],
    )?;
    assert!(!store.reserve_release_available(pool, 1)?);
    store.release_stalled_reserves("pool", pool, 12, policy)?;
    let releases = read_releases(&store.db)?;
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].operation_id, original.operation_id);
    assert_eq!(binding(&store, &replacement), slot);
    Ok(())
}

#[test]
fn completed_reserve_replacement_preserves_history_and_late_credit_across_restart() {
    let (dir, mut store, job) = fixture();
    complete(&store, &job);
    let original = serde_json::to_value(store.funding_job(&job.id).unwrap()).unwrap();
    let generation = binding(&store, &job).1;
    let before = store.status().unwrap();
    assert!(before.pools[0].funding_degraded);
    assert_eq!(
        before.pools[0].reserve_claims[0]
            .blocked_funding_job_id
            .as_deref(),
        Some(job.id.as_str())
    );
    assert!(!store.treasury_observation_needed(&["pool".into()]).unwrap());
    store.fill_funding_vacancies("pool").unwrap();
    let (replacement, next) = binding(&store, &job);
    let replacement = replacement.unwrap();
    assert_ne!(replacement, job.wallet_id);
    assert_eq!(next, generation + 1);
    assert_eq!(store.funding_jobs().unwrap().len(), 2);
    let fresh = store
        .funding_jobs()
        .unwrap()
        .into_iter()
        .find(|j| j.wallet_id == replacement)
        .unwrap();
    assert_ne!(fresh.operation_id, job.operation_id);
    assert!(store.prepared_bytes(&fresh.operation_id).is_err());
    assert!(store.treasury_observation_needed(&["pool".into()]).unwrap());
    assert!(!store.status().unwrap().pools[0].funding_degraded);
    store.fill_funding_vacancies("pool").unwrap();
    assert_eq!(store.funding_jobs().unwrap().len(), 2);
    assert_eq!(
        serde_json::to_value(store.funding_job(&job.id).unwrap()).unwrap(),
        original
    );
    let id = store.id.clone();
    drop(store);
    let mut store = Store::open(&dir.path().join("state"), &dir.path().join("key"), &id).unwrap();
    store.begin_balance(&job.pool_id, &job.wallet_id).unwrap();
    store
        .finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(2_000_000)))
        .unwrap();
    assert_eq!(binding(&store, &job), (Some(replacement), next));
    let status = store.status().unwrap();
    let old = status.pools[0]
        .addresses
        .iter()
        .find(|w| w.id == job.wallet_id)
        .unwrap();
    assert_eq!(old.role, "RETAINED");
    assert!(old.destination_recorded);
    assert!(
        capacity::payment_ownership(&store.db, &job.pool_id, &job.wallet_id)
            .unwrap()
            .is_some()
    );
    assert!(status.treasury_operations.is_empty());
}

#[test]
fn original_source_must_resolve_before_replacement_and_signed_bytes_survive() {
    let (_dir, mut store, job) = fixture();
    prepare(&mut store, &job);
    complete(&store, &job);
    assert_eq!(store.reconcile_refill("pool").unwrap().tier.unwrap(), None);
    let wake = store.funding_changes.clone();
    assert!(futures_util::FutureExt::now_or_never(wake.notified()).is_none());
    let before = binding(&store, &job);
    store.fill_funding_vacancies("pool").unwrap();
    assert_eq!(binding(&store, &job), before);
    assert_eq!(
        store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
        crate::rotation::store::test_support::transaction_raw(100).as_slice()
    );
    assert!(store.status().unwrap().pools[0].funding_degraded);
    store.confirm_spend(&job.operation_id).unwrap();
    assert!(futures_util::FutureExt::now_or_never(wake.notified()).is_some());
    assert_eq!(store.reconcile_refill("pool").unwrap().tier.unwrap(), None);
    assert_eq!(
        store
            .reconcile_refill_with_recovery(
                "pool",
                10,
                ReserveRecoveryPolicy {
                    timeout: 5,
                    max_unresolved: 1,
                }
            )
            .unwrap()
            .stall_due,
        Some(15)
    );
    assert_eq!(
        store
            .reconcile_refill_with_recovery(
                "pool",
                15,
                ReserveRecoveryPolicy {
                    timeout: 5,
                    max_unresolved: 1,
                }
            )
            .unwrap()
            .tier
            .unwrap(),
        Some(RefillTier::Urgent)
    );
    let original = serde_json::to_value(store.operation(&job.operation_id).unwrap()).unwrap();
    store.fill_funding_vacancies("pool").unwrap();
    assert_ne!(binding(&store, &job).0, before.0);
    assert_eq!(
        serde_json::to_value(store.operation(&job.operation_id).unwrap()).unwrap(),
        original
    );
    assert_eq!(
        store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
        crate::rotation::store::test_support::transaction_raw(100).as_slice()
    );
}

#[test]
fn refund_does_not_remove_urgency_for_a_newly_replaceable_slot() {
    use crate::rotation::near::{Quote, SwapStatus};

    let (_dir, mut store, blocked) = fixture();
    prepare(&mut store, &blocked);
    complete(&store, &blocked);
    // A legacy resolved record can still lack canonical closure evidence.
    store
        .db
        .execute(
            "UPDATE outgoing SET state='RESOLVED' WHERE id=?1",
            [&blocked.operation_id],
        )
        .unwrap();
    let pool = &blocked.pool_id;
    store
        .configure_capacity_group(
            pool,
            Some(U256::from(1_000_000)),
            0,
            &crate::rotation::test_capacity::two_reserves("2"),
        )
        .unwrap();
    let initial = store
        .allocate_capacity_kind(pool, AllocationKind::Large, true)
        .unwrap()
        .unwrap();
    let initial = store.funding_job(&initial).unwrap().unwrap();
    store
        .finish_balance(pool, &initial.wallet_id, Some(U256::from(4_000_000)))
        .unwrap();
    let tx = store.db.transaction().unwrap();
    capacity::consume_reserve(&tx, pool, &initial.wallet_id).unwrap();
    tx.commit().unwrap();
    store.low_balance(pool, &initial.wallet_id).unwrap();
    store.begin_balance(pool, &initial.wallet_id).unwrap();
    store
        .finish_balance(pool, &initial.wallet_id, Some(U256::from(4_000_000)))
        .unwrap();
    assert_eq!(
        store.reconcile_refill("pool").unwrap().tier.unwrap(),
        Some(RefillTier::Urgent)
    );

    store.fill_due_refill("pool").unwrap();
    let replacement = store
        .funding_jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.id != blocked.id && job.id != initial.id)
        .unwrap();
    let quote = Quote {
        sizing_preview: None,
        request: serde_json::json!({"amount":replacement.target,"recipient":replacement.recipient}),
        response: serde_json::json!({}),
        input: 50,
        deadline: u64::MAX,
        deposit: Some("fixture-deposit".into()),
    };
    store
        .save_fixture_quote(&replacement, &serde_json::to_vec(&quote).unwrap())
        .unwrap();
    prepare_at(&mut store, &replacement, 101, u64::MAX);
    store
        .request_broadcast(&replacement.operation_id, 1, 1, false)
        .unwrap();
    for status in [SwapStatus::Failed, SwapStatus::Refunded] {
        store
            .record_provider_outcome(&replacement.id, &replacement.operation_id, &status, 2)
            .unwrap();
        assert!(
            !store
                .funding_retry_allowed(&replacement.id, &replacement.operation_id)
                .unwrap()
        );
        assert_eq!(store.reconcile_refill("pool").unwrap().tier.unwrap(), None);
    }
    save_expiry(&mut store, &blocked);
    assert!(store.funding_expiry_scan_current().unwrap());
    assert!(funding::verified_funding_source_expiry(&store.db, &blocked.operation_id).unwrap());
    assert_eq!(
        store.stalled_reserve_attempt(&blocked.id, false).unwrap(),
        None
    );
    assert!(!store.reserve_source_work_pending(&blocked.id).unwrap());
    assert_eq!(
        store.reconcile_refill("pool").unwrap().tier.unwrap(),
        Some(RefillTier::Urgent)
    );
    assert!(store.operation_pending(&replacement.operation_id).unwrap());

    store
        .finish_balance(pool, &replacement.wallet_id, Some(U256::ONE))
        .unwrap();
    store
        .finish_balance(pool, &replacement.wallet_id, Some(U256::ZERO))
        .unwrap();
    assert_eq!(
        store.reconcile_refill("pool").unwrap().tier.unwrap(),
        Some(RefillTier::Lazy)
    );
}

#[test]
fn late_credit_does_not_spend_an_obsolete_refill_timer() {
    let (_dir, mut store, blocked) = fixture();
    complete(&store, &blocked);
    let pool = &blocked.pool_id;
    store
        .configure_capacity_group(
            pool,
            Some(U256::from(1_000_000)),
            0,
            &crate::rotation::test_capacity::two_reserves("2"),
        )
        .unwrap();
    let active = store
        .allocate_capacity_kind(pool, AllocationKind::Large, true)
        .unwrap()
        .unwrap();
    let active = store.funding_job(&active).unwrap().unwrap();
    store
        .finish_balance(pool, &active.wallet_id, Some(U256::from(4_000_000)))
        .unwrap();
    let tx = store.db.transaction().unwrap();
    capacity::consume_reserve(&tx, pool, &active.wallet_id).unwrap();
    tx.commit().unwrap();
    store
        .allocate_capacity_kind(pool, AllocationKind::Large, true)
        .unwrap()
        .unwrap();
    store
        .finish_balance(pool, &active.wallet_id, Some(U256::ZERO))
        .unwrap();
    store.db.execute("INSERT INTO payment_attempts(id,pool_id,wallet_id,generation,amount,requirements_hash,state) VALUES ('used',?1,?2,0,'1','fixture','POSSIBLY_SUBMITTED')",params![pool, active.wallet_id]).unwrap();
    assert_eq!(
        store.reconcile_refill("pool").unwrap().tier.unwrap(),
        Some(RefillTier::Urgent)
    );

    store
        .finish_balance(pool, &blocked.wallet_id, Some(U256::from(2_000_000)))
        .unwrap();
    store.fill_due_refill("pool").unwrap();
    assert_eq!(store.funding_jobs().unwrap().len(), 3);
    assert_eq!(
        store.reconcile_refill("pool").unwrap().tier.unwrap(),
        Some(RefillTier::Lazy)
    );
    assert_eq!(binding(&store, &blocked), (None, 1));
}

#[test]
fn accepted_calculation_and_archived_pending_source_keep_original_binding() {
    for archived in [false, true] {
        let (_dir, mut store, job) = fixture();
        store
            .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
            .unwrap();
        if archived {
            // Preserve the exact old attempt as recovery history while a new
            // current operation has no source work of its own.
            store.db.execute("INSERT INTO funding_recovery(operation_id,job_id,phase) VALUES (?1,?2,'\"COMPLETE\"')", params![job.operation_id,job.id]).unwrap();
            store
                .db
                .execute(
                    "UPDATE funding_progress SET operation_id='new-operation' WHERE job_id=?1",
                    [&job.id],
                )
                .unwrap();
        }
        complete(&store, &job);
        let before = binding(&store, &job);
        store.fill_funding_vacancies("pool").unwrap();
        assert_eq!(binding(&store, &job), before);
        assert!(!store.status().unwrap().outgoing_pending);
        assert_eq!(store.funding_jobs().unwrap().len(), 1);
    }
}

#[test]
fn disabled_funding_and_noncompleted_or_credited_slots_are_not_replaced() {
    for restriction in [
        FundingRestriction::Paused,
        FundingRestriction::DenyNewFunding,
    ] {
        let (_dir, mut store, job) = fixture();
        complete(&store, &job);
        let before = binding(&store, &job);
        store.funding_restriction = restriction;
        assert!(store.fill_funding_vacancies("pool").is_err());
        assert_eq!(binding(&store, &job), before);
        assert_eq!(store.funding_jobs().unwrap().len(), 1);
    }
    for mutation in [
        "",
        "UPDATE reserve_claims SET enabled=0",
        "UPDATE pools SET enabled=0",
        "UPDATE wallets SET role='RETAINED'",
        "UPDATE reserve_claims SET generation=generation+1",
    ] {
        let (_dir, mut store, job) = fixture();
        if !mutation.is_empty() {
            complete(&store, &job);
            store.db.execute_batch(mutation).unwrap();
        }
        let before = binding(&store, &job);
        store.fill_funding_vacancies("pool").unwrap();
        assert_eq!(binding(&store, &job), before);
    }
    let (_dir, mut store, job) = fixture();
    store
        .finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(1)))
        .unwrap();
    complete(&store, &job);
    let before = binding(&store, &job);
    store.fill_funding_vacancies("pool").unwrap();
    assert_eq!(binding(&store, &job), before);
    assert!(!store.status().unwrap().pools[0].funding_degraded);
}

#[test]
fn blocked_small_source_does_not_hold_completed_large_reserve() {
    let (_dir, mut store, job) = fixture();
    let mut reserves = test_support::reserves("2");
    reserves.large = Some(reserves.small.clone());
    store
        .ensure_capacity_group("pool", &reserves, Some(U256::from(1_000_000)), 0)
        .unwrap();
    store
        .allocate_capacity_kind(&job.pool_id, AllocationKind::Large, true)
        .unwrap();
    let large = store
        .funding_jobs()
        .unwrap()
        .into_iter()
        .find(|j| j.id != job.id)
        .unwrap();
    prepare(&mut store, &job);
    complete(&store, &job);
    complete(&store, &large);
    let small = binding(&store, &job);
    store.fill_funding_vacancies("pool").unwrap();
    assert_eq!(binding(&store, &job), small);
    assert_eq!(store.funding_jobs().unwrap().len(), 3);
    let report = store.status().unwrap();
    let claims = &report.pools[0].reserve_claims;
    assert_eq!(
        claims[0].blocked_funding_job_id.as_deref(),
        Some(job.id.as_str())
    );
    assert!(claims[1].blocked_funding_job_id.is_none());
    assert_ne!(
        claims[1].wallet_id.as_deref(),
        Some(large.wallet_id.as_str())
    );
    assert_eq!(
        store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
        crate::rotation::store::test_support::transaction_raw(100).as_slice()
    );
}

#[test]
fn proven_expired_source_can_be_replaced_without_erasing_expiry_or_bytes() {
    let (_dir, mut store, job) = fixture();
    prepare(&mut store, &job);
    complete(&store, &job);
    save_expiry(&mut store, &job);
    let before = binding(&store, &job);
    store.fill_funding_vacancies("pool").unwrap();
    assert_ne!(binding(&store, &job).0, before.0);
    assert_eq!(
        store.operation(&job.operation_id).unwrap().submission,
        "EXPIRED"
    );
    assert_eq!(
        store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
        crate::rotation::store::test_support::transaction_raw(100).as_slice()
    );
}

#[test]
fn never_credited_destination_closes_only_when_every_original_source_cannot_deliver() {
    for source in [
        "unprepared",
        "accepted",
        "pending",
        "expired",
        "confirmed",
        "unknown",
    ] {
        let (_dir, mut store, job) = fixture();
        if source == "accepted" {
            store
                .accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)
                .unwrap();
        } else if source != "unprepared" {
            if source == "unknown" {
                store
                    .save_fixture_quote(
                        &job,
                        &crate::test_funding_quote::bound(&job.target, &job.recipient, "reserve"),
                    )
                    .unwrap();
            }
            prepare(&mut store, &job);
            match source {
                "expired" => {
                    let revision = store.snapshot().unwrap().0;
                    store
                        .db
                        .execute(
                            "UPDATE outgoing SET state='RESOLVED' WHERE id=?1",
                            [&job.operation_id],
                        )
                        .unwrap();
                    store
                        .db
                        .execute(
                            "INSERT INTO expired_operations(id,height,revision) VALUES(?1,101,?2)",
                            params![job.operation_id, revision],
                        )
                        .unwrap();
                }
                "confirmed" => store.confirm_spend(&job.operation_id).unwrap(),
                "unknown" => {
                    // A real send intent, unlike a private signed result, leaves
                    // bridge delivery uncertain after losing its response.
                    store
                        .request_broadcast(&job.operation_id, 1, 1, false)
                        .unwrap();
                    store
                        .db
                        .execute(
                            "UPDATE outgoing SET state='RESOLVED' WHERE id=?1",
                            [&job.operation_id],
                        )
                        .unwrap();
                }
                _ => {}
            }
        }
        complete(&store, &job);
        let closed = matches!(source, "unprepared" | "expired");
        assert_eq!(
            !funding::destination_obligation_pending(&store.db, &job.wallet_id).unwrap(),
            closed,
            "{source}"
        );
        assert!(
            !funding::initial_credit_recorded(&store.db, &job.wallet_id).unwrap(),
            "closure is not positive credit"
        );
        // A confirmed archived deposit remains capable of delivery even if the
        // current operation never started. Every attempt must close together.
        store.db.execute("INSERT INTO funding_recovery(operation_id,job_id,phase) VALUES('archived',?1,'\"COMPLETE\"')",[&job.id]).unwrap();
        let facts = serde_json::to_string(&TransactionFacts {
            txid: "archive".into(),
            expiry_height: 100,
            amount_zatoshis: 1,
            fee_zatoshis: 1,
            deadline: None,
        })
        .unwrap();
        let revision = store.snapshot().unwrap().0;
        store.db.execute("INSERT INTO outgoing(id,state,raw,revision,preparation) VALUES('archived','RESOLVED',X'00',?1,X'00')",[revision]).unwrap();
        store.db.execute("INSERT INTO treasury_operations(id,facts,submission,attempts) VALUES('archived',?1,'CONFIRMED',1)",[facts]).unwrap();
        assert!(
            funding::destination_obligation_pending(&store.db, &job.wallet_id).unwrap(),
            "{source}: archived deposit still owns delivery uncertainty"
        );
    }
}

#[test]
fn replacement_logs_recovery_once_and_pending_source_as_delay() {
    if crate::test_log_capture::run_in_child(
        "rotation::store::reserve_replacement::tests::replacement_logs_recovery_once_and_pending_source_as_delay",
    ) {
        return;
    }
    let (_dir, mut store, job) = fixture();
    prepare(&mut store, &job);
    complete(&store, &job);
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(log.reopen().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    store.fill_funding_vacancies("pool").unwrap();
    store.report_blocked_reserves("pool").unwrap();
    save_expiry(&mut store, &job);
    store.fill_funding_vacancies("pool").unwrap();
    store.fill_funding_vacancies("pool").unwrap();
    let logged = std::fs::read_to_string(log.path()).unwrap();
    assert!(
        logged.contains("INFO") && logged.contains("awaiting automatic replacement checks"),
        "{logged}"
    );
    assert_eq!(
        logged
            .matches("a fresh reserve will be allocated automatically")
            .count(),
        1,
        "{logged}"
    );
    assert!(
        !logged.contains("WARN") && !logged.contains("ERROR"),
        "{logged}"
    );
    assert!(
        !logged.contains("exact signed bytes") && !logged.contains("settlement_unverified"),
        "{logged}"
    );
}

#[test]
fn closed_source_startup_notice_reports_pending_checks_without_mutating_inventory() {
    if crate::test_log_capture::run_in_child(
        "rotation::store::reserve_replacement::tests::closed_source_startup_notice_reports_pending_checks_without_mutating_inventory",
    ) {
        return;
    }
    let (_dir, mut store, job) = fixture();
    prepare(&mut store, &job);
    complete(&store, &job);
    store.confirm_spend(&job.operation_id).unwrap();
    let before = binding(&store, &job);
    let changes = store.db.total_changes();
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(log.reopen().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    store.report_blocked_reserves("pool").unwrap();
    assert_eq!(binding(&store, &job), before);
    assert_eq!(store.db.total_changes(), changes);
    let logged = std::fs::read_to_string(log.path()).unwrap();
    assert!(
        logged.contains("awaiting automatic replacement checks"),
        "{logged}"
    );
    assert!(
        logged.contains(&job.id) && logged.contains("small"),
        "{logged}"
    );
    assert!(
        !logged.contains("waiting for original Zcash source ownership to resolve"),
        "{logged}"
    );
    assert_eq!(
        store.operation(&job.operation_id).unwrap().submission,
        "CONFIRMED"
    );
    store.fill_funding_vacancies("pool").unwrap();
    assert_eq!(binding(&store, &job), before);
}

#[test]
fn diagnostic_phase_does_not_prevent_closed_source_inventory_replacement() {
    let (_dir, mut store, job) = fixture();
    complete(&store, &job);
    store
        .db
        .execute(
            "UPDATE funding_progress SET phase='\"RECOVERY_REQUIRED\"' WHERE job_id=?1",
            [&job.id],
        )
        .unwrap();
    let original = serde_json::to_value(store.funding_job(&job.id).unwrap()).unwrap();
    let before = binding(&store, &job);
    store.fill_funding_vacancies("pool").unwrap();
    assert_ne!(binding(&store, &job).0, before.0);
    assert_eq!(
        serde_json::to_value(store.funding_job(&job.id).unwrap()).unwrap(),
        original
    );
}

#[test]
fn resolved_signed_record_without_confirmation_or_expiry_keeps_slot() {
    let (_dir, mut store, job) = fixture();
    prepare(&mut store, &job);
    complete(&store, &job);
    store
        .db
        .execute(
            "UPDATE outgoing SET state='RESOLVED' WHERE id=?1",
            [&job.operation_id],
        )
        .unwrap();
    store
        .db
        .execute(
            "DELETE FROM treasury_operations WHERE id=?1",
            [&job.operation_id],
        )
        .unwrap();
    let before = binding(&store, &job);
    store.fill_funding_vacancies("pool").unwrap();
    assert_eq!(binding(&store, &job), before);
    assert_eq!(
        store.prepared_bytes(&job.operation_id).unwrap().as_slice(),
        crate::rotation::store::test_support::transaction_raw(100).as_slice()
    );
}

#[test]
fn bootstrap_follows_only_abandoned_generations_and_stops_after_credited_successor_is_consumed() {
    let (_dir, mut store, job) = fixture();
    let captured = store
        .startup_groups(&["pool".into()])
        .unwrap()
        .remove(0)
        .claims;
    assert_eq!(
        store.startup_claim_paths(&job.pool_id, &captured).unwrap()[0]
            .job
            .id,
        job.id
    );
    complete(&store, &job);
    assert_eq!(
        store.startup_obstruction("pool", &captured).unwrap(),
        Some(vec![(
            job.id.clone(),
            "completed_uncredited_reserve_requires_replacement"
        )])
    );
    store
        .replace_completed_reserve(&job.pool_id, AllocationKind::Small)
        .unwrap();
    assert!(
        store
            .startup_claim_paths(&job.pool_id, &captured)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .startup_claim_balances(&job.pool_id, &captured)
            .is_err()
    );
    store.fill_funding_vacancies("pool").unwrap();
    let first = store
        .startup_claim_paths(&job.pool_id, &captured)
        .unwrap()
        .remove(0)
        .job;
    assert_ne!(first.id, job.id);
    complete(&store, &first);
    store.fill_funding_vacancies("pool").unwrap();
    let credited = store
        .startup_claim_paths(&job.pool_id, &captured)
        .unwrap()
        .remove(0)
        .job;
    assert_ne!(credited.id, first.id);
    store
        .finish_balance(
            &job.pool_id,
            &credited.wallet_id,
            Some(U256::from(2_000_000)),
        )
        .unwrap();
    let candidate = crate::rotation::manager::PaymentCandidateHandle {
        wallet: credited.wallet_id.clone(),
        address: credited.recipient.clone(),
    };
    let admission = store
        .prepare_advisory_payment(&job.pool_id, U256::from(1), "fixture", &candidate)
        .unwrap();
    let now = crate::rotation::base::now().unwrap();
    store
        .journal_authorization(
            &admission,
            Authorization {
                payer: credited.recipient.clone(),
                payee: "0x0000000000000000000000000000000000000001".into(),
                nonce: format!("{:064x}", 1),
                valid_after: now,
                valid_before: now + 3600,
            },
            None,
        )
        .unwrap();
    store.fill_funding_vacancies("pool").unwrap();
    assert_ne!(
        binding(&store, &job).0.as_deref(),
        Some(credited.wallet_id.as_str())
    );
    let paths = store.startup_claim_paths(&job.pool_id, &captured).unwrap();
    assert_eq!(paths[0].job.id, credited.id);
    assert!(paths[0].destination_ready);
    assert_eq!(
        store
            .startup_claim_balances(&job.pool_id, &captured)
            .unwrap(),
        vec![("small".into(), "1.999999".into())]
    );
    assert!(store.status().unwrap().treasury_operations.is_empty());
}

#[test]
fn original_late_credit_can_complete_bootstrap_without_reclaiming_replacement() {
    let (_dir, mut store, job) = fixture();
    let captured = store
        .startup_groups(&["pool".into()])
        .unwrap()
        .remove(0)
        .claims;
    complete(&store, &job);
    store.fill_funding_vacancies("pool").unwrap();
    let replacement = binding(&store, &job);
    store
        .finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(1_000_000)))
        .unwrap();
    let paths = store.startup_claim_paths(&job.pool_id, &captured).unwrap();
    assert_eq!(paths[0].job.id, job.id);
    assert!(paths[0].destination_ready);
    assert_eq!(
        store
            .startup_claim_balances(&job.pool_id, &captured)
            .unwrap(),
        vec![("small".into(), "1.000000".into())]
    );
    assert_eq!(binding(&store, &job), replacement);
}

#[test]
fn offline_release_uses_exact_job_and_acknowledges_without_touching_successor() -> Result<()> {
    let (dir, mut store, job) = fixture();
    prepare(&mut store, &job);
    let next_operation = Uuid::new_v4().to_string();
    store.db.execute(
        "INSERT INTO funding_recovery(operation_id,job_id,phase)
         SELECT operation_id,job_id,phase FROM funding_progress WHERE job_id=?1",
        [&job.id],
    )?;
    store.db.execute(
        "UPDATE funding_progress SET operation_id=?2 WHERE job_id=?1",
        params![job.id, next_operation],
    )?;
    let before = binding(&store, &job);
    store
        .db
        .execute("UPDATE reserve_claims SET enabled=0", [])?;
    assert!(store.release_reserve(&job.operation_id).is_err());
    assert_eq!(binding(&store, &job), before);
    store
        .db
        .execute("UPDATE reserve_claims SET enabled=1", [])?;
    store
        .db
        .execute("UPDATE wallets SET role='READY',key=x'00'", [])?;
    store.db.execute(
        "INSERT INTO funding_health(job_id,timed_out) VALUES (?1,1)",
        [&job.id],
    )?;
    let original = store.prepared_bytes(&job.operation_id)?;
    let (receipt, group, status) = store.release_reserve(&job.operation_id)?;
    assert_eq!(status, "released");
    assert_eq!(group, job.pool_name);
    assert_eq!(receipt.operation_id, job.operation_id);
    assert_eq!(receipt.job_id, job.id);
    assert_eq!(binding(&store, &job), (None, before.1 + 1));
    assert_eq!(store.funding_jobs()?.len(), 1);
    assert!(!store.status()?.pools[0].funding_degraded);
    assert!(
        store
            .request_broadcast_checked(&job.operation_id, 1, 1, true)
            .is_err()
    );
    assert!(
        store
            .accept_preparation(&next_operation, Some(&job.pool_id), 60, None)
            .is_err()
    );
    assert_eq!(
        store.prepared_bytes(&job.operation_id)?.as_slice(),
        original.as_slice()
    );
    assert!(store.operation_pending(&job.operation_id)?);
    assert_eq!(store.operation(&job.operation_id)?.attempts, 0);

    // A prior automatic release of this job can be acknowledged through an alias.
    store
        .db
        .execute("UPDATE reserve_releases SET kind='automatic'", [])?;
    store.allocate_capacity_kind(&job.pool_id, AllocationKind::Small, true)?;
    let successor = binding(&store, &job);
    let id = store.id().to_owned();
    drop(store);
    let mut store = Store::open(&dir.path().join("state"), &dir.path().join("key"), &id)?;
    let (acknowledged, _, status) = store.release_reserve(&next_operation)?;
    assert_eq!(status, "acknowledged");
    assert_eq!(acknowledged, receipt);
    assert_eq!(
        store.release_reserve(&job.operation_id)?.2,
        "already_released"
    );
    assert_eq!(binding(&store, &job), successor);
    assert!(store.status()?.reserve_releases.contains(&receipt));
    Ok(())
}

#[test]
fn automatic_release_budget_rearms_after_late_credit_and_never_replays_originals() -> Result<()> {
    use crate::rotation::near::SwapStatus;

    let (_dir, mut store, small) = fixture();
    let pool = &small.pool_id;
    store.configure_capacity_group(
        pool,
        Some(U256::from(1_000_000)),
        0,
        &crate::rotation::test_capacity::two_reserves("2"),
    )?;
    let second = store
        .allocate_capacity_kind(pool, AllocationKind::Large, true)?
        .unwrap();
    let large = store.funding_job(&second)?.unwrap();
    for (job, status) in [
        (&small, SwapStatus::Refunded),
        (&large, SwapStatus::Processing),
    ] {
        let quote = serde_json::to_vec(&serde_json::json!({
            "request": {"amount":job.target,"recipient":job.recipient},
            "response": {}, "input": 50, "deadline": 1000,
        }))?;
        store.save_fixture_quote(job, &quote)?;
        prepare(&mut store, job);
        let first_submission = if job.id == small.id { 1 } else { 2 };
        store.request_broadcast(&job.operation_id, first_submission, 1, false)?;
        store.confirm_spend(&job.operation_id)?;
        store.record_provider_outcome(&job.id, &job.operation_id, &status, 2)?;
    }
    let disabled = ReserveRecoveryPolicy {
        timeout: 5,
        max_unresolved: 0,
    };
    assert_eq!(
        store.release_stalled_reserves("pool", pool, 100, disabled)?,
        None
    );
    assert!(store.status()?.reserve_releases.is_empty());
    let enabled = ReserveRecoveryPolicy {
        timeout: 5,
        max_unresolved: 1,
    };
    assert_eq!(
        store.release_stalled_reserves("pool", pool, 5, enabled)?,
        Some(6)
    );
    assert!(store.status()?.reserve_releases.is_empty());
    assert_eq!(
        store.release_stalled_reserves("pool", pool, 6, enabled)?,
        Some(7)
    );
    let status = store.status()?;
    assert_eq!(status.reserve_releases.len(), 1);
    assert_eq!(status.reserve_releases[0].job_id, small.id);
    assert_eq!(status.reserve_releases[0].kind, "automatic");
    assert_eq!(
        status.pools[0].reserve_claims[1].wallet_id.as_deref(),
        Some(large.wallet_id.as_str())
    );
    assert_eq!(store.funding_jobs()?.len(), 2);
    assert_eq!(store.operation(&small.operation_id)?.attempts, 1);
    assert_eq!(store.operation(&large.operation_id)?.attempts, 1);

    assert_eq!(
        store.release_stalled_reserves("pool", pool, 7, enabled)?,
        None
    );
    assert_eq!(store.status()?.reserve_releases.len(), 1);
    store.finish_balance(pool, &small.wallet_id, Some(U256::ONE))?;
    assert_eq!(
        store.release_stalled_reserves("pool", pool, 7, enabled)?,
        None
    );
    let status = store.status()?;
    assert_eq!(status.reserve_releases.len(), 2);
    assert!(
        status.pools[0]
            .reserve_claims
            .iter()
            .all(|claim| claim.wallet_id.is_none())
    );
    assert_eq!(store.funding_jobs()?.len(), 2);
    Ok(())
}

#[test]
fn automatic_release_freezes_age_for_archived_disclosure_with_unsigned_current() -> Result<()> {
    use crate::rotation::near::SwapStatus;

    let (_dir, mut store, job) = fixture();
    let quote = serde_json::to_vec(&serde_json::json!({
        "request": {"amount":job.target,"recipient":job.recipient},
        "response": {}, "input": 50, "deadline": 1000,
    }))?;
    store.save_fixture_quote(&job, &quote)?;
    prepare(&mut store, &job);
    store.request_broadcast(&job.operation_id, 1, 1, false)?;
    store.confirm_spend(&job.operation_id)?;
    store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Processing, 2)?;
    store.db.execute(
        "INSERT INTO funding_recovery(operation_id,job_id,phase,quote,provider_observed_at)
         SELECT operation_id,job_id,phase,quote,provider_observed_at FROM funding_progress WHERE job_id=?1",
        [&job.id],
    )?;
    let alias = Uuid::new_v4().to_string();
    store.db.execute(
        "UPDATE funding_progress SET operation_id=?2,quote=NULL,provider_observed_at=NULL WHERE job_id=?1",
        params![job.id,alias],
    )?;
    store
        .db
        .execute("UPDATE funding_health SET started_at=NULL", [])?;
    let policy = ReserveRecoveryPolicy {
        timeout: 10,
        max_unresolved: 1,
    };
    assert_eq!(
        store.release_stalled_reserves("pool", &job.pool_id, 3, policy)?,
        Some(12)
    );
    store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Processing, 10)?;
    assert_eq!(
        store.release_stalled_reserves("pool", &job.pool_id, 11, policy)?,
        Some(12)
    );
    store.release_stalled_reserves("pool", &job.pool_id, 12, policy)?;
    assert_eq!(
        store.status()?.reserve_releases[0].operation_id,
        job.operation_id
    );
    assert!(
        store
            .accept_preparation(&alias, Some(&job.pool_id), 60, None)
            .is_err()
    );
    Ok(())
}

#[test]
fn damaged_ready_signer_does_not_block_automatic_release_of_another_reserve() -> Result<()> {
    let (_dir, mut store, ready) = fixture();
    let pool = &ready.pool_id;
    store.configure_capacity_group(
        pool,
        Some(U256::from(1_000_000)),
        0,
        &crate::rotation::test_capacity::two_reserves("2"),
    )?;
    let job = store
        .allocate_capacity_kind(pool, AllocationKind::Large, true)?
        .unwrap();
    let stalled = store.funding_job(&job)?.unwrap();
    store.finish_balance(pool, &ready.wallet_id, Some(U256::ONE))?;
    store.db.execute(
        "UPDATE wallets SET key=x'00' WHERE id=?1",
        [&ready.wallet_id],
    )?;
    store.save_fixture_quote(
        &stalled,
        &crate::test_funding_quote::bound(&stalled.target, &stalled.recipient, "reserve"),
    )?;
    prepare(&mut store, &stalled);
    store.request_broadcast(&stalled.operation_id, 1, 1, false)?;

    assert_eq!(store.refill_wallet_health(pool)?.0, RefillTier::Urgent);
    let policy = ReserveRecoveryPolicy {
        timeout: 5,
        max_unresolved: 1,
    };
    store.release_stalled_reserves("pool", pool, 6, policy)?;
    assert_eq!(store.status()?.reserve_releases[0].job_id, stalled.id);
    assert_eq!(
        binding(&store, &ready).0.as_deref(),
        Some(ready.wallet_id.as_str())
    );
    Ok(())
}

#[test]
fn unreadable_ready_reserve_fields_do_not_block_a_sibling_release() -> Result<()> {
    for damage in [
        Some("UPDATE funding_progress SET operation_id=X'FF' WHERE job_id=?1"),
        Some(
            "UPDATE wallets SET balance=X'FF' WHERE id=(SELECT wallet_id FROM funding_jobs WHERE id=?1)",
        ),
        None,
    ] {
        let (_dir, mut store, ready) = fixture();
        let pool = &ready.pool_id;
        store.configure_capacity_group(
            pool,
            Some(U256::from(1_000_000)),
            0,
            &crate::rotation::test_capacity::two_reserves("2"),
        )?;
        let job = store
            .allocate_capacity_kind(pool, AllocationKind::Large, true)?
            .unwrap();
        let stalled = store.funding_job(&job)?.unwrap();
        store.save_fixture_quote(
            &stalled,
            &crate::test_funding_quote::bound(&stalled.target, &stalled.recipient, "reserve"),
        )?;
        prepare(&mut store, &stalled);
        store.request_broadcast(&stalled.operation_id, 1, 1, false)?;
        store.finish_balance(pool, &ready.wallet_id, Some(U256::ONE))?;
        store.db.execute(
            "UPDATE wallets SET key=X'00' WHERE id=?1",
            [&ready.wallet_id],
        )?;
        if let Some(damage) = damage {
            store.db.execute(damage, [&ready.id])?;
        } else {
            store.db.pragma_update(None, "foreign_keys", false)?;
            store.db.execute(
                "UPDATE funding_progress SET job_id=X'FF' WHERE job_id=?1",
                [&ready.id],
            )?;
            store
                .db
                .execute("UPDATE funding_jobs SET id=X'FF' WHERE id=?1", [&ready.id])?;
        }
        let prior = binding(&store, &ready);

        store.reconcile_refill_with_recovery(
            "pool",
            6,
            ReserveRecoveryPolicy {
                timeout: 5,
                max_unresolved: 1,
            },
        )?;
        let releases = read_releases(&store.db)?;
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].job_id, stalled.id);
        if damage.is_some_and(|sql| sql.contains("SET balance=")) {
            assert_eq!(binding(&store, &ready), (None, 1));
        } else {
            assert_eq!(binding(&store, &ready), prior);
        }
    }
    Ok(())
}

#[test]
fn damaged_funded_reserve_uses_the_stall_bound_until_closed_or_acknowledged() -> Result<()> {
    let (_dir, mut store, job) = fixture();
    store.save_fixture_quote(
        &job,
        &crate::test_funding_quote::bound(&job.target, &job.recipient, "damaged signer"),
    )?;
    prepare(&mut store, &job);
    store.request_broadcast(&job.operation_id, 1, 1, false)?;
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(100)))?;
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(12)))?;
    store
        .db
        .execute("UPDATE wallets SET key=x'00' WHERE id=?1", [&job.wallet_id])?;
    let policy = ReserveRecoveryPolicy {
        timeout: 5,
        max_unresolved: 1,
    };
    store.reconcile_refill_with_recovery("pool", 6, policy)?;
    assert_eq!(store.status()?.reserve_releases[0].job_id, job.id);
    assert!(store.released_credit_pending(&job.id)?);
    assert_balance_demand(&mut store, &job, true)?;
    store.record_provider_outcome(
        &job.id,
        &job.operation_id,
        &crate::rotation::near::SwapStatus::Success,
        7,
    )?;
    assert_balance_demand(&mut store, &job, false)?;
    assert!(store.wallet_retirement_delivery_pending(&job.wallet_id)?);
    assert!(!store.reserve_release_available(&job.pool_id, 1)?);
    assert_eq!(store.release_reserve(&job.operation_id)?.2, "acknowledged");
    assert!(store.reserve_release_available(&job.pool_id, 1)?);
    Ok(())
}

#[test]
fn damaged_ready_signer_releases_exact_claim_with_automatic_stalls_disabled() -> Result<()> {
    for mismatch in [false, true] {
        let (_dir, mut store, job) = fixture();
        store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::ONE))?;
        let prior = binding(&store, &job);
        assert_eq!(prior.0.as_deref(), Some(job.wallet_id.as_str()));
        if mismatch {
            let replacement = EvmSigner::random();
            store.set_wallet_secret_for_test(
                &job.pool_id,
                &job.wallet_id,
                replacement.to_bytes().as_slice(),
            )?;
        } else {
            store
                .db
                .execute("UPDATE wallets SET key=x'00' WHERE id=?1", [&job.wallet_id])?;
        }
        let ciphertext: Vec<u8> = store.db.query_row(
            "SELECT key FROM wallets WHERE id=?1",
            [&job.wallet_id],
            |r| r.get(0),
        )?;
        let disabled = ReserveRecoveryPolicy {
            timeout: 10,
            max_unresolved: 0,
        };
        let state = store.reconcile_refill_with_recovery("pool", 1, disabled)?;
        assert_eq!(state.tier?, Some(RefillTier::Urgent));
        assert_eq!(binding(&store, &job), (None, prior.1 + 1));
        let saved: (String, Vec<u8>) = store.db.query_row(
            "SELECT role,key FROM wallets WHERE id=?1",
            [&job.wallet_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(saved, ("RETAINED".to_owned(), ciphertext));
        assert!(funding::initial_credit_recorded(&store.db, &job.wallet_id)?);
        assert!(store.status()?.reserve_releases.is_empty());
    }
    Ok(())
}

#[test]
fn accepted_ready_preparation_blocks_deterministic_release_until_closed() -> Result<()> {
    let (_dir, mut store, job) = fixture();
    store.accept_preparation(&job.operation_id, Some(&job.pool_id), 60, None)?;
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::ONE))?;
    store
        .db
        .execute("UPDATE wallets SET key=x'00' WHERE id=?1", [&job.wallet_id])?;
    let prior = binding(&store, &job);
    store.repair_damaged_ready_reserves("pool", &job.pool_id)?;
    assert_eq!(binding(&store, &job), prior);
    assert!(store.reserve_source_work_pending(&job.id)?);

    store.close_unpublished_preparations()?;
    assert!(!store.reserve_source_work_pending(&job.id)?);
    store.repair_damaged_ready_reserves("pool", &job.pool_id)?;
    assert_eq!(binding(&store, &job), (None, prior.1 + 1));
    Ok(())
}

#[test]
fn expired_completed_reserve_requires_current_scan_before_deterministic_release() -> Result<()> {
    let (_dir, mut store, job) = fixture();
    prepare(&mut store, &job);
    complete(&store, &job);
    save_expiry(&mut store, &job);
    assert!(
        store
            .replaceable_blocked_job(&job.pool_id, "small")?
            .is_some()
    );
    store.set_sync_phase(SyncPhase::Preparing)?;
    assert!(
        store
            .replaceable_blocked_job(&job.pool_id, "small")?
            .is_none()
    );
    store.set_sync_phase(SyncPhase::Ready)?;
    assert!(
        store
            .replaceable_blocked_job(&job.pool_id, "small")?
            .is_some()
    );
    Ok(())
}

#[test]
fn empty_attempt_inventory_cannot_prove_completed_reserve_safe_to_replace() -> Result<()> {
    let (_dir, store, job) = fixture();
    complete(&store, &job);
    store
        .db
        .execute("DELETE FROM funding_progress WHERE job_id=?1", [&job.id])?;
    let error = store.stalled_reserve_attempt(&job.id, false).unwrap_err();
    assert!(error.is::<funding::FundingAttemptEvidenceError>());
    assert!(error.is::<scheduling::FundingDecodeFailure>());
    Ok(())
}

#[test]
fn released_unpublished_job_is_retirement_eligible_without_completion_projection() -> Result<()> {
    let (_dir, mut store, job) = fixture();
    store.apply_retirement_tolerance(&job.pool_name, 1_000)?;
    assert_eq!(store.release_reserve(&job.operation_id)?.2, "released");
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::ZERO))?;
    assert!(store.retirement_eligible(&job.pool_id, &job.wallet_id)?);
    Ok(())
}

#[test]
fn manual_ready_release_keeps_late_credit_observable_when_success_precedes_vanished_credit()
-> Result<()> {
    use crate::rotation::near::SwapStatus;

    let (dir, mut store, job) = fixture();
    let quote = serde_json::to_vec(&serde_json::json!({
        "request": {"amount":job.target,"recipient":job.recipient},
        "response": {}, "input": 50, "deadline": 1000,
    }))?;
    store.save_fixture_quote(&job, &quote)?;
    prepare(&mut store, &job);
    store.request_broadcast(&job.operation_id, 1, 1, false)?;
    store.confirm_spend(&job.operation_id)?;
    store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Success, 2)?;
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::ONE))?;
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::ZERO))?;
    assert_eq!(store.release_reserve(&job.operation_id)?.2, "released");
    assert!(store.released_credit_pending(&job.id)?);
    assert!(store.wallet_retirement_delivery_pending(&job.wallet_id)?);
    assert!(
        store
            .reserve_probe_query(&job.pool_id, &job.wallet_id, false)?
            .is_none()
    );
    assert_eq!(store.status()?.reserve_releases[0].kind, "manual");
    assert_balance_demand(&mut store, &job, true)?;
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(7)))?;
    assert_balance_demand(&mut store, &job, false)?;

    let id = store.id().to_owned();
    drop(store);
    let mut store = Store::open(&dir.path().join("state"), &dir.path().join("key"), &id)?;
    assert_balance_demand(&mut store, &job, false)?;
    store.apply_retirement_tolerance(&job.pool_name, 1_000)?;
    assert!(!store.retirement_eligible(&job.pool_id, &job.wallet_id)?);
    assert!(store.current_funding_claim(&job.id).is_err());
    assert_eq!(binding(&store, &job), (None, 1));
    store.low_balance(&job.pool_id, &job.wallet_id)?;
    assert_balance_demand(&mut store, &job, true)?;
    store.begin_balance(&job.pool_id, &job.wallet_id)?;
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::from(7)))?;
    assert_balance_demand(&mut store, &job, false)?;
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::ZERO))?;
    assert_balance_demand(&mut store, &job, true)?;
    assert!(funding::initial_credit_recorded(&store.db, &job.wallet_id)?);
    assert!(!store.retirement_eligible(&job.pool_id, &job.wallet_id)?);
    Ok(())
}

#[test]
fn released_ready_balance_checks_continue_for_a_reconfirmed_archived_source() -> Result<()> {
    use crate::rotation::near::SwapStatus;

    let (_dir, mut store, old) = fixture();
    let quote = crate::test_funding_quote::bound(&old.target, &old.recipient, "original");
    store.save_fixture_quote(&old, &quote)?;
    prepare(&mut store, &old);
    store.request_broadcast(&old.operation_id, 1, 1, false)?;
    save_expiry(&mut store, &old);
    store.reauthorize_closed_funding_for_operation(&old.id, &old.operation_id)?;
    let current = store.funding_job(&old.id)?.unwrap();
    let quote =
        crate::test_funding_quote::bound(&current.target, &current.recipient, "replacement");
    store.save_fixture_quote(&current, &quote)?;
    prepare_at(&mut store, &current, 200, 10000);
    store.request_broadcast_checked(&current.operation_id, 2, 102, false)?;
    store.confirm_spend(&old.operation_id)?;
    store.confirm_spend(&current.operation_id)?;
    store.record_provider_outcome(&current.id, &current.operation_id, &SwapStatus::Success, 3)?;
    store.finish_balance(&old.pool_id, &old.wallet_id, Some(U256::ONE))?;
    store.release_reserve(&current.operation_id)?;
    assert_balance_demand(&mut store, &old, true)?;
    store.record_provider_outcome(&old.id, &old.operation_id, &SwapStatus::Success, 4)?;
    assert_balance_demand(&mut store, &old, false)?;
    assert!(store.wallet_retirement_delivery_pending(&old.wallet_id)?);
    Ok(())
}

#[test]
fn confirmed_legacy_refund_uses_deterministic_release_without_an_automatic_allowance() -> Result<()>
{
    use crate::rotation::near::{PUBLIC_REFUND_UA, SwapStatus};

    let (_dir, mut store, job) = fixture();
    let quote = serde_json::to_vec(&serde_json::json!({
        "request": {"amount":job.target,"recipient":job.recipient,"refundTo":PUBLIC_REFUND_UA},
        "response": {}, "input": 50, "deadline": 1000, "deposit":"saved-deposit",
    }))?;
    store.save_fixture_quote(&job, &quote)?;
    prepare(&mut store, &job);
    store.request_broadcast(&job.operation_id, 1, 1, false)?;
    store.confirm_spend(&job.operation_id)?;
    store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Failed, 2)?;
    complete(&store, &job);
    let policy = ReserveRecoveryPolicy {
        timeout: 5,
        max_unresolved: 0,
    };
    assert_eq!(
        store
            .reconcile_refill_with_recovery("pool", 10, policy)?
            .tier?,
        None
    );
    let revision = store.snapshot()?.0;
    store.observe_funding_refund(&job.id, &job.operation_id, revision, true)?;
    assert!(store.funding_refund_observed(&job.operation_id)?);
    assert!(store.stalled_reserve_attempt(&job.id, false)?.is_some());
    store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Refunded, 3)?;
    assert_eq!(
        store
            .reconcile_refill_with_recovery("pool", 10, policy)?
            .tier?,
        Some(RefillTier::Urgent)
    );
    store.fill_due_refill("pool")?;
    assert_ne!(
        binding(&store, &job).0.as_deref(),
        Some(job.wallet_id.as_str())
    );
    assert!(store.status()?.reserve_releases.is_empty());
    assert_eq!(store.operation(&job.operation_id)?.attempts, 1);
    Ok(())
}

#[test]
fn damaged_ready_signer_with_corrupt_funding_row_uses_bounded_stall_release() -> Result<()> {
    let (_dir, mut store, job) = fixture();
    store.finish_balance(&job.pool_id, &job.wallet_id, Some(U256::ONE))?;
    store
        .db
        .execute("UPDATE wallets SET key=x'00' WHERE id=?1", [&job.wallet_id])?;
    store.db.execute(
        "UPDATE funding_progress SET quote=x'00' WHERE job_id=?1",
        [&job.id],
    )?;
    store.db.execute(
        "INSERT INTO funding_health(job_id,started_at) VALUES (?1,'bad')",
        [&job.id],
    )?;
    let prior = binding(&store, &job);

    // Deterministic repair stays fail-closed when the funding row is unreadable.
    store.repair_damaged_ready_reserves("pool", &job.pool_id)?;
    assert_eq!(binding(&store, &job), prior);

    // With automatic detachment disabled, reserve_stalls still names the exact operation.
    let disabled = ReserveRecoveryPolicy {
        timeout: 5,
        max_unresolved: 0,
    };
    store
        .reserve_recovery_policies
        .insert(job.pool_id.clone(), ("pool".to_owned(), disabled));
    assert_eq!(
        store.release_stalled_reserves("pool", &job.pool_id, 100, disabled)?,
        Some(105)
    );
    let stalls = store.reserve_stalls(&job.pool_id, 105)?;
    assert_eq!(stalls.len(), 1);
    assert_eq!(stalls[0].operation, job.operation_id);
    assert!(stalls[0].aged);
    assert!(!stalls[0].release_available);
    assert_eq!(binding(&store, &job), prior);

    // With automatic detachment enabled, bounded release vacates the damaged slot.
    let enabled = ReserveRecoveryPolicy {
        timeout: 5,
        max_unresolved: 1,
    };
    store.release_stalled_reserves("pool", &job.pool_id, 105, enabled)?;
    assert_eq!(binding(&store, &job), (None, prior.1 + 1));
    assert_eq!(store.status()?.reserve_releases.len(), 1);
    assert_eq!(store.status()?.reserve_releases[0].kind, "automatic");
    assert_eq!(
        store.status()?.reserve_releases[0].operation_id,
        job.operation_id
    );
    Ok(())
}

#[test]
fn corrupt_allocated_funding_row_uses_bounded_stall_release_and_persists_age_across_restart()
-> Result<()> {
    let (dir, mut store, job) = fixture();
    let owner = store.id().to_owned();
    store.db.execute(
        "UPDATE funding_progress SET quote=x'00' WHERE job_id=?1",
        [&job.id],
    )?;
    store.db.execute(
        "INSERT INTO funding_health(job_id,started_at) VALUES (?1,'bad')",
        [&job.id],
    )?;
    let prior = binding(&store, &job);
    let policy = ReserveRecoveryPolicy {
        timeout: 10,
        max_unresolved: 1,
    };
    assert_eq!(
        store.release_stalled_reserves("pool", &job.pool_id, 100, policy)?,
        Some(110)
    );
    assert_eq!(binding(&store, &job), prior);

    // Reopen Store: stall age persisted in funding_health.started_at survives restart.
    drop(store);
    let mut store = Store::open(&dir.path().join("state"), &dir.path().join("key"), &owner)?;
    assert_eq!(
        store.release_stalled_reserves("pool", &job.pool_id, 105, policy)?,
        Some(110)
    );
    assert_eq!(binding(&store, &job), prior);
    store.release_stalled_reserves("pool", &job.pool_id, 110, policy)?;
    assert_eq!(binding(&store, &job), (None, prior.1 + 1));
    assert_eq!(store.status()?.reserve_releases.len(), 1);
    assert_eq!(store.status()?.reserve_releases[0].kind, "automatic");
    assert_eq!(
        store.status()?.reserve_releases[0].operation_id,
        job.operation_id
    );
    assert!(!store.reserve_release_available(&job.pool_id, 1)?);
    Ok(())
}

#[test]
fn broadcast_repairs_a_malformed_start_once() -> Result<()> {
    let (_dir, mut store, job) = fixture();
    let tx = store.db.transaction()?;
    tx.execute(
        "INSERT INTO funding_health(job_id,started_at) VALUES (?1,'bad')",
        [&job.id],
    )?;
    for at in [123, 456] {
        assert!(health::broadcast_started(&tx, &job.operation_id, at)?);
        let start: i64 = tx.query_row(
            "SELECT started_at FROM funding_health WHERE job_id=?1",
            [&job.id],
            |r| r.get(0),
        )?;
        assert_eq!(start, 123);
    }
    Ok(())
}
