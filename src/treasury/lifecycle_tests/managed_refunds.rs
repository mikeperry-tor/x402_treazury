//! Actual SDK receiver evidence drives managed refund recovery, including reopen.
use super::*;

struct NoReplay;
impl TransactionSubmission for NoReplay {
    async fn preflight(&mut self, _: &PreparedTransaction, rebroadcast: bool) -> Result<()> {
        assert!(!rebroadcast, "unexpected rebroadcast preflight");
        Ok(())
    }
    async fn submit(&mut self, _: BroadcastTransaction) -> Result<SubmissionOutcome> {
        panic!("refund recovery must never replay the original deposit");
    }
    async fn lookup(&mut self, _: &PreparedTransaction) -> Result<TransactionPresence> {
        panic!("confirmed refund recovery needs no additional inclusion lookup");
    }
}

async fn save_refund_quote(owner: &mut Treasury, job: &FundingJob, deadline: u64) -> String {
    let refund = owner.refund_address(job.id.clone()).await.unwrap();
    let bound = refund.clone();
    let job = job.clone();
    owner
        .store
        .call(move |s| {
            let quote = Quote {
                sizing_preview: None,
                request: serde_json::json!({
                    "amount": job.target,
                    "recipient": job.recipient,
                    "refundTo": bound,
                }),
                response: serde_json::json!({}),
                input: 50_000,
                deadline,
                deposit: Some(DEPOSIT.into()),
            };
            s.save_fixture_quote(&job, &serde_json::to_vec(&quote)?)
        })
        .await
        .unwrap();
    refund
}

#[tokio::test]
async fn transparent_refund_in_saved_quote_blocks_rebroadcast_but_preserves_confirmation()
-> Result<()> {
    let (_dir, net, mut owner, endpoint) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    crate::rotation::test_capacity::treasury_pair(&owner, "refund", "5", None, 0).await?;
    let job = owner
        .store
        .call(|s| Ok(s.funding_jobs()?.remove(0)))
        .await?;
    let deadline = now()? + 7200;
    let refund = save_refund_quote(&mut owner, &job, deadline).await;
    let prepared = owner.prepare(request(&job, deadline)).await?;
    let mut sender = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint,
        TreasuryNetwork::Synthetic,
    )?;
    let id = job.operation_id.clone();
    assert_eq!(
        owner
            .submit_prepared(id.clone(), &mut sender, false, &stop)
            .await?,
        SubmissionOutcome::Accepted
    );
    let reserved = owner
        .store
        .call(move |s| {
            let notes = s.input_exclusions()?.notes;
            assert!(!notes.is_empty());
            PreparedTransaction::load(s, &job.operation_id)?.network_identity()?;
            crate::rotation::store::test_support::replace_quote_refund_receiver(s, &job, DEPOSIT)?;
            assert_eq!(s.refund_address(&job.id)?, Some(refund));
            assert!(
                PreparedTransaction::load(s, &job.operation_id)?
                    .network_identity()
                    .is_err()
            );
            Ok(notes)
        })
        .await?;
    assert!(
        owner
            .submit_prepared(id.clone(), &mut NoReplay, true, &stop)
            .await
            .is_err()
    );
    let operation = id.clone();
    owner
        .store
        .call(move |s| {
            assert_eq!(s.operation(&operation)?.attempts, 1);
            assert_eq!(
                PreparedTransaction::load(s, &operation)?.bytes(),
                prepared.bytes()
            );
            assert_eq!(s.input_exclusions()?.notes, reserved);
            Ok(())
        })
        .await?;
    {
        let mut chain = net.chain.write().await;
        assert_eq!(chain.mempool_len(), 1);
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
    }
    owner
        .reconcile_prepared(id.clone(), &mut NoReplay, &stop)
        .await?;
    owner
        .store
        .call(move |s| {
            let operation = s.operation(&id)?;
            assert_eq!(operation.submission, "CONFIRMED");
            assert_eq!(operation.attempts, 1);
            assert!(s.input_exclusions()?.notes.is_empty());
            Ok(())
        })
        .await?;
    assert!(net.chain.read().await.taddr_request_log().is_empty());
    owner.close().await
}

