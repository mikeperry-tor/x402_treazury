//! Generic recovery of already accepted source bytes, with no new allocations.
use super::*;
use crate::rotation::transaction::{
    RecoveryEvidenceError, TransactionPresence, TransactionSubmission,
};

impl Treasury {
    pub(crate) fn configure_managed_source_maintenance(&mut self) {
        self.maintain_managed_sources = true;
    }

    /// Use a completed scan to maintain accepted work before proposal selection.
    pub(super) async fn maintain_pending_sources(
        &mut self,
        sender: &mut impl TransactionSubmission,
        stop: &CancellationToken,
    ) -> Result<()> {
        let mut after = None;
        let mut busy = None;
        let include_current_managed = self.maintain_managed_sources;
        loop {
            let cursor = after.clone();
            let page = self
                .store
                .call_retrying(move |s| {
                    s.pending_sources_for_maintenance(cursor.as_deref(), include_current_managed)
                })
                .await?;
            if page.is_empty() {
                break;
            }
            for (id, current_managed) in page {
                after = Some(id.clone());
                if stop.is_cancelled() {
                    return Ok(());
                }
                let result = if current_managed {
                    self.recover_expired_scanned(id.clone(), stop).await
                } else {
                    self.maintain_pending_source(id.clone(), sender, stop).await
                };
                if let Err(error) = result {
                    if !self.healthy {
                        return Err(error);
                    }
                    if crate::rotation::store::database_busy(&error) {
                        busy.get_or_insert(error);
                    } else if error.downcast_ref::<RecoveryEvidenceError>()
                        != Some(&RecoveryEvidenceError::ExpiryNotBuried)
                    {
                        diagnostics::report_pending_source_failure(&error, Some(&id));
                    }
                }
            }
        }
        busy.map_or(Ok(()), Err)
    }
    async fn maintain_pending_source(
        &mut self,
        id: String,
        sender: &mut impl TransactionSubmission,
        stop: &CancellationToken,
    ) -> Result<()> {
        if self.signed_source_work_fulfilled(&id).await? {
            return Ok(());
        }
        let presence = self
            .reconcile_for_observation(id.clone(), sender, stop)
            .await?;
        if matches!(
            presence,
            TransactionPresence::Absent | TransactionPresence::Unknown
        ) {
            let operation = id.clone();
            let (expiry, sync) = self
                .store
                .call(move |s| {
                    Ok((
                        s.signed_expiry_height(&operation)?,
                        s.treasury_sync_state()?.sync,
                    ))
                })
                .await?;
            if expiry > 0
                && sync
                    .and_then(|s| s.height.map(|h| (h, s.confirmations)))
                    .is_some_and(|(height, depth)| height >= u64::from(expiry) + u64::from(depth))
            {
                // A completed canonical SDK tip and authenticated buried
                // signed expiry close this work; lookup absence alone does not.
                self.recover_expired_scanned(id, stop).await?;
            }
        }
        Ok(())
    }
}
