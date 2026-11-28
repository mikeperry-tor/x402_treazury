//! Signed expiry closes unfinished source work; the SDK owns current capital.
use super::*;
use crate::rotation::transaction::RecoveryEvidenceError;

enum ExpiryObservation {
    Ordinary,
    AfterScan { ordinary: bool },
}

impl Treasury {
    pub async fn recover_expired(&mut self, id: String, stop: &CancellationToken) -> Result<()> {
        if self.signed_source_work_fulfilled(&id).await? {
            return Ok(());
        }
        self.sync_once_with_context(
            stop,
            TreasuryObservationDemand::from_reason(TreasurySyncReason::RecoverExpired),
        )
        .await?;
        self.recover_expired_scanned(id, stop).await
    }

    /// Consume the canonical scan already completed by this same source owner.
    /// Callers that only reused a cached observation must request a fresh scan.
    pub(super) async fn recover_expired_scanned(
        &mut self,
        id: String,
        stop: &CancellationToken,
    ) -> Result<()> {
        if self.signed_source_work_fulfilled(&id).await? {
            return Ok(());
        }
        let lookup = id.clone();
        let (signed, was_confirmed) = self
            .store
            .call(move |s| {
                Ok((
                    s.expiry_operation_evidence(&lookup)?,
                    s.source_observation(&lookup)?
                        .is_some_and(|(state, _)| state == "CONFIRMED"),
                ))
            })
            .await?;
        // Authenticates the original signed identity/expiry even when the SDK
        // has no current record. A canonical positive (including shallow
        // inclusion) takes precedence over any absence/expiry inference.
        // Fully scanned SDK history establishes current non-inclusion. Signed
        // expiry prevents later inclusion on that chain. SDK expiry processing
        // already releases pending reservations; missing, relocated or spent
        // current inputs neither grant capital nor keep this source work open.
        ensure!(!stop.is_cancelled(), "expiry recovery cancelled");
        self.reconcile_source_expiry(&id, &signed, was_confirmed, true)
            .await?;
        Ok(())
    }
    async fn require_buried_expiry(&self, expiry: u32) -> Result<()> {
        let sync = self.current_source_observation().await?;
        let height = sync.height.context("missing sync height")?;
        let expiry = u64::from(expiry);
        ensure!(
            expiry > 0 && height >= expiry + u64::from(sync.confirmations),
            RecoveryEvidenceError::ExpiryNotBuried
        );
        Ok(())
    }

    pub(super) async fn current_source_observation(&self) -> Result<SyncObservation> {
        let status = self.store.call(|s| s.treasury_sync_state()).await?;
        let sync = status.sync.context(RecoveryEvidenceError::StaleSync)?;
        coverage::require_current_tip(&sync)?;
        ensure!(
            sync.is_ready_at(status.snapshot_revision) && status.snapshot_revision == self.revision,
            RecoveryEvidenceError::StaleSync
        );
        Ok(sync)
    }

    /// The caller has just validated the chain anchor at the preparation or
    /// first-disclosure boundary. Earlier attempts remain bound to this claim.
    pub(super) async fn check_superseded_funding_sources(&self, replacement: &str) -> Result<bool> {
        let mut cursor = String::new();
        loop {
            let current = replacement.to_owned();
            let after = cursor.clone();
            let page = self
                .store
                .call(move |s| s.superseded_funding_sources(&current, &after))
                .await?;
            if page.is_empty() {
                return Ok(!cursor.is_empty());
            }
            if cursor.is_empty() {
                self.current_source_observation().await?;
            }
            for operation in page {
                self.check_superseded_funding_source(&operation).await?;
                cursor = operation;
            }
        }
    }

    async fn check_superseded_funding_source(&self, operation: &str) -> Result<()> {
        if self.observe_expiry_source(operation).await? {
            let id = operation.to_owned();
            let (job, wallet) = self
                .store
                .call(move |s| s.superseded_source_refunded(&id))
                .await?
                .context("Earlier Zcash deposit confirmed and is awaiting its swap refund")?;
            self.observe_funding_refund(job, operation.to_owned(), wallet, true)
                .await?;
            let id = operation.to_owned();
            ensure!(
                self.store
                    .call(move |s| s.funding_refund_observed(&id))
                    .await?,
                "Earlier Zcash deposit confirmed and is awaiting an Ironwood refund receipt"
            );
        }
        Ok(())
    }

