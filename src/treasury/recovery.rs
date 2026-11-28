//! Funding recovery never submits transactions or relaxes canonical expiry evidence.
use super::*;
use crate::rotation::{
    store::funding::{FundingJob, safely_unprepared},
    transaction::TransactionSubmission,
};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "status", content = "reason", rename_all = "snake_case")]
pub enum RecoveryOutcome {
    Recovered,
    Waiting(&'static str),
    OperatorRequired(&'static str),
}

/// Recovery disposition plus whether this invocation attempted the ordinary
/// source observation. Early operator dispositions do not abandon that work.
#[derive(Debug, Clone)]
pub struct RecoveryObservation {
    pub outcome: RecoveryOutcome,
    pub source_observed: bool,
    /// Safe rejection facts retained when the typed error becomes an outcome.
    pub confirmation: Option<crate::rotation::transaction::ConfirmationObservation>,
}
struct ObservationContext {
    scheduled: bool,
    source_observed: bool,
}

pub(crate) fn evidence_outcome(error: &anyhow::Error) -> Option<RecoveryOutcome> {
    use crate::rotation::transaction::RecoveryEvidenceError as Evidence;
    Some(match error.downcast_ref::<Evidence>()? {
        Evidence::ConfirmationPending => RecoveryOutcome::Waiting("zcash_confirmations_pending"),
        Evidence::ExpiryNotBuried => RecoveryOutcome::Waiting("waiting_for_transaction_expiry"),
        Evidence::HistoricalConfirmation => {
            RecoveryOutcome::Waiting("waiting_for_canonical_source")
        }
        Evidence::TipLag | Evidence::StaleSync | Evidence::ConfirmationMismatch => {
            RecoveryOutcome::Waiting("waiting_for_fresh_canonical_sync")
        }
        Evidence::TransactionMismatch => {
            RecoveryOutcome::OperatorRequired("conflicting_transaction_or_input_evidence")
        }
    })
}

impl Treasury {
    pub(crate) async fn recovery_needed(&self, job: &FundingJob) -> Result<bool> {
        if self.source_work_fulfilled(&job.operation_id).await? {
            return Ok(false);
        }
        let (id, operation) = (job.id.clone(), job.operation_id.clone());
        let facts = self
            .store
            .call(move |s| s.funding_facts(&id, &operation))
            .await?;
        Ok(facts.source_pending || (!facts.refund_reserve_released && (facts.recovery_due())))
    }

    pub async fn recover_funding_job(
        &mut self,
        job_id: String,
        allow_new_attempt: bool,
        sender: &mut impl TransactionSubmission,
        stop: &CancellationToken,
    ) -> Result<RecoveryOutcome> {
        Ok(self
            .recover_funding_observed(job_id, allow_new_attempt, sender, stop, false)
            .await?
            .outcome)
    }

    pub(crate) async fn recover_funding_observed(
        &mut self,
        job_id: String,
        allow_new_attempt: bool,
        sender: &mut impl TransactionSubmission,
        stop: &CancellationToken,
        scheduled: bool,
    ) -> Result<RecoveryObservation> {
        let mut observation = ObservationContext {
            scheduled,
            source_observed: false,
        };
        let result = self
            .recover_funding_job_inner(job_id, allow_new_attempt, sender, stop, &mut observation)
            .await;
        let confirmation = result.as_ref().err().and_then(|error| {
            error
                .downcast_ref::<crate::rotation::transaction::ConfirmationObservation>()
                .copied()
        });
        let outcome = match result {
            Err(error) => match evidence_outcome(&error) {
                Some(outcome) => outcome,
                None => return Err(error),
            },
            Ok(outcome) => outcome,
        };
        Ok(RecoveryObservation {
            outcome,
            source_observed: observation.source_observed,
            confirmation,
        })
    }
    async fn recover_funding_job_inner(
        &mut self,
        job_id: String,
        allow_new_attempt: bool,
        sender: &mut impl TransactionSubmission,
        stop: &CancellationToken,
        observation: &mut ObservationContext,
    ) -> Result<RecoveryOutcome> {
        use RecoveryOutcome::*;
        let lookup = job_id.clone();
        if let Some(complete) = self
            .store
            .call(move |s| {
                let job = s.funding_job(&lookup)?.context("funding job missing")?;
                if s.funding_operation_fulfilled(&job.operation_id)? {
                    Ok(Some(
                        s.finish_funding_if_proven(&job.id, &job.operation_id)?,
                    ))
                } else {
                    Ok(None)
                }
            })
            .await?
        {
            return Ok(if complete {
                Recovered
            } else {
                Waiting("swap_fulfilled_waiting_for_credit")
            });
        }
        self.drain_calculation().await;
        ensure!(self.healthy, "treasury requires reopen");
        if crate::qualification::active() {
            return Ok(OperatorRequired("qualification_recovery_requires_review"));
        }
        let (job, source, reserve_released) = self.load_recovery_source(job_id).await?;
        let completed_job = job.id.clone();
        let completed_operation = job.operation_id.clone();
        if self
            .store
            .call(move |s| {
                Ok(
                    s.finish_funding_if_proven(&completed_job, &completed_operation)?
                        && !s
                            .funding_facts(&completed_job, &completed_operation)?
                            .source_pending,
                )
            })
            .await?
        {
            return Ok(Recovered);
        }
        if reserve_released {
            return Ok(Waiting("reserve_slot_released"));
        }
        let Some((submission, attempts, expiry)) = source else {
            return self.recover_unprepared_job(&job, allow_new_attempt).await;
        };
        if matches!(submission.as_str(), "CONFIRMED" | "EXPIRED") {
            return self
                .recover_closed_source(
                    &job,
                    &submission,
                    allow_new_attempt,
                    stop,
                    observation.scheduled,
                )
                .await;
        }
        let operation_id = job.operation_id.clone();
        let expiry = u64::from(expiry);
        let revision_before_observation = self.revision;
        if attempts > 0 || expiry == 0 {
            if let Some(outcome) = self
                .observe_recovery_source(&operation_id, sender, stop, observation)
                .await?
            {
                return Ok(outcome);
            }
            let lookup = operation_id.clone();
            let (sync, confirmed) = self
                .store
                .call(move |s| {
                    Ok((
                        s.funding_sync_observation()?,
                        s.source_observation(&lookup)?
                            .is_some_and(|(state, _)| state == "CONFIRMED"),
                    ))
                })
                .await?;
            if confirmed {
                let (id, operation) = (job.id.clone(), job.operation_id.clone());
                if self
                    .store
                    .call(move |s| s.finish_funding_if_proven(&id, &operation))
                    .await?
                {
                    return Ok(Recovered);
                }
                return self.reauthorize_recovery(&job, allow_new_attempt).await;
            }
            if expiry > 0
                && sync.height.is_none_or(|height| {
                    height < expiry.saturating_add(u64::from(sync.confirmations))
                })
            {
                return Ok(Waiting("waiting_for_transaction_expiry"));
            }
        }
        if expiry == 0 {
            return Ok(Waiting("waiting_for_original_confirmation_or_swap_outcome"));
        }
        // A scheduled first proof scan is also the next observation. Until due,
        // an unburied saved height cannot justify another scan just to forecast
        // expiry. Explicit recovery and an already buried expiry retain their
        // one completed canonical-tip scan, exact inputs and publication checks.
        if observation.scheduled && !self.observation.ready() && self.observation.failed() {
            return Ok(Waiting("waiting_for_fresh_canonical_sync"));
        }
        if observation.scheduled && attempts == 0 && !self.observation.ready() {
            let sync = self.store.call(|s| s.funding_sync_observation()).await?;
            if sync
                .height
                .is_none_or(|height| height < expiry.saturating_add(u64::from(sync.confirmations)))
            {
                return Ok(Waiting("waiting_for_transaction_expiry"));
            }
        }
        observation.source_observed = true;
        if self.revision != revision_before_observation
            && self.reusable_sync_revision == Some(self.revision)
        {
            // The ordinary observation just completed the canonical scan. Do
            // not scan again merely to publish its already-established proof.
            self.recover_expired_scanned(operation_id, stop).await?;
        } else {
            self.recover_expired(operation_id, stop).await?;
        }
        let id = job.id.clone();
        let operation = job.operation_id.clone();
        if self
            .store
            .call(move |s| s.finish_funding_if_proven(&id, &operation))
            .await?
        {
            return Ok(Recovered);
        }
        self.reauthorize_recovery(&job, allow_new_attempt).await
    }

    async fn load_recovery_source(
        &self,
        job_id: String,
    ) -> Result<(FundingJob, Option<(String, i64, u32)>, bool)> {
        let (job, source, refund_due, reserve_released) = self
            .store
            .call(move |s| {
                let job = s.funding_job(&job_id)?.context("recovery job missing")?;
                let source = s
                    .source_observation(&job.operation_id)?
                    .map(|(submission, attempts)| {
                        Ok::<_, anyhow::Error>((
                            submission,
                            attempts,
                            s.signed_expiry_height(&job.operation_id)?,
                        ))
                    })
                    .transpose()?;
                let facts = s.funding_facts(&job.id, &job.operation_id)?;
                Ok((
                    job,
                    source,
                    facts.refund_observation_needed(),
                    facts.refund_reserve_released && !facts.source_pending,
                ))
            })
            .await?;
        if refund_due
            && let Err(error) = self
                .observe_funding_refund(
                    job.id.clone(),
                    job.operation_id.clone(),
                    job.pool_name.clone(),
                    false,
                )
                .await
        {
            diagnostics::report_pending_source_failure(&error, Some(&job.operation_id));
        }
        Ok((job, source, reserve_released))
    }

    async fn recover_unprepared_job(
        &mut self,
        job: &FundingJob,
        allow_new_attempt: bool,
    ) -> Result<RecoveryOutcome> {
        use RecoveryOutcome::*;
        let (id, operation) = (job.id.clone(), job.operation_id.clone());
        let facts = self
            .store
            .call(move |s| s.funding_facts(&id, &operation))
            .await?;
        if !safely_unprepared(&facts) {
            return Ok(OperatorRequired("preparation_outcome_unknown"));
        }
        let id = job.id.clone();
        let expected_operation = job.operation_id.clone();
        let completed = self
            .store
            .call(move |s| {
                s.close_unprepared_funding_for_operation(&id, &expected_operation)?;
                s.finish_funding_if_proven(&id, &expected_operation)
            })
            .await?;
        if completed {
            return Ok(Recovered);
        }
        self.reauthorize_recovery(job, allow_new_attempt).await
    }

    async fn recover_closed_source(
        &mut self,
        job: &FundingJob,
        submission: &str,
        allow_new_attempt: bool,
        stop: &CancellationToken,
        scheduled: bool,
    ) -> Result<RecoveryOutcome> {
        if allow_new_attempt && submission == "EXPIRED" {
            let id = job.operation_id.clone();
            // Serving can use the shared scan. Explicit recovery also works
            // when the wallet was opened without a scan owner.
            if !scheduled
                && !self
                    .reusable_observation()
                    .await?
                    .is_some_and(|sync| sync.at_observed_tip())
            {
                self.recover_expired(id, stop).await?;
            } else {
                self.recover_expired_scanned(id, stop).await?;
            }
        } else if allow_new_attempt
            && !scheduled
            && submission == "CONFIRMED"
            && self.sync_settings.is_some()
            && matches!(job.provider_outcome.as_deref(), Some("FAILED" | "REFUNDED"))
        {
            self.sync_for_command(
                stop,
                TreasuryObservationDemand::from_reason(TreasurySyncReason::RecoverExpired),
            )
            .await?;
            self.observe_expiry_source(&job.operation_id).await?;
        }
        self.reauthorize_recovery(job, allow_new_attempt).await
    }

    /// Reauthorize only after the original closes and current funding is enabled.
    async fn reauthorize_recovery(
        &mut self,
        job: &FundingJob,
        allow_new_attempt: bool,
    ) -> Result<RecoveryOutcome> {
        use RecoveryOutcome::*;
        let (id, operation) = (job.id.clone(), job.operation_id.clone());
        if !self
            .store
            .call(move |s| s.funding_retry_allowed(&id, &operation))
            .await?
        {
            return Ok(Waiting(
                if self.source_work_fulfilled(&job.operation_id).await? {
                    "swap_fulfilled_waiting_for_credit"
                } else if job.provider_outcome.as_deref() == Some("REFUNDED") {
                    "waiting_for_confirmed_refund"
                } else {
                    "swap_outcome_pending"
                },
            ));
        }
        if !allow_new_attempt {
            return Ok(Waiting("funding_disabled"));
        }
        let id = job.id.clone();
        let expected_operation = job.operation_id.clone();
        self.store
            .call(move |s| s.reauthorize_closed_funding_for_operation(&id, &expected_operation))
            .await?;
        Ok(Recovered)
    }

    async fn observe_recovery_source(
        &mut self,
        operation_id: &str,
        sender: &mut impl TransactionSubmission,
        stop: &CancellationToken,
        observation: &mut ObservationContext,
    ) -> Result<Option<RecoveryOutcome>> {
        use RecoveryOutcome::*;
        // Submitted/ambiguous work is observed, never resubmitted. Even expired
        // operations still require the caller's canonical-tip expiry proof.
        observation.source_observed = true;
        let result = if observation.scheduled {
            self.reconcile_for_observation(operation_id.to_owned(), sender, stop)
                .await
        } else {
            self.reconcile_prepared(operation_id.to_owned(), sender, stop)
                .await
        };
        if let Err(error) = result {
            if error.downcast_ref::<crate::rotation::transaction::RecoveryEvidenceError>()
                == Some(&crate::rotation::transaction::RecoveryEvidenceError::ConfirmationPending)
            {
                return Ok(Some(Waiting("zcash_confirmations_pending")));
            }
            return Err(error);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotation::store::funding::FundingPhase;
    struct NoNetwork;
    impl TransactionSubmission for NoNetwork {
        async fn submit(
            &mut self,
            _: crate::rotation::transaction::BroadcastTransaction,
        ) -> Result<crate::rotation::transaction::SubmissionOutcome> {
            panic!("recovery must never submit")
        }
        async fn lookup(
            &mut self,
            _: &crate::rotation::transaction::PreparedTransaction,
        ) -> Result<crate::rotation::transaction::TransactionPresence> {
            panic!("unprepared recovery must not look up a transaction")
        }
    }

    #[test]
    fn conflicting_evidence_never_becomes_a_retryable_reset() {
        assert_eq!(
            evidence_outcome(
                &anyhow::Error::new(
                    crate::rotation::transaction::RecoveryEvidenceError::TransactionMismatch
                )
                .context("outer diagnostic")
            ),
            Some(RecoveryOutcome::OperatorRequired(
                "conflicting_transaction_or_input_evidence"
            ))
        );
        assert_eq!(
            evidence_outcome(&anyhow::Error::new(
                crate::rotation::transaction::RecoveryEvidenceError::ExpiryNotBuried
            )),
            Some(RecoveryOutcome::Waiting("waiting_for_transaction_expiry"))
        );
        assert_eq!(
            evidence_outcome(&anyhow::anyhow!("private upstream error")),
            None
        );
    }
    #[test]
    fn confirmation_facts_wait_for_canonical_observation_through_context() {
        use crate::rotation::transaction::{ConfirmationObservation, RecoveryEvidenceError};
        for wallet_height in [None, Some(98)] {
            let observation = ConfirmationObservation {
                lookup_height: 100,
                wallet_height,
                scanned_height: Some(101),
            };
            let error = anyhow::Error::new(RecoveryEvidenceError::ConfirmationMismatch)
                .context(observation)
                .context("private upstream detail");
            assert_eq!(
                evidence_outcome(&error),
                Some(RecoveryOutcome::Waiting("waiting_for_fresh_canonical_sync"))
            );
            assert_eq!(
                crate::treasury::diagnostics::sync_detail(&error),
                Some(observation.to_string())
            );
        }
    }

    #[test]
    fn mutable_chain_observations_wait_without_releasing_original_work() {
        use crate::rotation::transaction::RecoveryEvidenceError as Evidence;
        assert_eq!(
            evidence_outcome(&anyhow::Error::new(Evidence::ConfirmationMismatch)),
            Some(RecoveryOutcome::Waiting("waiting_for_fresh_canonical_sync"))
        );
        assert_eq!(
            evidence_outcome(&anyhow::Error::new(Evidence::TransactionMismatch)),
            Some(RecoveryOutcome::OperatorRequired(
                "conflicting_transaction_or_input_evidence"
            ))
        );
    }

    #[test]
    fn diagnostic_text_cannot_select_a_recovery_disposition() {
        use crate::rotation::transaction::RecoveryEvidenceError as Evidence;
        for evidence in [
            Evidence::ExpiryNotBuried,
            Evidence::TipLag,
            Evidence::StaleSync,
            Evidence::TransactionMismatch,
            Evidence::ConfirmationMismatch,
            Evidence::ConfirmationPending,
        ] {
            let prose = evidence.to_string();
            assert!(evidence_outcome(&anyhow::anyhow!(prose)).is_none());
            let typed = anyhow::Error::new(evidence).context("arbitrary diagnostic context");
            assert!(evidence_outcome(&typed).is_some());
        }
    }

    #[tokio::test]
    async fn recovery_requires_preparation_evidence_even_when_funding_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut owner = Treasury::create(state.clone(), key.clone(), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
        crate::rotation::test_capacity::treasury_pair(
            &owner,
            "test",
            "2",
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0,
        )
        .await
        .unwrap();
        let job = owner.status().await.unwrap().funding_jobs.remove(0);
        let (operation, pool) = (job.operation_id.clone(), job.pool_id.clone());
        owner
            .store
            .call(move |s| s.accept_preparation(&operation, Some(&pool), 10, None))
            .await
            .unwrap();
        let id = job.id.clone();
        owner
            .store
            .call(move |s| {
                s.advance_funding(&id, FundingPhase::Preparing, FundingPhase::RecoveryRequired)
            })
            .await
            .unwrap();
        let stop = CancellationToken::new();
        let observation = owner
            .recover_funding_observed(job.id.clone(), true, &mut NoNetwork, &stop, true)
            .await
            .unwrap();
        assert!(
            !observation.source_observed,
            "early disposition must not claim a source observation"
        );
        assert_eq!(
            observation.outcome,
            RecoveryOutcome::OperatorRequired("preparation_outcome_unknown")
        );
        let id = job.id.clone();
        owner
            .store
            .call(move |s| {
                s.defer_funding(
                    &id,
                    0,
                    Some("quote_refresh_exhausted; no preparation started"),
                    false,
                )
            })
            .await
            .unwrap();
        assert_eq!(
            owner
                .recover_funding_job(job.id.clone(), false, &mut NoNetwork, &stop)
                .await
                .unwrap(),
            RecoveryOutcome::OperatorRequired("preparation_outcome_unknown")
        );
        let before = recovery_rows(dir.path(), false);
        assert_eq!(
            owner
                .recover_funding_job(job.id.clone(), true, &mut NoNetwork, &stop)
                .await
                .unwrap(),
            RecoveryOutcome::OperatorRequired("preparation_outcome_unknown")
        );
        assert_eq!(recovery_rows(dir.path(), false), before);
        let original = job.clone();
        owner
            .store
            .call(move |store| {
                let facts = store.funding_facts(&original.id, &original.operation_id)?;
                assert!(facts.preparation_accepted);
                assert!(!facts.archived && !facts.source_closed);
                assert_eq!(
                    store.funding_job(&original.id)?.unwrap().operation_id,
                    original.operation_id
                );
                Ok(())
            })
            .await
            .unwrap();
        assert!(owner.status().await.unwrap().treasury_operations.is_empty());
        owner.close().await.unwrap();
    }

    async fn unfunded_recovery_fixture() -> (tempfile::TempDir, Treasury, Vec<FundingJob>) {
        let dir = tempfile::tempdir().unwrap();
        let owner = Treasury::create(dir.path().join("state"), dir.path().join("key"), 2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
        crate::rotation::test_capacity::treasury_pair(
            &owner,
            "disposition",
            "2",
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0,
        )
        .await
        .unwrap();
        let jobs = owner.status().await.unwrap().funding_jobs;
        (dir, owner, jobs)
    }

    #[tokio::test]
    async fn confirmed_source_waits_after_bound_negative_swap_without_network() {
        use crate::rotation::{near::SwapStatus, transaction::TransactionFacts};
        for terminal in [None, Some(SwapStatus::Failed), Some(SwapStatus::Refunded)] {
            let (dir, mut owner, jobs) = unfunded_recovery_fixture().await;
            let job = jobs[0].clone();
            let original = job.operation_id.clone();
            let selected = job.clone();
            let sdk = snapshot(owner.client.as_ref().unwrap()).await.unwrap();
            let result = terminal;
            owner.revision = owner
                .store
                .call(move |s| {
                    s.save_funding_quote(
                        &selected.id,
                        &serde_json::to_vec(&serde_json::json!({
                            "request":{"amount":selected.target,"recipient":selected.recipient}
                        }))?,
                    )?;
                    s.accept_preparation(
                        &selected.operation_id,
                        Some(&selected.pool_id),
                        60,
                        None,
                    )?;
                    let revision = s.prepare_with_facts(
                        &selected.operation_id,
                        s.snapshot()?.0,
                        &sdk,
                        crate::rotation::store::test_support::transaction_raw(2_000_100).as_slice(),
                        Some(TransactionFacts {
                            txid: crate::rotation::store::test_support::transaction_txid(2_000_100),
                            expiry_height: 2_000_100,
                            amount_zatoshis: 50,
                            fee_zatoshis: 10,
                            deadline: Some(now()? + 7200),
                        }),
                    )?;
                    s.request_broadcast(&selected.operation_id, now()?, 2_000_000, false)?;
                    s.confirm_spend(&selected.operation_id)?;
                    s.reconcile_funding_phase(&selected.id, &selected.operation_id)?;
                    if let Some(status) = result {
                        s.record_provider_outcome(
                            &selected.id,
                            &selected.operation_id,
                            &status,
                            now()?,
                        )?;
                    }
                    Ok(revision)
                })
                .await
                .unwrap();
            let identity = owner.status().await.unwrap().treasury_id;
            for stage in ["ordinary", "cancelled", "restarted"] {
                if stage == "restarted" {
                    owner.close().await.unwrap();
                    owner = Treasury::open(
                        dir.path().join("state"),
                        dir.path().join("key"),
                        identity.clone(),
                    )
                    .await
                    .unwrap();
                }
                let stop = CancellationToken::new();
                if stage == "cancelled" {
                    stop.cancel();
                }
                let outcome = owner
                    .recover_funding_job(job.id.clone(), true, &mut NoNetwork, &stop)
                    .await
                    .unwrap();
                let reason = if terminal == Some(SwapStatus::Refunded) {
                    "waiting_for_confirmed_refund"
                } else {
                    "swap_outcome_pending"
                };
                assert_eq!(outcome, RecoveryOutcome::Waiting(reason));
                let (id, original) = (job.id.clone(), original.clone());
                owner
                    .store
                    .call(move |s| {
                        let current = s.funding_job(&id)?.unwrap();
                        assert_eq!(current.operation_id, original);
                        assert!(!s.funding_facts(&id, &original)?.archived);
                        assert_eq!(s.operation(&original)?.submission, "CONFIRMED");
                        assert_eq!(s.operation(&original)?.attempts, 1);
                        assert_eq!(
                            s.prepared_bytes(&original)?.as_slice(),
                            crate::rotation::store::test_support::transaction_raw(2_000_100)
                                .as_slice()
                        );
                        assert!(!s.operation_pending(&original)?);
                        Ok(())
                    })
                    .await
                    .unwrap();
            }
            owner.close().await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn buried_unsubmitted_source_cannot_bypass_failed_scan_backoff() {
        let (dir, mut owner, jobs) = unfunded_recovery_fixture().await;
        let job = jobs[0].clone();
        let selected = job.clone();
        owner.revision = owner
            .store
            .call(move |s| {
                s.accept_preparation(&selected.operation_id, Some(&selected.pool_id), 60, None)?;
                let revision = s.snapshot()?.0;
                s.prepare_with_facts(
                    &selected.operation_id,
                    revision,
                    b"fixture snapshot",
                    crate::rotation::store::test_support::transaction_raw(100).as_slice(),
                    Some(crate::rotation::transaction::TransactionFacts {
                        txid: crate::rotation::store::test_support::transaction_txid(100),
                        expiry_height: 100,
                        amount_zatoshis: 50,
                        fee_zatoshis: 10,
                        deadline: Some(10000),
                    }),
                )?;
                let (revision, snapshot) = s.snapshot()?;
                s.save_sync_snapshot(
                    revision,
                    &snapshot,
                    Some(SyncObservation {
                        phase: SyncPhase::Ready,
                        last_error: None,
                        snapshot_revision: revision,
                        started_snapshot_revision: None,
                        checked_at: Some(now()?),
                        checkpoint_at: 0,
                        scanned_blocks: 1,
                        target_height: Some(500),
                        height: Some(500),
                        observed_tip_height: Some(500),
                        confirmations: 3,
                        confirmed_pool_balances_zatoshis: None,
                        confirmed_shielded_zatoshis: 0,
                        spendable_shielded_zatoshis: 0,
                    }),
                )
            })
            .await
            .unwrap();
        owner.observation.complete(false);
        owner.observation.complete(false);
        let due = owner.observation.due();
        let retained = recovery_rows(dir.path(), true);
        for seconds in [60, 59] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            let result = owner
                .recover_funding_observed(
                    job.id.clone(),
                    false,
                    &mut NoNetwork,
                    &CancellationToken::new(),
                    true,
                )
                .await
                .unwrap();
            assert_eq!(
                result.outcome,
                RecoveryOutcome::Waiting("waiting_for_fresh_canonical_sync")
            );
            assert_eq!(owner.observation.due(), due);
            owner.status().await.unwrap();
            assert_eq!(recovery_rows(dir.path(), true), retained);
        }
        // Explicit submitted recovery retains canonical validation even during
        // the scheduled cooldown. Missing settings identifies its attempted scan;
        // cached observation would instead report observation unavailable.
        let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
        db.execute(
            "UPDATE treasury_operations SET attempts=1 WHERE id=?1",
            [&job.operation_id],
        )
        .unwrap();
        drop(db);
        let error = owner
            .recover_funding_job(job.id, false, &mut NoNetwork, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("sync endpoint not configured"),
            "{error:#}"
        );
        owner.close().await.unwrap();
    }

    fn recovery_rows(
        dir: &std::path::Path,
        financial_only: bool,
    ) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
        let db = rusqlite::Connection::open_with_flags(
            dir.join("state/state.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut queries = vec![
            "SELECT * FROM operation_network ORDER BY operation_id",
            "SELECT * FROM outgoing ORDER BY id",
            "SELECT * FROM treasury_operations ORDER BY id",
            "SELECT * FROM payment_attempts ORDER BY id",
            "SELECT * FROM reserve_claims ORDER BY pool_id,slot",
            "SELECT id,role,balance,unresolved_exposure FROM wallets ORDER BY id",
            "SELECT * FROM funding_jobs ORDER BY id",
        ];
        if !financial_only {
            queries.extend([
                "SELECT * FROM funding_progress ORDER BY job_id",
                "SELECT * FROM funding_recovery ORDER BY operation_id",
                "SELECT * FROM funding_quote_refreshes ORDER BY operation_id",
                "SELECT * FROM funding_health ORDER BY job_id",
                "SELECT * FROM funding_refunds ORDER BY job_id",
            ]);
        }
        queries
            .into_iter()
            .map(|sql| {
                let mut statement = db.prepare(sql).unwrap();
                let columns = statement.column_count();
                statement
                    .query_map([], |row| {
                        (0..columns).map(|column| row.get(column)).collect()
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            })
            .collect()
    }

    #[tokio::test]
    async fn accepted_calculation_ownership_overrules_phase_and_diagnostic_text() {
        let (dir, mut owner, jobs) = unfunded_recovery_fixture().await;
        let job = &jobs[0];
        let (id, pool) = (job.operation_id.clone(), job.pool_id.clone());
        owner
            .store
            .call(move |s| s.accept_preparation(&id, Some(&pool), 10, None))
            .await
            .unwrap();
        let stop = CancellationToken::new();
        for reason in [
            None,
            Some("quote_refresh_exhausted; no preparation started"),
            Some("arbitrary annotation"),
        ] {
            let id = job.id.clone();
            owner
                .store
                .call(move |s| s.defer_funding(&id, 0, reason, false))
                .await
                .unwrap();
            let before = recovery_rows(dir.path(), false);
            let result = owner
                .recover_funding_observed(job.id.clone(), true, &mut NoNetwork, &stop, true)
                .await
                .unwrap();
            assert_eq!(
                result.outcome,
                RecoveryOutcome::OperatorRequired("preparation_outcome_unknown")
            );
            assert!(!result.source_observed);
            assert_eq!(recovery_rows(dir.path(), false), before);
        }
        owner.close().await.unwrap();
    }

    #[tokio::test]
    async fn untouched_incomplete_quote_recovers_without_network_or_source_work() {
        let (_dir, mut owner, jobs) = unfunded_recovery_fixture().await;
        let job = jobs[0].clone();
        let selected = job.clone();
        owner
            .store
            .call(move |s| {
                s.save_funding_quote(
                    &selected.id,
                    &serde_json::to_vec(&serde_json::json!({
                        "request":{"amount":selected.target,"recipient":selected.recipient}
                    }))?,
                )?;
                s.record_provider_outcome(
                    &selected.id,
                    &selected.operation_id,
                    &crate::rotation::near::SwapStatus::IncompleteDeposit,
                    now()?,
                )?;
                s.close_unprepared_funding(&selected.id)?;
                let facts = s.funding_facts(&selected.id, &selected.operation_id)?;
                assert!(facts.source_never_disclosed() && facts.new_funding_allowed);
                assert!(!facts.credit_needed() && !facts.status_needed());
                assert!(facts.archived);
                Ok(())
            })
            .await
            .unwrap();
        let result = owner
            .recover_funding_observed(
                job.id.clone(),
                true,
                &mut NoNetwork,
                &CancellationToken::new(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(result.outcome, RecoveryOutcome::Recovered);
        assert!(!result.source_observed);
        let current = owner
            .status()
            .await
            .unwrap()
            .funding_jobs
            .into_iter()
            .find(|j| j.id == job.id)
            .unwrap();
        assert_ne!(current.operation_id, job.operation_id);
        owner.close().await.unwrap();
    }

    #[tokio::test]
    async fn reconstructed_unpublished_funding_resets_without_network_or_disclosure() {
        for allowed in [false, true] {
            let (dir, owner, jobs) = unfunded_recovery_fixture().await;
            let job = jobs[0].clone();
            let selected = job.clone();
            owner
                .store
                .call(move |s| {
                    s.save_funding_quote(
                        &selected.id,
                        &serde_json::to_vec(&serde_json::json!({
                            "request":{"amount":selected.target,"recipient":selected.recipient}
                        }))?,
                    )?;
                    s.accept_preparation(
                        &selected.operation_id,
                        Some(&selected.pool_id),
                        10,
                        None,
                    )?;
                    s.record_provider_outcome(
                        &selected.id,
                        &selected.operation_id,
                        &crate::rotation::near::SwapStatus::IncompleteDeposit,
                        now()?,
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
            let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
            let intent: Vec<u8> = db
                .query_row(
                    "SELECT preparation FROM operation_network WHERE operation_id=?1",
                    [&job.operation_id],
                    |r| r.get(0),
                )
                .unwrap();
            let identity = owner.status().await.unwrap().treasury_id;
            owner.close().await.unwrap();
            // Store inspection alone is not the exclusive SDK reconstruction barrier.
            let inspected = Store::open(
                &dir.path().join("state"),
                &dir.path().join("key"),
                &identity,
            )
            .unwrap();
            assert!(
                !inspected
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .source_closed
            );
            drop(inspected);
            let mut owner =
                Treasury::open(dir.path().join("state"), dir.path().join("key"), identity)
                    .await
                    .unwrap();
            let id = job.id.clone();
            let original = job.operation_id.clone();
            owner
                .store
                .call(move |s| {
                    let facts = s.funding_facts(&id, &original)?;
                    assert!(facts.source_never_disclosed());
                    assert!(!facts.credit_needed() && !facts.status_needed());
                    assert!(facts.archived);
                    assert!(s.require_unstarted_preparation(&original).is_err());
                    let report = s.qualification_state()?;
                    assert!(
                        !report["pending_source_operations"]
                            .as_array()
                            .unwrap()
                            .contains(&serde_json::json!(original))
                    );
                    assert!(
                        report["unprepared_archives"]
                            .as_array()
                            .unwrap()
                            .contains(&serde_json::json!(original))
                    );
                    assert!(
                        report["source_preparations"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|p| p["operation_id"] == original)
                    );
                    Ok(())
                })
                .await
                .unwrap();
            let result = owner
                .recover_funding_observed(
                    job.id.clone(),
                    allowed,
                    &mut NoNetwork,
                    &CancellationToken::new(),
                    true,
                )
                .await
                .unwrap();
            assert!(!result.source_observed);
            assert_eq!(
                result.outcome,
                if allowed {
                    RecoveryOutcome::Recovered
                } else {
                    RecoveryOutcome::Waiting("funding_disabled")
                }
            );
            let current = owner
                .status()
                .await
                .unwrap()
                .funding_jobs
                .into_iter()
                .find(|j| j.id == job.id)
                .unwrap();
            assert_eq!(current.operation_id == job.operation_id, !allowed);
            assert_eq!(
                intent,
                db.query_row::<Vec<u8>, _, _>(
                    "SELECT preparation FROM operation_network WHERE operation_id=?1",
                    [&job.operation_id],
                    |r| r.get(0)
                )
                .unwrap()
            );
            assert_eq!(
                db.query_row::<i64, _, _>("SELECT COUNT(*) FROM outgoing", [], |r| r.get(0))
                    .unwrap(),
                0
            );
            assert!(owner.status().await.unwrap().treasury_operations.is_empty());
            owner.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn repeated_safe_recovery_preserves_old_archives_across_reopen() {
        let (dir, mut owner, jobs) = unfunded_recovery_fixture().await;
        let mut job = jobs[0].clone();
        let identity = owner.status().await.unwrap().treasury_id;
        let stop = CancellationToken::new();
        let mut archived_operations = Vec::new();
        for _ in 0..5 {
            let id = job.id.clone();
            let original = job.operation_id.clone();
            owner
                .store
                .call(move |store| {
                    store.close_unprepared_funding(&id)?;
                    store.record_source_operator_requirement(
                        &id,
                        &original,
                        "funding_recovery_requires_operator; recovery_attempt_limit_reached",
                    )
                })
                .await
                .unwrap();
            // Existing archives can predate the proven-nondisclosure marker.
            // Their exact history remains; absence of the marker grants no new authority.
            let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
            db.execute(
                "DELETE FROM funding_quote_refreshes WHERE operation_id=?1",
                [&job.operation_id],
            )
            .unwrap();
            drop(db);
            archived_operations.push(job.operation_id.clone());
            owner.close().await.unwrap();
            owner = Treasury::open(
                dir.path().join("state"),
                dir.path().join("key"),
                identity.clone(),
            )
            .await
            .unwrap();
            let id = job.id.clone();
            let original = job.operation_id.clone();
            owner
                .store
                .call(move |store| {
                    let facts = store.funding_facts(&id, &original)?;
                    assert!(facts.archived && facts.source_closed);
                    assert!(!facts.preparation_accepted && !facts.source_pending);
                    assert!(facts.source_submission.is_none());
                    assert!(!facts.initial_credit_recorded);
                    Ok(())
                })
                .await
                .unwrap();
            let before = recovery_rows(dir.path(), false);
            let financial_before = recovery_rows(dir.path(), true);
            for _ in 0..2 {
                let observation = owner
                    .recover_funding_observed(job.id.clone(), false, &mut NoNetwork, &stop, true)
                    .await
                    .unwrap();
                assert_eq!(
                    observation.outcome,
                    RecoveryOutcome::Waiting("funding_disabled")
                );
                assert!(!observation.source_observed);
                assert_eq!(recovery_rows(dir.path(), false), before);
            }
            let observation = owner
                .recover_funding_observed(job.id.clone(), true, &mut NoNetwork, &stop, true)
                .await
                .unwrap();
            assert_eq!(observation.outcome, RecoveryOutcome::Recovered);
            assert!(!observation.source_observed);
            let id = job.id.clone();
            let next = owner
                .store
                .call(move |store| {
                    let next = store.funding_job(&id)?.unwrap();
                    let facts = store.funding_facts(&id, &next.operation_id)?;
                    assert!(
                        !facts.archived && !facts.preparation_accepted && !facts.source_pending
                    );
                    assert!(facts.source_submission.is_none());
                    assert!(!facts.initial_credit_recorded);
                    Ok(next)
                })
                .await
                .unwrap();
            assert_ne!(next.operation_id, job.operation_id);
            assert_eq!(next.phase, FundingPhase::Allocated);
            assert_eq!(recovery_rows(dir.path(), true), financial_before);
            let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
            let mut statement = db.prepare("SELECT operation_id FROM funding_recovery WHERE job_id=?1 ORDER BY operation_id").unwrap();
            let saved = statement
                .query_map([&job.id], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            let mut expected = archived_operations.clone();
            expected.sort();
            assert_eq!(saved, expected, "each exact original remains archived once");
            assert!(owner.status().await.unwrap().treasury_operations.is_empty());
            assert!(!owner.status().await.unwrap().outgoing_pending);
            job = next;
        }
        owner.close().await.unwrap();
    }
}
