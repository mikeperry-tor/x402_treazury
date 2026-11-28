//! Explicit refusal of unsupported transparent-input shielding.
use super::*;
use crate::rotation::transaction::PreparedTransaction;

impl Treasury {
    /// Rebuild visibility from the existing persisted SDK snapshot. Network
    /// discovery remains owned by the ordinary consensus-paced scan scheduler.
    pub(crate) async fn observe_funding_refunds(
        &self,
        stop: &CancellationToken,
        include_passive: bool,
    ) -> Result<()> {
        let mut after = String::new();
        let mut busy = None;
        loop {
            if stop.is_cancelled() {
                return Ok(());
            }
            let cursor = after.clone();
            let configured = self.funding_groups.clone();
            let bootstrap = self.bootstrap_policy.clone();
            let page = self
                .store
                .call_retrying(move |s| {
                    s.refund_observation_page(
                        &cursor,
                        include_passive,
                        &configured,
                        bootstrap.as_ref(),
                    )
                })
                .await?;
            if page.is_empty() {
                return busy.map_or(Ok(()), Err);
            }
            for item in page {
                if stop.is_cancelled() {
                    return Ok(());
                }
                let operation = item.operation;
                after = operation.clone();
                if include_passive
                    && item.check_source
                    && self.reusable_sync_revision == Some(self.revision)
                    && let Err(error) = self.observe_expiry_source(&operation).await
                {
                    if crate::rotation::store::inventory::transient_read(&error) {
                        busy.get_or_insert(error);
                    } else if !error.is::<crate::rotation::transaction::RecoveryEvidenceError>() {
                        diagnostics::report_pending_source_failure(&error, Some(&operation));
                    }
                }
                if let Err(error) = self
                    .observe_funding_refund(item.job, operation.clone(), item.pool)
                    .await
                {
                    if crate::rotation::store::inventory::transient_read(&error) {
                        busy.get_or_insert(error);
                    } else {
                        diagnostics::report_pending_source_failure(&error, Some(&operation));
                    }
                    // A damaged original cannot suppress sibling observation.
                }
            }
        }
    }

    pub(super) async fn observe_funding_refund(
        &self,
        job: String,
        operation: String,
        wallet_name: String,
    ) -> Result<()> {
        let (id, original, revision) = (job.clone(), operation.clone(), self.revision);
        let Some(address) = self
            .store
            .call_retrying(move |s| s.funding_refund_receiver(&id, &original, revision))
            .await?
        else {
            return Ok(());
        };
        let client = self.client.as_ref().context("treasury unavailable")?;
        let confirmed_zatoshis = {
            let wallet = client.wallet().read().await;
            notes::native_receipt(&wallet, &address, revision)?.confirmed_zatoshis
        };
        let received = confirmed_zatoshis > 0;
        let original = operation.clone();
        let changed = self
            .store
            .call_retrying(move |s| s.observe_funding_refund(&job, &original, revision, received))
            .await?;
        if changed {
            if received {
                tracing::info!(wallet=%wallet_name, operation, snapshot_revision=revision, confirmed_zatoshis,
                    "Confirmed Ironwood funds observed at the saved refund receiver");
            } else {
                tracing::debug!(wallet=%wallet_name, operation, snapshot_revision=revision,
                    "No confirmed Ironwood receipt is visible at the saved refund receiver");
            }
        }
        Ok(())
    }

    /// Unsupported admission performs no wallet mutation, Store lookup or network I/O.
    pub async fn shield_refund(
        &mut self,
        _job: String,
        _stop: &CancellationToken,
    ) -> Result<PreparedTransaction> {
        anyhow::bail!("Transparent-input shielding is unsupported; treasury payments use Ironwood")
    }
}