#[tokio::test]
async fn busy_passive_refund_observation_retries_locally_when_treasury_is_idle() {
    use crate::rotation::store::inventory::Read;

    let (_dir, net, mut owner, _) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    let store = owner.store_handle();
    let pool = owner
        .ensure_capacity_group(
            "passive".into(),
            crate::rotation::test_capacity::small_reserve("5"),
            None,
            0,
        )
        .await
        .unwrap();
    owner
        .allocate_capacity_kind(pool, AllocationKind::Small, true)
        .await
        .unwrap();
    let job = store
        .call(|s| Ok(s.funding_jobs()?.remove(0)))
        .await
        .unwrap();
    let deadline = now().unwrap() + 7200;
    let refund = save_refund_quote(&mut owner, &job, deadline).await;
    let prepared = owner.prepare(request(&job, deadline)).await.unwrap();
    let expiry = prepared.facts().unwrap().expiry_height;
    {
        let mut chain = net.chain.write().await;
        let blocks = expiry + 2 - chain.tip();
        chain.mine_empty_blocks(blocks);
    }
    owner
        .recover_expired(job.operation_id.clone(), &stop)
        .await
        .unwrap();
    let saved = job.clone();
    store
        .call(move |s| {
            s.record_provider_outcome(
                &saved.id,
                &saved.operation_id,
                &crate::rotation::near::SwapStatus::Refunded,
                now()?,
            )?;
            s.reauthorize_closed_funding_for_operation(&saved.id, &saved.operation_id)?;
            Ok(())
        })
        .await
        .unwrap();
    let receipt = net.funding_transaction(vec![(&refund, 20_000, None)]).await;
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![receipt]);
        chain.mine_empty_blocks(1);
    }
    store
        .call(|s| {
            s.fail_next_inventory_read(Read::FundingRefundPage, rusqlite::ffi::SQLITE_BUSY);
            Ok(())
        })
        .await
        .unwrap();
    owner.sync_once(&stop).await.unwrap();
    assert!(owner.post_scan_maintenance_due.is_some());
    owner.derive_address().await.unwrap();
    let revision = owner.revision;
    let operation = job.operation_id.clone();
    store
        .call(move |s| {
            assert!(!s.funding_refund_observed(&operation)?);
            assert!(!s.treasury_observation_needed(&[])?);
            Ok(())
        })
        .await
        .unwrap();

    owner.startup_discovery = false;
    let (handle, commands) = actor::channel();
    tokio::time::pause();
    let actor = tokio::spawn(owner.run_commands(commands, NoReplay, stop.clone()));
    tokio::time::advance(Duration::from_secs(publication::MAINTENANCE_SECONDS)).await;
    handle.preview_address().await.unwrap();
    store
        .call(move |s| {
            assert_eq!(s.snapshot()?.0, revision);
            assert!(s.funding_refund_observed(&job.operation_id)?);
            assert!(!s.treasury_observation_needed(&[])?);
            Ok(())
        })
        .await
        .unwrap();
    stop.cancel();
    drop(store);
    actor.await.unwrap().unwrap();
}

