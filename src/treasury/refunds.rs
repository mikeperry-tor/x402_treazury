//! Snapshot-backed refund observation.
use super::*;
use crate::rotation::store::{RefundProbe, RefundReceipt};
use crate::rotation::transaction::PreparedTransaction;

pub(crate) struct DirectRefundObservation {
    provider: serde_json::Value,
    revision: i64,
    pub(crate) evidence: serde_json::Value,
}

impl DirectRefundObservation {
    pub(crate) fn matches(
        &self,
        record: &crate::rotation::store::direct_swap::DirectOperation,
        revision: i64,
    ) -> bool {
        self.revision == revision
            && record
                .status
                .as_ref()
                .is_some_and(|status| status["provider"] == self.provider)
    }
}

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
                break;
            }
            for item in page {
                if stop.is_cancelled() {
                    return Ok(());
                }
                let operation = item.operation;
                after = operation.clone();
                let mut source_confirmed = false;
                if include_passive
                    && item.check_source
                    && self.reusable_sync_revision == Some(self.revision)
                {
                    match self.observe_expiry_source(&operation).await {
                        Ok(confirmed) => source_confirmed = confirmed,
                        Err(error) if crate::rotation::store::inventory::transient_read(&error) => {
                            busy.get_or_insert(error);
                        }
                        Err(error)
                            if !error
                                .is::<crate::rotation::transaction::RecoveryEvidenceError>() =>
                        {
                            diagnostics::report_pending_source_failure(&error, Some(&operation));
                        }
                        Err(_) => {}
                    }
                }
                match self
                    .observe_funding_refund(
                        item.job,
                        operation.clone(),
                        item.pool,
                        source_confirmed,
                    )
                    .await
                {
                    Err(error) if crate::rotation::store::inventory::transient_read(&error) => {
                        busy.get_or_insert(error);
                    }
                    Err(error) => {
                        diagnostics::report_pending_source_failure(&error, Some(&operation));
                    }
                    Ok(_) => {}
                }
            }
        }
        busy.map_or(Ok(()), Err)
    }

    pub(super) async fn observe_funding_refund(
        &self,
        job: String,
        operation: String,
        wallet_name: String,
        source_confirmed: bool,
    ) -> Result<Option<RefundReceipt>> {
        let (id, original, revision) = (job.clone(), operation.clone(), self.revision);
        let address = match self
            .store
            .call_retrying(move |s| s.refund_probe(&id, &original, revision, source_confirmed))
            .await?
        {
            RefundProbe::Observed(receipt) => return Ok(Some(receipt)),
            RefundProbe::Receiver(address) => address,
            RefundProbe::Unsupported => return Ok(None),
        };
        let receipt = self.refund_receipt(&address).await?;
        let confirmed_zatoshis = receipt.confirmed_zatoshis;
        let receipt = if confirmed_zatoshis > 0 {
            RefundReceipt::Confirmed
        } else if receipt.received_zatoshis > 0 {
            RefundReceipt::Confirming
        } else {
            RefundReceipt::Missing
        };
        let original = operation.clone();
        let changed = self
            .store
            .call_retrying(move |s| {
                s.record_funding_refund(&job, &original, revision, receipt, source_confirmed)
            })
            .await?;
        if changed {
            if receipt == RefundReceipt::Confirmed {
                tracing::info!(wallet=%wallet_name, operation, snapshot_revision=revision, confirmed_zatoshis,
                    "Confirmed Ironwood funds observed at the saved refund receiver");
            } else {
                tracing::debug!(wallet=%wallet_name, operation, snapshot_revision=revision,
                    "No confirmed Ironwood receipt is visible at the saved refund receiver");
            }
        }
        Ok(Some(receipt))
    }

    pub(super) async fn direct_refund_receipt(
        &self,
        owner: String,
        operation: String,
    ) -> Result<Option<DirectRefundObservation>> {
        use serde_json::json;

        ensure!(self.healthy, "treasury requires reopen");
        let (probe, saved) = self
            .store
            .call(move |s| {
                Ok((
                    s.direct_refund_probe(&owner, &operation)?,
                    s.treasury_sync_state()?,
                ))
            })
            .await?;
        let Some(probe) = probe else {
            return Ok(None);
        };
        let Some(scan) = saved.sync else {
            return Ok(None);
        };
        ensure!(
            saved.snapshot_revision == self.revision && scan.is_ready_at(self.revision),
            "treasury_snapshot_changed"
        );
        super::coverage::require_current_tip(&scan)?;
        let receipt = self.refund_receipt(&probe.address).await?;
        let confirmed = receipt.confirmed_zatoshis;
        let matching = probe.expected_zatoshis == Some(confirmed);
        Ok(Some(DirectRefundObservation {
            provider: probe.provider,
            revision: self.revision,
            evidence: json!({
                "status": if matching { "confirmed" } else { "unverified" },
                "expected_zatoshis": probe.expected_zatoshis,
                "confirmed_zatoshis": confirmed,
                "snapshot_revision": self.revision,
            }),
        }))
    }

    async fn refund_receipt(&self, address: &str) -> Result<notes::NativeReceipt> {
        let client = self.client.as_ref().context("treasury unavailable")?;
        let wallet = client.wallet().read().await;
        notes::native_receipt(&wallet, address, self.revision)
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
