//! Signed expiry closes unfinished source work; the SDK owns current capital.
use super::*;
use crate::rotation::transaction::RecoveryEvidenceError;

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
        let signed = self
            .store
            .call(move |s| s.expiry_operation_evidence(&lookup))
            .await?;
        // Authenticates the original signed identity/expiry even when the SDK
        // has no current record. A canonical positive (including shallow
        // inclusion) takes precedence over any absence/expiry inference.
        let transaction = super::submission::decode(&signed)?;
        if self
            .confirm_sdk_txid(&id, transaction.txid())
            .await?
            .is_some()
        {
            return Ok(());
        }
        self.require_buried_expiry(u32::from(transaction.expiry_height()))
            .await?;
        // Fully scanned SDK history establishes current non-inclusion. Signed
        // expiry prevents later inclusion on that chain. SDK expiry processing
        // already releases pending reservations; missing, relocated or spent
        // current inputs neither grant capital nor keep this source work open.
        ensure!(!stop.is_cancelled(), "expiry recovery cancelled");
        let revision = self.revision;
        self.store
            .call(move |s| s.resolve_expired(&id, revision))
            .await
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

    async fn current_source_observation(&self) -> Result<SyncObservation> {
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
            self.observe_funding_refund(job, operation.to_owned(), wallet)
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
        &self,
        stop: &CancellationToken,
    ) -> Result<()> {
        let mut cursor = String::new();
        let mut busy = None;
        while !stop.is_cancelled() {
            let after = cursor.clone();
            let page = self
                .store
                .call_retrying(move |s| s.live_expiry_sources(&after))
                .await?;
            if page.is_empty() {
                break;
            }
            for operation in page {
                if stop.is_cancelled() {
                    return Ok(());
                }
                if let Err(error) = self.observe_expiry_source(&operation).await {
                    if crate::rotation::store::database_busy(&error) {
                        busy.get_or_insert(error);
                    } else if !error.is::<RecoveryEvidenceError>() {
                        super::diagnostics::report_pending_source_failure(&error, Some(&operation));
                    }
                }
                cursor = operation;
            }
        }
        busy.map_or(Ok(()), Err)
    }

    pub(super) async fn observe_expiry_source(&self, operation: &str) -> Result<bool> {
        let id = operation.to_owned();
        let (bytes, was_confirmed) = self
            .store
            .call_retrying(move |s| {
                let confirmed = s
                    .source_observation(&id)?
                    .is_some_and(|(state, _)| state == "CONFIRMED");
                Ok((s.prepared_bytes(&id)?, confirmed))
            })
            .await?;
        let transaction = super::submission::decode(&bytes)?;
        if self
            .confirm_sdk_txid(operation, transaction.txid())
            .await?
            .is_some()
        {
            return Ok(true);
        }
        self.require_buried_expiry(u32::from(transaction.expiry_height()))
            .await?;
        if was_confirmed {
            let id = operation.to_owned();
            let revision = self.revision;
            self.store
                .call_retrying(move |s| s.resolve_expired(&id, revision))
                .await?;
        }
        Ok(false)
    }
}