    /// Refresh earlier expiry observations after a scan, including when the
    /// original spends the only inputs the replacement could have selected.
    pub(super) async fn observe_expiry_sources_after_scan(
        &mut self,
        stop: &CancellationToken,
    ) -> Result<()> {
        let mut cursor = String::new();
        let mut busy = None;
        let mut unresolved = std::collections::BTreeSet::new();
        let observation = self
            .store
            .call(|s| s.treasury_sync_state())
            .await?
            .sync
            .context(RecoveryEvidenceError::StaleSync)?;
        let tip_checked = observation
            .at_observed_tip()
            .then_some(observation.checked_at)
            .flatten();
        while !stop.is_cancelled() {
            let after = cursor.clone();
            let page = self
                .store
                .call_retrying(move |s| s.live_expiry_sources(&after))
                .await?;
            if page.is_empty() {
                break;
            }
            for source in page {
                if stop.is_cancelled() {
                    return Ok(());
                }
                let operation = source.operation;
                cursor = operation.clone();
                match self
                    .observe_expiry_source_for(
                        &operation,
                        ExpiryObservation::AfterScan {
                            ordinary: source.ordinary,
                        },
                    )
                    .await
                {
                    Ok(true) => {
                        if let (Some(started), Some(checked)) = (source.started_at, tip_checked) {
                            self.confirmed_source_rechecks
                                .acknowledge(&operation, started, checked);
                        }
                    }
                    Err(error) => {
                        if source.was_confirmed
                            && !matches!(
                                error.downcast_ref::<RecoveryEvidenceError>(),
                                Some(
                                    RecoveryEvidenceError::ExpiryNotBuried
                                        | RecoveryEvidenceError::ConfirmationPending
                                )
                            )
                        {
                            unresolved.insert(operation.clone());
                        }
                        if crate::rotation::store::database_busy(&error) {
                            busy.get_or_insert(error);
                        } else if !error.is::<RecoveryEvidenceError>() {
                            super::diagnostics::report_pending_source_failure(
                                &error,
                                Some(&operation),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        if stop.is_cancelled() {
            return Ok(());
        }
        self.store
            .call(move |s| {
                s.record_source_input_reconciliation(Some(unresolved));
                Ok(())
            })
            .await?;
        busy.map_or(Ok(()), Err)
    }

    pub(super) async fn observe_expiry_source(&self, operation: &str) -> Result<bool> {
        self.observe_expiry_source_for(operation, ExpiryObservation::Ordinary)
            .await
    }

    async fn observe_expiry_source_for(
        &self,
        operation: &str,
        observation: ExpiryObservation,
    ) -> Result<bool> {
        let id = operation.to_owned();
        let Some((bytes, was_confirmed, refresh)) = self
            .store
            .call_retrying(move |s| {
                let confirmed = s
                    .source_observation(&id)?
                    .is_some_and(|(state, _)| state == "CONFIRMED");
                if !confirmed && s.source_provider_fulfilled_for_scan(&id)? {
                    return Ok(None);
                }
                let refresh = match observation {
                    ExpiryObservation::Ordinary => false,
                    ExpiryObservation::AfterScan { ordinary } => {
                        let refresh = !confirmed && s.reserve_expiry_refresh_needed(&id)?;
                        if !ordinary && !refresh {
                            return Ok(None);
                        }
                        refresh
                    }
                };
                Ok(Some((s.prepared_bytes(&id)?, confirmed, refresh)))
            })
            .await?
        else {
            return Ok(false);
        };
        self.reconcile_source_expiry(operation, &bytes, was_confirmed, refresh)
            .await
    }

    async fn reconcile_source_expiry(
        &self,
        operation: &str,
        bytes: &[u8],
        was_confirmed: bool,
        close_at_expiry: bool,
    ) -> Result<bool> {
        let transaction = super::submission::decode(bytes)?;
        match self.confirm_sdk_txid(operation, transaction.txid()).await {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => {}
            Err(error) => {
                if was_confirmed
                    && error.downcast_ref::<RecoveryEvidenceError>()
                        == Some(&RecoveryEvidenceError::ConfirmationPending)
                    && !self.reopen_displaced_confirmation(operation).await?
                {
                    return Err(RecoveryEvidenceError::HistoricalConfirmation.into());
                }
                return Err(error);
            }
        }
        let expiry = self
            .require_buried_expiry(u32::from(transaction.expiry_height()))
            .await;
        if was_confirmed
            && expiry.as_ref().err().and_then(|error| error.downcast_ref())
                == Some(&RecoveryEvidenceError::ExpiryNotBuried)
            && !self.reopen_displaced_confirmation(operation).await?
        {
            return Err(RecoveryEvidenceError::HistoricalConfirmation.into());
        }
        expiry?;
        if was_confirmed || close_at_expiry {
            let id = operation.to_owned();
            let revision = self.revision;
            self.store
                .call_retrying(move |s| s.resolve_expired(&id, revision))
                .await?;
        }
        Ok(false)
    }

    async fn reopen_displaced_confirmation(&self, operation: &str) -> Result<bool> {
        let observation = self.current_source_observation().await?;
        let id = operation.to_owned();
        self.store
            .call_retrying(move |s| s.reopen_displaced_source(&id, observation.snapshot_revision))
            .await
    }
}