#[tokio::test]
async fn managed_refund_receipt_rebuilds_after_restart_and_replaces_without_replay() {
    let (dir, net, mut owner, endpoint) = funded_fixture(3).await;
    let pool = owner
        .ensure_capacity_group(
            "refund".into(),
            crate::rotation::test_capacity::small_reserve("5"),
            None,
            0,
        )
        .await
        .unwrap();
    owner
        .allocate_capacity_kind(pool, AllocationKind::Small, true)
        .await
        .unwrap();
    let job = owner
        .store
        .call(|s| Ok(s.funding_jobs()?.remove(0)))
        .await
        .unwrap();
    let deadline = now().unwrap() + 7200;
    let refund = save_refund_quote(&mut owner, &job, deadline).await;
    let prepared = owner.prepare(request(&job, deadline)).await.unwrap();
    let original_bytes = prepared.bytes().to_vec();
    let mut sender = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint.clone(),
        TreasuryNetwork::Synthetic,
    )
    .unwrap();
    let stop = CancellationToken::new();
    owner
        .submit_prepared(job.operation_id.clone(), &mut sender, false, &stop)
        .await
        .unwrap();
    {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.mine_empty_blocks(2);
    }
    owner.sync_once(&stop).await.unwrap();
    owner
        .reconcile_prepared(job.operation_id.clone(), &mut sender, &stop)
        .await
        .unwrap();
    let saved = job.clone();
    owner
        .store
        .call(move |s| {
            s.record_provider_outcome(
                &saved.id,
                &saved.operation_id,
                &crate::rotation::near::SwapStatus::Refunded,
                now()?,
            )
        })
        .await
        .unwrap();
    owner
        .observe_funding_refunds(&CancellationToken::new(), true)
        .await
        .unwrap();
    let saved = job.clone();
    owner
        .store
        .call(move |s| {
            assert!(s.treasury_observation_needed(&[])?);
            assert!(
                s.funding_facts(&saved.id, &saved.operation_id)?
                    .status_needed()
            );
            Ok(())
        })
        .await
        .unwrap();
    // Unrelated incoming funds are not a refund-receiver observation.
    let unrelated = owner.preview_address().await.unwrap();
    let receipt = net
        .funding_transaction(vec![(&unrelated, 20_000, None)])
        .await;
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![receipt]);
        chain.mine_empty_blocks(2);
    }
    owner.sync_once(&stop).await.unwrap();
    owner
        .observe_funding_refunds(&CancellationToken::new(), true)
        .await
        .unwrap();
    let outcome = owner
        .recover_funding_job(job.id.clone(), true, &mut NoReplay, &stop)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        recovery::RecoveryOutcome::Waiting("waiting_for_confirmed_refund")
    );
    // A positive partial return suffices; no equality to the 50,000-zatoshi input.
    let receipt = net.funding_transaction(vec![(&refund, 20_000, None)]).await;
    net.chain.write().await.mine_block(vec![receipt]);
    owner.sync_once(&stop).await.unwrap();
    owner
        .observe_funding_refunds(&CancellationToken::new(), true)
        .await
        .unwrap();
    let saved = job.clone();
    owner
        .store
        .call(move |s| {
            assert!(
                !s.funding_facts(&saved.id, &saved.operation_id)?
                    .refund_observed
            );
            Ok(())
        })
        .await
        .unwrap();
    net.chain.write().await.mine_empty_blocks(2);
    owner.sync_once(&stop).await.unwrap();
    let identity = owner.status().await.unwrap().treasury_id;
    owner.close().await.unwrap();
    let mut owner = Treasury::open_with_network(
        dir.path().join("state"),
        dir.path().join("key"),
        identity,
        TreasuryNetwork::Synthetic,
    )
    .await
    .unwrap();
    owner.configure_sync(SyncSettings::new(endpoint, 3).unwrap());
    // Rebuild from saved notes without another scan or another balance increase.
    owner
        .observe_funding_refunds(&CancellationToken::new(), true)
        .await
        .unwrap();
    let saved = job.clone();
    owner
        .store
        .call(move |s| {
            let facts = s.funding_facts(&saved.id, &saved.operation_id)?;
            assert!(facts.refund_observed);
            assert!(!facts.status_needed());
            assert!(!s.treasury_observation_needed(&[])?);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        owner
            .recover_funding_job(job.id.clone(), false, &mut NoReplay, &stop)
            .await
            .unwrap(),
        recovery::RecoveryOutcome::Waiting("funding_disabled")
    );
    assert_eq!(
        owner
            .recover_funding_job(job.id.clone(), true, &mut NoReplay, &stop)
            .await
            .unwrap(),
        recovery::RecoveryOutcome::Recovered
    );
    let saved = job.clone();
    owner
        .store
        .call(move |s| {
            let current = s.funding_job(&saved.id)?.unwrap();
            assert_ne!(current.operation_id, saved.operation_id);
            assert!(!current.quoted && !current.complete);
            assert_eq!(
                s.prepared_bytes(&saved.operation_id)?.as_slice(),
                original_bytes.as_slice()
            );
            assert_eq!(s.operation(&saved.operation_id)?.attempts, 1);
            assert!(
                s.funding_status_quote(&saved.id, &saved.operation_id)
                    .is_ok()
            );
            Ok(())
        })
        .await
        .unwrap();
    let fresh = owner.refund_address(job.id).await.unwrap();
    assert_ne!(fresh, refund, "replacement derives a fresh receiver");
    assert!(net.chain.read().await.taddr_request_log().is_empty());
    owner.close().await.unwrap();
}

