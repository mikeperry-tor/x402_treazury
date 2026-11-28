//! SDK chain reconstruction does not resurrect completed cross-chain work.
use super::*;

struct NoDisclosure;
impl TransactionSubmission for NoDisclosure {
    async fn submit(&mut self, _: BroadcastTransaction) -> Result<SubmissionOutcome> {
        panic!("terminal source repair cannot submit");
    }
    async fn lookup(&mut self, _: &PreparedTransaction) -> Result<TransactionPresence> {
        panic!("canonical terminal repair cannot consult optional inclusion hints");
    }
}
struct ReorgBeforeDisclosure<'a> {
    net: &'a MockNet,
    original: &'a PreparedTransaction,
}
impl TransactionSubmission for ReorgBeforeDisclosure<'_> {
    async fn preflight(&mut self, _: &PreparedTransaction, _: bool) -> Result<()> {
        let expiry = self.original.facts().unwrap().expiry_height;
        let mut chain = self.net.chain.write().await;
        chain.reorg_to(23);
        chain.mine_block(vec![self.original.bytes().to_vec()]);
        chain.mine_empty_blocks(expiry + 2 - 24);
        Ok(())
    }

    async fn submit(&mut self, _: BroadcastTransaction) -> Result<SubmissionOutcome> {
        panic!("preflight reorg must block replacement disclosure");
    }

    async fn lookup(&mut self, _: &PreparedTransaction) -> Result<TransactionPresence> {
        panic!("replacement fence reads exact SDK evidence");
    }
}

async fn prepare(owner: &mut Treasury) -> (FundingJob, PreparedTransaction) {
    let pool = owner
        .ensure_capacity_group(
            "terminal".into(),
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
    save_quotes(&owner.store, vec![job.clone()], deadline).await;
    let prepared = owner.prepare(request(&job, deadline)).await.unwrap();
    (job, prepared)
}

#[tokio::test]
async fn replacement_preparation_refreshes_after_a_tip_advance_before_source_handoff() {
    use axum::{Json, Router, routing::post};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let (_dir, net, mut owner, _) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    let (job, original) = prepare(&mut owner).await;
    let expiry = original.facts().unwrap().expiry_height;
    let previous_tip = expiry + 2;
    {
        let mut chain = net.chain.write().await;
        let blocks = previous_tip - chain.tip();
        chain.mine_empty_blocks(blocks);
    }
    owner
        .recover_expired(job.operation_id.clone(), &stop)
        .await
        .unwrap();
    let replacement = owner
        .store
        .call(move |s| {
            s.reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)?;
            s.funding_job(&job.id)?.context("replacement is missing")
        })
        .await
        .unwrap();
    let deadline = now().unwrap() + 7200;
    save_quotes(&owner.store, vec![replacement.clone()], deadline).await;

    let base_calls = Arc::new(AtomicUsize::new(0));
    let chain = net.chain.clone();
    let requests = base_calls.clone();
    let base_route = Router::new().route("/", post(move |Json(request): Json<serde_json::Value>| {
        let chain = chain.clone();
        let requests = requests.clone();
        async move {
            assert_eq!(request["method"], "eth_call");
            requests.fetch_add(1, Ordering::SeqCst);
            chain.write().await.mine_empty_blocks(1);
            Json(serde_json::json!({"jsonrpc":"2.0", "id":request["id"], "result":format!("0x{:064x}", 0)}))
        }
    }));
    let listener = crate::test_tls::listener().await;
    let base = crate::rotation::base::BaseRpc::new(&format!(
        "https://{}",
        axum::serve::Listener::local_addr(&listener).unwrap()
    ))
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, base_route).await.unwrap() });

    owner
        .store
        .observe_balance(
            replacement.pool_id.clone(),
            replacement.wallet_id.clone(),
            base,
        )
        .await
        .unwrap();
    let prepared = owner
        .prepare_with_observation(request(&replacement, deadline), Some(&stop))
        .await
        .unwrap();
    assert_eq!(prepared.operation_id(), replacement.operation_id);
    assert_eq!(base_calls.load(Ordering::SeqCst), 1);
    let original_id = original.operation_id().to_owned();
    owner
        .store
        .call(move |s| {
            assert_eq!(
                s.source_observation(&original_id)?.unwrap(),
                ("EXPIRED".to_owned(), 0)
            );
            assert_eq!(
                s.source_observation(&replacement.operation_id)?.unwrap().1,
                0
            );
            assert!(s.operation_pending(&replacement.operation_id)?);
            assert_eq!(
                s.treasury_sync_state()?.sync.unwrap().height,
                Some(u64::from(previous_tip + 1))
            );
            Ok(())
        })
        .await
        .unwrap();
    server.abort();
    owner.close().await.unwrap();
}