#[tokio::test]
async fn confirmed_source_refund_reorg_blocks_replacement_with_independent_capital() {
    check_confirmed_source_refund_reorg(true).await;
}

#[tokio::test]
async fn confirmed_source_refund_reorg_keeps_shortfall_observation_active() {
    check_confirmed_source_refund_reorg(false).await;
}

#[tokio::test]
async fn manual_refund_release_survives_reopen_and_late_refund() {
    check_manual_refund_release(false).await;
}

#[tokio::test]
async fn manual_refund_release_allows_refill_with_independent_ironwood() {
    check_manual_refund_release(true).await;
}

async fn check_manual_refund_release(independent_capital: bool) {
    let amount = if independent_capital {
        1_000_000
    } else {
        90_000
    };
    let (dir, net, mut owner, endpoint) = funded_fixture_amount(2, amount).await;
    let stop = CancellationToken::new();
    let group = "manual_refund".to_owned();
    owner.configure_funding_discovery(vec![group.clone()]);
    let pool = owner
        .ensure_capacity_group(
            group.clone(),
            crate::rotation::test_capacity::small_reserve("5"),
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .await
        .unwrap();
    owner
        .allocate_capacity_kind(pool.clone(), AllocationKind::Small, true)
        .await
        .unwrap();
    let active = owner
        .store
        .call(|s| {
            let job = s.funding_jobs()?.remove(0);
            s.record_funding_balance(
                &job.id,
                &job.operation_id,
                &job.wallet_id,
                &job.recipient,
                alloy_primitives::U256::from(5_000_000),
            )?;
            Ok(job.wallet_id)
        })
        .await
        .unwrap();
    {
        let mut db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute(
            "UPDATE wallets SET role='ACTIVE',balance='0' WHERE id=?1",
            [&active],
        )
        .unwrap();
        tx.execute(
            "UPDATE reserve_claims SET wallet_id=NULL,generation=generation+1 WHERE wallet_id=?1",
            [&active],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    owner
        .allocate_capacity_kind(pool.clone(), AllocationKind::Small, true)
        .await
        .unwrap();
    let old = owner
        .store
        .call(move |s| {
            s.funding_jobs()?
                .into_iter()
                .find(|job| job.wallet_id != active)
                .context("replacement fixture missing")
        })
        .await
        .unwrap();
    let deadline = now().unwrap() + 7200;
    let refund = save_refund_quote(&mut owner, &old, deadline).await;
    let prepared = owner.prepare(request(&old, deadline)).await.unwrap();
    let signed = prepared.bytes().to_vec();
    let mut sender = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint.clone(),
        TreasuryNetwork::Synthetic,
    )
    .unwrap();
    owner
        .submit_prepared(old.operation_id.clone(), &mut sender, false, &stop)
        .await
        .unwrap();
    {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
    }
    owner
        .reconcile_prepared(old.operation_id.clone(), &mut sender, &stop)
        .await
        .unwrap();
    let original = old.clone();
    owner
        .store
        .call(move |s| {
            s.record_provider_outcome(
                &original.id,
                &original.operation_id,
                &crate::rotation::near::SwapStatus::Refunded,
                now()?,
            )?;
            assert!(
                s.funding_refund_scan_pools(std::slice::from_ref(&original.pool_name), None)?
                    .contains(&original.pool_name)
            );
            Ok(())
        })
        .await
        .unwrap();
    owner.sync_once(&stop).await.unwrap();
    let operation = old.operation_id.clone();
    assert_eq!(
        owner
            .store
            .call(move |s| s.release_reserve(&operation))
            .await
            .unwrap()
            .1,
        group
    );
    let original = old.clone();
    let original_bytes = signed.clone();
    owner
        .store
        .call(move |s| {
            assert!(
                s.funding_refund_scan_pools(std::slice::from_ref(&original.pool_name), None)?
                    .is_empty()
            );
            assert_eq!(
                s.prepared_bytes(&original.operation_id)?.as_slice(),
                original_bytes
            );
            assert_eq!(s.operation(&original.operation_id)?.attempts, 1);
            assert_eq!(s.funding_jobs()?.len(), 2);
            assert!(
                !s.status()?
                    .pools
                    .into_iter()
                    .find(|p| p.name == original.pool_name)
                    .unwrap()
                    .funding_degraded
            );
            Ok(())
        })
        .await
        .unwrap();
    let identity = owner.status().await.unwrap().treasury_id;
    owner.close().await.unwrap();
    let mut owner = Treasury::open_with_network(
        dir.path().join("state"),
        dir.path().join("key"),
        identity,
        TreasuryNetwork::Synthetic,
    )
    .await
    .unwrap();
    owner
        .allocate_capacity_kind(pool, AllocationKind::Small, true)
        .await
        .unwrap();
    let operation = old.operation_id.clone();
    assert_eq!(
        owner
            .store
            .call(move |s| s.release_reserve(&operation))
            .await
            .unwrap()
            .2,
        "already_released"
    );
    let original = old.clone();
    let replacement = owner
        .store
        .call(move |s| {
            assert_eq!(s.funding_jobs()?.len(), 3);
            let group = s
                .startup_groups(std::slice::from_ref(&original.pool_name))?
                .remove(0);
            let mut paths = s.startup_claim_paths(&group.pool, &group.claims)?;
            assert_eq!(paths.len(), 1);
            let replacement = paths.remove(0).job;
            assert_ne!(replacement.operation_id, original.operation_id);
            Ok(replacement)
        })
        .await
        .unwrap();
    owner.configure_sync(SyncSettings::new(endpoint, 2).unwrap());
    save_refund_quote(&mut owner, &replacement, deadline).await;
    let prepared = owner.prepare(request(&replacement, deadline)).await;
    if independent_capital {
        prepared.unwrap();
        owner
            .submit_prepared(replacement.operation_id.clone(), &mut sender, false, &stop)
            .await
            .unwrap();
    } else {
        let error = prepared.err().unwrap();
        assert_eq!(
            error.downcast_ref::<crate::rotation::error::FundingCondition>(),
            Some(&crate::rotation::error::FundingCondition::InsufficientFunds)
        );
    }
    let receipt = net.funding_transaction(vec![(&refund, 60_000, None)]).await;
    mine_confirmed_refund(&net, receipt).await;
    owner.sync_once(&stop).await.unwrap();
    let original = old.clone();
    owner
        .store
        .call(move |s| {
            assert!(s.funding_refund_observed(&original.operation_id)?);
            assert!(
                s.funding_refund_scan_pools(std::slice::from_ref(&original.pool_name), None)?
                    .is_empty()
            );
            assert_eq!(s.prepared_bytes(&original.operation_id)?.as_slice(), signed);
            assert_eq!(s.operation(&original.operation_id)?.attempts, 1);
            Ok(())
        })
        .await
        .unwrap();
    if !independent_capital {
        owner
            .prepare(request(&replacement, deadline))
            .await
            .unwrap();
    }
    owner.close().await.unwrap();
}

#[tokio::test]
async fn pending_provider_does_not_hide_an_orphaned_confirmed_source() {
    let (_dir, net, mut owner, endpoint) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    let pool = owner
        .ensure_capacity_group(
            "pending_provider".into(),
            crate::rotation::test_capacity::small_reserve("5"),
            None,
            0,
        )
        .await
        .unwrap();
    owner
        .allocate_capacity_kind(pool, AllocationKind::Small, true)
        .await
        .unwrap();
    let job = owner
        .store
        .call(|s| Ok(s.funding_jobs()?.remove(0)))
        .await
        .unwrap();
    let deadline = now().unwrap() + 7200;
    save_refund_quote(&mut owner, &job, deadline).await;
    let prepared = owner.prepare(request(&job, deadline)).await.unwrap();
    let mut sender = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint,
        TreasuryNetwork::Synthetic,
    )
    .unwrap();
    owner
        .submit_prepared(job.operation_id.clone(), &mut sender, false, &stop)
        .await
        .unwrap();
    let before_source = net.chain.read().await.tip();
    {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
    }
    owner
        .reconcile_prepared(job.operation_id.clone(), &mut sender, &stop)
        .await
        .unwrap();
    let id = job.operation_id.clone();
    owner
        .store
        .call(move |s| {
            assert_eq!(s.operation(&id)?.submission, "CONFIRMED");
            Ok(())
        })
        .await
        .unwrap();
    {
        let mut chain = net.chain.write().await;
        assert_eq!(chain.reorg_to(before_source).len(), 1);
        chain.mine_empty_blocks(3);
    }
    owner.configure_confirmed_source_recheck(Some(0));
    owner.startup_discovery = false;
    let store = owner.store_handle();
    let (handle, commands) = actor::channel();
    let funding_stopped = CancellationToken::new();
    funding_stopped.cancel();
    tokio::time::pause();
    let actor = tokio::spawn(owner.run_commands_with_funding_stop(
        commands,
        NoReplay,
        stop.clone(),
        Some(funding_stopped),
    ));
    tokio::time::advance(Duration::from_secs(60)).await;
    // An address preview has no scan authority. The due scan must precede it.
    handle.preview_address().await.unwrap();
    let id = job.operation_id.clone();
    let expected = prepared.facts().unwrap().expiry_height;
    store
        .call(move |s| {
            assert!(s.operation_pending(&id)?);
            let operation = s.operation(&id)?;
            assert_eq!(operation.submission, "UNKNOWN");
            assert_eq!(operation.attempts, 1);
            assert_eq!(operation.facts.expiry_height, expected);
            assert!(s.request_broadcast_checked(&id, 1, 1, false).is_err());
            Ok(())
        })
        .await
        .unwrap();
    {
        let mut chain = net.chain.write().await;
        let blocks = expected + 2 - chain.tip();
        chain.mine_empty_blocks(blocks);
    }
    handle.sync().await.unwrap();
    handle.preview_address().await.unwrap();
    store
        .call(move |s| {
            assert_eq!(s.operation(&job.operation_id)?.submission, "EXPIRED");
            assert!(s.funding_retry_allowed(&job.id, &job.operation_id)?);
            Ok(())
        })
        .await
        .unwrap();
    stop.cancel();
    drop(store);
    actor.await.unwrap().unwrap();
}

#[tokio::test]
async fn orphaned_confirmed_source_stops_waiting_for_refund_at_signed_expiry() {
    let (_dir, net, mut owner, endpoint) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    let pool = owner
        .ensure_capacity_group(
            "orphaned_source".into(),
            crate::rotation::test_capacity::small_reserve("5"),
            None,
            0,
        )
        .await
        .unwrap();
    owner
        .allocate_capacity_kind(pool, AllocationKind::Small, true)
        .await
        .unwrap();
    let job = owner
        .store
        .call(|s| Ok(s.funding_jobs()?.remove(0)))
        .await
        .unwrap();
    let deadline = now().unwrap() + 7200;
    save_refund_quote(&mut owner, &job, deadline).await;
    let prepared = owner.prepare(request(&job, deadline)).await.unwrap();
    let mut sender = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint,
        TreasuryNetwork::Synthetic,
    )
    .unwrap();
    owner
        .submit_prepared(job.operation_id.clone(), &mut sender, false, &stop)
        .await
        .unwrap();
    let before_source = net.chain.read().await.tip();
    {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
    }
    owner
        .reconcile_prepared(job.operation_id.clone(), &mut sender, &stop)
        .await
        .unwrap();
    let original = job.clone();
    owner
        .store
        .call(move |s| {
            assert_eq!(s.operation(&original.operation_id)?.submission, "CONFIRMED");
            s.record_provider_outcome(
                &original.id,
                &original.operation_id,
                &crate::rotation::near::SwapStatus::Refunded,
                now()?,
            )?;
            assert!(
                s.funding_refund_scan_pools(&[], None)?
                    .contains(&original.pool_name)
            );
            Ok(())
        })
        .await
        .unwrap();
    {
        let mut chain = net.chain.write().await;
        assert_eq!(chain.reorg_to(before_source).len(), 1);
        let blocks = prepared.facts().unwrap().expiry_height + 2 - chain.tip();
        chain.mine_empty_blocks(blocks);
    }
    owner.sync_once(&stop).await.unwrap();
    let original = job.clone();
    owner
        .store
        .call(move |s| {
            assert_eq!(s.operation(&original.operation_id)?.submission, "EXPIRED");
            assert!(s.funding_refund_scan_pools(&[], None)?.is_empty());
            assert!(s.funding_retry_allowed(&original.id, &original.operation_id)?);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        owner
            .recover_funding_job(job.id, true, &mut NoReplay, &stop)
            .await
            .unwrap(),
        recovery::RecoveryOutcome::Recovered
    );
    owner.close().await.unwrap();
}

async fn check_confirmed_source_refund_reorg(independent_capital: bool) {
    use crate::rotation::{error::FundingCondition, transaction::PreparationDeferred};

    let initial_zatoshis = if independent_capital {
        1_000_000
    } else {
        100_000
    };
    let (_dir, net, mut owner, endpoint) = funded_fixture_amount(2, initial_zatoshis).await;
    owner.funding_groups = vec!["refund_reorg".into()];
    let stop = CancellationToken::new();
    let store = owner.store_handle();
    let pool = owner
        .ensure_capacity_group(
            "refund_reorg".into(),
            crate::rotation::test_capacity::small_reserve("5"),
            None,
            0,
        )
        .await
        .unwrap();
    owner
        .allocate_capacity_kind(pool, AllocationKind::Small, true)
        .await
        .unwrap();
    let original = store
        .call(|s| Ok(s.funding_jobs()?.remove(0)))
        .await
        .unwrap();
    let deadline = now().unwrap() + 7200;
    let refund = save_refund_quote(&mut owner, &original, deadline).await;
    let deposit = owner.prepare(request(&original, deadline)).await.unwrap();
    let mut sender = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint,
        TreasuryNetwork::Synthetic,
    )
    .unwrap();
    assert_eq!(
        owner
            .submit_prepared(original.operation_id.clone(), &mut sender, false, &stop)
            .await
            .unwrap(),
        SubmissionOutcome::Accepted
    );
    {
        let mut chain = net.chain.write().await;
        chain.mine_mempool();
        chain.mine_empty_blocks(1);
    }
    owner.sync_once(&stop).await.unwrap();
    owner
        .reconcile_prepared(original.operation_id.clone(), &mut sender, &stop)
        .await
        .unwrap();
    let saved = original.clone();
    store
        .call(move |s| {
            assert_eq!(s.operation(&saved.operation_id)?.submission, "CONFIRMED");
            s.record_provider_outcome(
                &saved.id,
                &saved.operation_id,
                &crate::rotation::near::SwapStatus::Refunded,
                now()?,
            )
        })
        .await
        .unwrap();
    let receipt = net.funding_transaction(vec![(&refund, 49_000, None)]).await;
    let original_tip = mine_confirmed_refund(&net, receipt.clone()).await;
    owner.sync_once(&stop).await.unwrap();
    assert_eq!(
        owner
            .recover_funding_job(original.id.clone(), true, &mut NoReplay, &stop)
            .await
            .unwrap(),
        recovery::RecoveryOutcome::Recovered
    );
    let job = original.id.clone();
    let replacement = store
        .call(move |s| Ok(s.funding_job(&job)?.unwrap()))
        .await
        .unwrap();
    assert_ne!(replacement.operation_id, original.operation_id);
    assert_ne!(
        save_refund_quote(&mut owner, &replacement, deadline).await,
        refund
    );

    reorg_confirmed_refund(&net, original_tip, &receipt).await;
    if !independent_capital {
        // The treasury scan can discover missing refund funds even when the
        // caller has no SDK proposal with which to request canonical checks.
        owner.sync_once(&stop).await.unwrap();
    }
    let error = owner
        .prepare(request(&replacement, deadline))
        .await
        .err()
        .unwrap();
    assert!(error.is::<PreparationDeferred>(), "{error:#}");
    assert_eq!(
        error.downcast_ref::<FundingCondition>(),
        (!independent_capital).then_some(&FundingCondition::InsufficientFunds)
    );
    let (saved, current) = (original.clone(), replacement.clone());
    store
        .call(move |s| {
            assert_eq!(s.operation(&saved.operation_id)?.submission, "CONFIRMED");
            assert_eq!(s.operation(&saved.operation_id)?.attempts, 1);
            assert!(!s.funding_refund_observed(&saved.operation_id)?);
            assert!(s.funding_refund_scan_pools(&[], None)?.is_empty());
            assert!(
                s.funding_refund_scan_pools(std::slice::from_ref(&saved.pool_name), None)?
                    .contains(&saved.pool_name)
            );
            s.require_unstarted_preparation(&current.operation_id)?;
            assert!(!s.status()?.outgoing_pending);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(net.chain.read().await.mempool_len(), 0);

    let fork_tip = mine_confirmed_refund(&net, receipt.clone()).await;
    owner.sync_once(&stop).await.unwrap();
    let prepared = owner
        .prepare(request(&replacement, deadline))
        .await
        .unwrap();
    let restored_tip = if independent_capital {
        reorg_confirmed_refund(&net, fork_tip, &receipt).await;
        assert!(
            owner
                .submit_prepared(
                    replacement.operation_id.clone(),
                    &mut NoReplay,
                    false,
                    &stop
                )
                .await
                .is_err()
        );
        assert_eq!(net.chain.read().await.mempool_len(), 0);
        let current = replacement.operation_id.clone();
        let bytes = prepared.bytes().to_vec();
        store
            .call(move |s| {
                assert_eq!(s.operation(&current)?.attempts, 0);
                assert_eq!(s.prepared_bytes(&current)?.as_slice(), bytes);
                Ok(())
            })
            .await
            .unwrap();
        mine_confirmed_refund(&net, receipt.clone()).await
    } else {
        fork_tip
    };
    assert_eq!(
        owner
            .submit_prepared(replacement.operation_id.clone(), &mut sender, false, &stop)
            .await
            .unwrap(),
        SubmissionOutcome::Accepted
    );
    assert_eq!(net.chain.read().await.mempool_len(), 1);
    reorg_confirmed_refund(&net, restored_tip, &receipt).await;
    owner.sync_once(&stop).await.unwrap();
    let original_bytes = deposit.bytes().to_vec();
    store
        .call(move |s| {
            assert_eq!(s.operation(&original.operation_id)?.attempts, 1);
            assert_eq!(s.operation(&replacement.operation_id)?.attempts, 1);
            assert_eq!(
                s.prepared_bytes(&original.operation_id)?.as_slice(),
                original_bytes
            );
            assert!(!s.funding_refund_observed(&original.operation_id)?);
            assert!(
                s.funding_refund_scan_pools(std::slice::from_ref(&original.pool_name), None)?
                    .is_empty()
            );
            Ok(())
        })
        .await
        .unwrap();
    assert!(net.chain.read().await.taddr_request_log().is_empty());
    drop(store);
    owner.close().await.unwrap();
}

async fn mine_confirmed_refund(net: &MockNet, receipt: Vec<u8>) -> u32 {
    let mut chain = net.chain.write().await;
    let tip = chain.tip();
    chain.mine_block(vec![receipt]);
    chain.mine_empty_blocks(1);
    tip
}

async fn reorg_confirmed_refund(net: &MockNet, height: u32, receipt: &[u8]) {
    let mut chain = net.chain.write().await;
    let tip = chain.tip();
    let evicted = chain.reorg_to(height);
    assert_eq!(evicted.len(), 1);
    assert_eq!(evicted[0].as_slice(), receipt);
    chain.mine_empty_blocks(tip - height);
}