#[tokio::test]
async fn funding_exit_hands_off_signed_sources_without_disclosure_or_replacement() {
    let (_dir, net, mut owner, _) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    let (job, original) = prepare(&mut owner).await;
    let expiry = original.facts().unwrap().expiry_height;
    {
        let mut chain = net.chain.write().await;
        let blocks = expiry + 2 - chain.tip();
        chain.mine_empty_blocks(blocks);
    }
    owner.sync_once(&stop).await.unwrap();
    let store = owner.store_handle();
    let pool = job.pool_id.clone();
    let changed = store
        .call(move |s| Ok(s.capacity_changes(&pool)))
        .await
        .unwrap();
    let (handle, commands) = actor::channel();
    let funding_stop = stop.child_token();
    let task = tokio::spawn(owner.run_commands_with_funding_stop(
        commands,
        NoDisclosure,
        stop.clone(),
        Some(funding_stop.clone()),
    ));
    handle.preview_address().await.unwrap();
    let original_id = original.operation_id().to_owned();
    store
        .call(move |s| {
            assert!(s.operation_pending(&original_id)?);
            assert!(s.treasury_observation_needed(&[])?);
            Ok(())
        })
        .await
        .unwrap();
    let completed = changed.notified();
    tokio::pin!(completed);
    completed.as_mut().enable();
    drop(handle);
    funding_stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), completed)
        .await
        .unwrap();
    let raw = original.bytes().to_vec();
    store
        .call(move |s| {
            assert!(!s.operation_pending(&job.operation_id)?);
            assert_eq!(
                s.source_observation(&job.operation_id)?.unwrap(),
                ("EXPIRED".to_owned(), 0)
            );
            assert_eq!(
                s.prepared_bytes(&job.operation_id)?.as_slice(),
                raw.as_slice()
            );
            assert_eq!(
                s.funding_job(&job.id)?.unwrap().operation_id,
                job.operation_id
            );
            assert!(!s.treasury_observation_needed(&[])?);
            Ok(())
        })
        .await
        .unwrap();
    assert!(!stop.is_cancelled());
    assert!(!task.is_finished());
    drop(store);
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn reorg_confirmation_fences_replacement_preparation_and_first_disclosure() {
    for prepare_before_reorg in [false, true] {
        let (_dir, net, mut owner, _) = funded_fixture(2).await;
        let stop = CancellationToken::new();
        let (job, original) = prepare(&mut owner).await;
        let expiry = original.facts().unwrap().expiry_height;
        {
            let mut chain = net.chain.write().await;
            let blocks = expiry + 2 - chain.tip();
            chain.mine_empty_blocks(blocks);
        }
        owner
            .recover_expired(job.operation_id.clone(), &stop)
            .await
            .unwrap();
        let old = job.operation_id.clone();
        let replacement = owner
            .store
            .call(move |s| {
                s.record_provider_outcome(
                    &job.id,
                    &old,
                    &crate::rotation::near::SwapStatus::Refunded,
                    2,
                )?;
                s.reauthorize_closed_funding_for_operation(&job.id, &old)?;
                s.funding_job(&job.id)?.context("replacement is missing")
            })
            .await
            .unwrap();
        let deadline = now().unwrap() + 7200;
        save_quotes(&owner.store, vec![replacement.clone()], deadline).await;
        let before_reorg = if prepare_before_reorg {
            Some(
                owner
                    .prepare(request(&replacement, deadline))
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        if before_reorg.is_some() {
            let mut sender = ReorgBeforeDisclosure {
                net: &net,
                original: &original,
            };
            let _ = owner
                .submit_prepared(replacement.operation_id.clone(), &mut sender, false, &stop)
                .await
                .unwrap_err();
            // Some rebuild paths defer the first divergent scan. The next
            // attempt must still learn the canonical original before disclosure.
            let _ = owner
                .submit_prepared(
                    replacement.operation_id.clone(),
                    &mut NoDisclosure,
                    false,
                    &stop,
                )
                .await
                .unwrap_err();
        } else {
            {
                let mut chain = net.chain.write().await;
                chain.reorg_to(23);
                chain.mine_block(vec![original.bytes().to_vec()]);
                chain.mine_empty_blocks(expiry + 2 - 24);
            }
            // Direct library preparation must detect the changed chain
            // without a separate caller-triggered sync.
            assert!(
                owner
                    .prepare(request(&replacement, deadline))
                    .await
                    .is_err()
            );
            assert!(
                owner
                    .prepare(request(&replacement, deadline))
                    .await
                    .is_err()
            );
        }
        let original_id = original.operation_id().to_owned();
        let raw = original.bytes().to_vec();
        let replacement_id = replacement.operation_id.clone();
        let replacement_raw = before_reorg.map(|prepared| prepared.bytes().to_vec());
        owner
            .store
            .call(move |s| {
                assert_eq!(s.source_observation(&original_id)?.unwrap().0, "CONFIRMED");
                assert_eq!(s.prepared_bytes(&original_id)?.as_slice(), raw);
                if let Some(raw) = replacement_raw {
                    assert_eq!(s.source_observation(&replacement_id)?.unwrap().1, 0);
                    assert_eq!(s.prepared_bytes(&replacement_id)?.as_slice(), raw);
                } else {
                    s.require_unstarted_preparation(&replacement_id)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        {
            let mut chain = net.chain.write().await;
            chain.reorg_to(23);
            chain.mine_empty_blocks(expiry + 2 - 23);
        }
        owner
            .store
            .call(|s| {
                s.fail_next_inventory_read(
                    crate::rotation::store::inventory::Read::ExpirySources,
                    rusqlite::ffi::SQLITE_BUSY,
                );
                Ok(())
            })
            .await
            .unwrap();
        if owner.sync_once(&stop).await.is_err() {
            owner.sync_once(&stop).await.unwrap();
        }
        assert!(owner.post_scan_maintenance_due.is_some());
        assert!(
            owner
                .store
                .call(|s| Ok(s.input_exclusions()?.reconciliation_pending))
                .await
                .unwrap()
        );
        owner.derive_address().await.unwrap();
        let address_revision = owner.revision;
        owner.maintain_after_scan(&stop).await;
        assert_eq!(owner.revision, address_revision);
        assert!(owner.post_scan_maintenance_due.is_none());
        let original_id = original.operation_id().to_owned();
        owner
            .store
            .call(move |s| {
                assert_eq!(s.source_observation(&original_id)?.unwrap().0, "EXPIRED");
                assert!(s.source_previously_closed(&original_id)?);
                assert!(!s.input_exclusions()?.blocks_spendability());
                Ok(())
            })
            .await
            .unwrap();
        owner.close().await.unwrap();
    }
}

async fn assert_completed_expiry_evidence_stays_historical(
    terminal: crate::rotation::near::SwapStatus,
) {
    let (dir, net, mut owner, endpoint) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    let (job, prepared) = prepare(&mut owner).await;
    let expiry = prepared.facts().unwrap().expiry_height;
    {
        let mut chain = net.chain.write().await;
        let n = expiry + 2 - chain.tip();
        chain.mine_empty_blocks(n);
    }
    owner
        .recover_expired(job.operation_id.clone(), &stop)
        .await
        .unwrap();
    let operation = job.operation_id.clone();
    let inputs = owner
        .store
        .call(move |s| s.prepared_inputs(&operation))
        .await
        .unwrap();
    let identity = owner.status().await.unwrap().treasury_id;
    owner.close().await.unwrap();
    {
        let mut chain = net.chain.write().await;
        chain.reorg_to(23);
        chain.mine_block(vec![prepared.bytes().to_vec()]);
        chain.mine_empty_blocks(expiry + 2 - 24);
    }
    owner = Treasury::open_with_network(
        dir.path().join("state"),
        dir.path().join("key"),
        identity,
        TreasuryNetwork::Synthetic,
    )
    .await
    .unwrap();
    owner.configure_sync(SyncSettings::new(endpoint, 2).unwrap());
    if owner.sync_once(&stop).await.is_err() {
        owner.sync_once(&stop).await.unwrap();
    }
    {
        let wallet = owner.client.as_ref().unwrap().wallet().read().await;
        let txid = submission::decode(prepared.bytes()).unwrap().txid();
        assert!(
            wallet
                .wallet_transactions
                .get(&txid)
                .unwrap()
                .status()
                .is_confirmed(),
            "SDK independently owns current transaction observation"
        );
    }
    let operation = job.operation_id.clone();
    let raw = prepared.bytes().to_vec();
    let checked_job = job.id.clone();
    owner
        .store
        .call(move |s| {
            assert_eq!(
                s.operation(&operation)?.submission,
                "EXPIRED",
                "a completed source journal is historical evidence, not a live reorg projection"
            );
            assert!(!s.operation_pending(&operation)?);
            assert!(!s.source_previously_closed(&operation)?);
            assert_eq!(s.operation(&operation)?.attempts, 0);
            assert_eq!(s.prepared_bytes(&operation)?.as_slice(), raw);
            assert_eq!(s.prepared_inputs(&operation)?, inputs);
            assert!(s.funding_facts(&checked_job, &operation)?.archived);
            Ok(())
        })
        .await
        .unwrap();
    let error = owner
        .reconcile_prepared(job.operation_id.clone(), &mut NoDisclosure, &stop)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("transaction is not pending"));
    // Exercise the existing canonical-proof/Store boundary with the retained
    // authenticated original. Ordinary reconciliation remains pending-only;
    // scans must not reopen completed historical source journals.
    let original_operation = job.operation_id.clone();
    let (original_inputs, original_snapshot) = owner
        .store
        .call(move |s| {
            Ok((
                s.prepared_inputs(&original_operation)?,
                s.prepared_snapshot(&original_operation)?.to_vec(),
            ))
        })
        .await
        .unwrap();
    let (job_id, operation) = (job.id.clone(), job.operation_id.clone());
    owner
        .store
        .call(move |s| s.record_provider_outcome(&job_id, &operation, &terminal, now()?))
        .await
        .unwrap();
    let identity = owner.status().await.unwrap().treasury_id;
    use crate::treasury::recovery::RecoveryOutcome;
    // Recovery must notice SDK inclusion before using the active expiry proof.
    assert_eq!(
        owner
            .recover_funding_job(job.id.clone(), true, &mut NoDisclosure, &stop)
            .await
            .unwrap(),
        RecoveryOutcome::Waiting(if terminal == crate::rotation::near::SwapStatus::Refunded {
            "waiting_for_confirmed_refund"
        } else {
            "swap_outcome_pending"
        })
    );
    for restart in [false, true] {
        if restart {
            owner.close().await.unwrap();
            owner = Treasury::open_with_network(
                dir.path().join("state"),
                dir.path().join("key"),
                identity.clone(),
                TreasuryNetwork::Synthetic,
            )
            .await
            .unwrap();
        }
        // Canonical confirmation supersedes active expiry as replacement
        // authority. Its archived proof remains immutable history.
        for allowed in [false, true] {
            assert_eq!(
                owner
                    .recover_funding_job(job.id.clone(), allowed, &mut NoDisclosure, &stop)
                    .await
                    .unwrap(),
                RecoveryOutcome::Waiting(
                    if terminal == crate::rotation::near::SwapStatus::Refunded {
                        "waiting_for_confirmed_refund"
                    } else {
                        "swap_outcome_pending"
                    }
                )
            );
        }
        let original = job.clone();
        let raw = prepared.bytes().to_vec();
        let inputs = original_inputs.clone();
        let snapshot = original_snapshot.clone();
        owner
            .store
            .call(move |s| {
                assert_eq!(
                    s.funding_job(&original.id)?.unwrap().operation_id,
                    original.operation_id
                );
                assert!(
                    s.funding_facts(&original.id, &original.operation_id)?
                        .archived
                );
                assert!(s.source_previously_closed(&original.operation_id)?);
                assert_eq!(s.operation(&original.operation_id)?.submission, "CONFIRMED");
                assert_eq!(
                    s.operation(&original.operation_id)?.attempts,
                    0,
                    "recovery must not broadcast"
                );
                assert_eq!(s.prepared_bytes(&original.operation_id)?.as_slice(), raw);
                assert_eq!(s.prepared_inputs(&original.operation_id)?, inputs);
                assert_eq!(
                    s.prepared_snapshot(&original.operation_id)?.as_slice(),
                    snapshot
                );
                assert!(!s.operation_pending(&original.operation_id)?);
                Ok(())
            })
            .await
            .unwrap();
    }
    owner.close().await.unwrap();
}

#[tokio::test]
async fn completed_expiry_evidence_stays_historical_across_sdk_rebuild_and_restart_failed() {
    assert_completed_expiry_evidence_stays_historical(crate::rotation::near::SwapStatus::Failed)
        .await;
}

#[tokio::test]
async fn completed_expiry_evidence_stays_historical_across_sdk_rebuild_and_restart_refunded() {
    assert_completed_expiry_evidence_stays_historical(crate::rotation::near::SwapStatus::Refunded)
        .await;
}

#[tokio::test]
async fn fulfilled_source_work_survives_sdk_reorg_without_confirmation_or_credit_fabrication() {
    let (dir, net, mut owner, endpoint) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    let (job, prepared) = prepare(&mut owner).await;
    let operation = job.operation_id.clone();
    let job_id = job.id.clone();
    let (inputs, native_submission) = owner
        .store
        .call(move |s| {
            s.request_broadcast(&operation, now()?, 23, false)?;
            let native_submission = s.operation(&operation)?.submission;
            s.record_provider_outcome(
                &job_id,
                &operation,
                &crate::rotation::near::SwapStatus::Success,
                now()?,
            )?;
            Ok((s.prepared_inputs(&operation)?, native_submission))
        })
        .await
        .unwrap();
    let address = owner
        .client
        .as_ref()
        .unwrap()
        .unified_addresses_json()
        .await[0]["encoded_address"]
        .as_str()
        .unwrap()
        .to_owned();
    let replacement = canonical_funding_transaction(&net, &address, 2_000_000).await;
    {
        let mut chain = net.chain.write().await;
        chain.reorg_to(20);
        chain.mine_block(vec![replacement]);
        chain.mine_empty_blocks(2);
    }
    let identity = owner.status().await.unwrap().treasury_id;
    owner.close().await.unwrap();
    owner = Treasury::open_with_network(
        dir.path().join("state"),
        dir.path().join("key"),
        identity,
        TreasuryNetwork::Synthetic,
    )
    .await
    .unwrap();
    owner.configure_sync(SyncSettings::new(endpoint, 2).unwrap());
    if owner.sync_once(&stop).await.is_err() {
        owner.sync_once(&stop).await.unwrap();
    }
    assert_eq!(
        owner
            .recover_funding_job(job.id.clone(), true, &mut NoDisclosure, &stop)
            .await
            .unwrap(),
        recovery::RecoveryOutcome::Waiting("swap_fulfilled_waiting_for_credit")
    );
    assert_eq!(
        owner
            .reconcile_prepared(job.operation_id.clone(), &mut NoDisclosure, &stop)
            .await
            .unwrap(),
        TransactionPresence::Unknown
    );
    let operation = job.operation_id.clone();
    let job_id = job.id.clone();
    let raw = prepared.bytes().to_vec();
    owner
        .store
        .call(move |s| {
            assert!(!s.operation_pending(&operation)?);
            assert_eq!(
                s.operation(&operation)?.submission,
                native_submission,
                "NEAR fulfillment preserves the original native disclosure label"
            );
            assert_eq!(s.operation(&operation)?.attempts, 1);
            assert_eq!(s.prepared_bytes(&operation)?.as_slice(), raw);
            assert_eq!(s.prepared_inputs(&operation)?, inputs);
            assert!(!s.funding_facts(&job_id, &operation)?.archived);
            let facts = s.funding_facts(&job_id, &operation)?;
            assert!(!facts.initial_credit_recorded);
            assert!(
                facts.credit_needed(),
                "the existing destination credit lane remains required"
            );
            let current = s.funding_job(&job_id)?.unwrap();
            assert_eq!(current.provider_outcome.as_deref(), Some("SUCCESS"));
            assert!(!current.credit_recorded && !current.complete);
            s.require_preparation_available()?;
            Ok(())
        })
        .await
        .unwrap();
    owner.close().await.unwrap();
}

#[tokio::test]
async fn fulfilled_archived_request_does_not_starve_disclosed_replacement_after_credit() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct ObserveOnly {
        lookups: Arc<AtomicUsize>,
    }
    impl TransactionSubmission for ObserveOnly {
        async fn submit(&mut self, _: BroadcastTransaction) -> Result<SubmissionOutcome> {
            panic!("observation cannot replay an original");
        }
        async fn lookup(&mut self, _: &PreparedTransaction) -> Result<TransactionPresence> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            Ok(TransactionPresence::Unknown)
        }
    }
    let (_dir, net, mut owner, endpoint) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    let (old, old_raw) = prepare(&mut owner).await;
    let mut submitter = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint.clone(),
        TreasuryNetwork::Synthetic,
    )
    .unwrap();
    owner
        .submit_prepared(old.operation_id.clone(), &mut submitter, false, &stop)
        .await
        .unwrap();

    {
        let mut chain = net.chain.write().await;
        let remaining = old_raw.facts().unwrap().expiry_height + 2 - chain.tip();
        chain.mine_empty_blocks(remaining);
    }
    owner
        .recover_expired(old.operation_id.clone(), &stop)
        .await
        .unwrap();
    let previous = old.clone();
    let current = owner
        .store
        .call(move |s| {
            s.reauthorize_closed_funding_for_operation(&previous.id, &previous.operation_id)?;
            Ok(s.funding_job(&previous.id)?.unwrap())
        })
        .await
        .unwrap();
    let deadline = now().unwrap() + 7200;
    save_quotes(&owner.store, vec![current.clone()], deadline).await;
    let prepared = owner.prepare(request(&current, deadline)).await.unwrap();
    owner
        .submit_prepared(current.operation_id.clone(), &mut submitter, false, &stop)
        .await
        .unwrap();
    let (original, replacement) = (old.clone(), current.clone());
    owner
        .store
        .call(move |s| {
            s.record_provider_outcome(
                &original.id,
                &original.operation_id,
                &crate::rotation::near::SwapStatus::Success,
                1,
            )?;
            s.record_destination_readiness(&replacement.id, "1", "first positive credit", 1)?;
            assert!(s.finish_funding_if_proven(&replacement.id, &replacement.operation_id)?);
            assert!(s.operation_pending(&replacement.operation_id)?);
            assert!(s.pending_sources_for_maintenance(None, false)?.is_empty());
            let work = s.funding_work_page("", s.funding_work_boundary()?)?;
            assert_eq!(
                work.len(),
                1,
                "the funding scheduler retains source ownership"
            );
            assert_eq!(work[0].0, replacement.id);
            assert!(
                !s.funding_facts(&replacement.id, &replacement.operation_id)?
                    .provider_success
            );
            Ok(())
        })
        .await
        .unwrap();
    let lookups = Arc::new(AtomicUsize::new(0));
    let observer = ObserveOnly {
        lookups: lookups.clone(),
    };
    let store = owner.store_handle();
    // Start with a due source observation, independently of startup discovery.
    owner.startup_discovery = false;
    owner.observation = Default::default();
    let (handle, commands) = actor::channel();
    let task = tokio::spawn(owner.run_commands(commands, observer, stop.clone()));
    let observed = handle
        .recover_funding(current.id.clone(), false)
        .await
        .unwrap();
    assert!(
        observed.source_observed,
        "completed destination objective must not short-circuit native source observation"
    );
    let op = current.operation_id.clone();
    assert!(store.call(move |s| s.operation_pending(&op)).await.unwrap());
    // This independent command follows the actor's post-recovery maintenance.
    // It must complete without a second lookup of the still-pending source.
    handle.refund_address(current.id.clone()).await.unwrap();
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![prepared.bytes().to_vec()]);
        chain.mine_empty_blocks(1);
    }
    handle.sync().await.unwrap();
    let observed = handle
        .recover_funding(current.id.clone(), false)
        .await
        .unwrap();
    assert!(observed.source_observed);
    assert_eq!(observed.outcome, recovery::RecoveryOutcome::Recovered);
    let old_operation = old.operation_id.clone();
    let old_bytes = old_raw.bytes().to_vec();
    let original_bytes = prepared.bytes().to_vec();
    store
        .call(move |s| {
            assert!(!s.operation_pending(&current.operation_id)?);
            assert_eq!(s.operation(&current.operation_id)?.submission, "CONFIRMED");
            assert_eq!(s.operation(&current.operation_id)?.attempts, 1);
            assert_eq!(
                s.prepared_bytes(&current.operation_id)?.as_slice(),
                original_bytes.as_slice()
            );
            assert_eq!(
                s.prepared_bytes(&old_operation)?.as_slice(),
                old_bytes.as_slice()
            );
            assert_eq!(s.operation(&old_operation)?.attempts, 1);
            assert!(!s.operation_pending(&old_operation)?);
            assert_eq!(s.funding_jobs()?.len(), 1);
            assert!(
                !s.funding_status_quote(&current.id, &old_operation)?
                    .is_empty()
            );
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    let independent = store
        .call(|s| {
            let pool = s.ensure_capacity_group(
                "independent",
                &crate::rotation::test_capacity::small_reserve("5"),
                Some(alloy_primitives::U256::from(1_000_000)),
                0,
            )?;
            s.allocate_capacity_kind(&pool, AllocationKind::Small, true)?;
            Ok(s.funding_jobs()?
                .into_iter()
                .find(|job| job.pool_id == pool)
                .unwrap())
        })
        .await
        .unwrap();
    let deadline = now().unwrap() + 7200;
    save_quotes(&store, vec![independent.clone()], deadline).await;
    let independent_bytes = handle
        .prepare(request(&independent, deadline))
        .await
        .unwrap();
    let independent_operation = independent.operation_id;
    store
        .call(move |s| {
            assert_eq!(s.operation(&independent_operation)?.attempts, 0);
            assert_eq!(
                s.prepared_bytes(&independent_operation)?.as_slice(),
                independent_bytes.bytes()
            );
            assert!(s.operation_pending(&independent_operation)?);
            Ok(())
        })
        .await
        .unwrap();
    stop.cancel();
    drop(handle);
    drop(store);
    task.await.unwrap().unwrap();
}
