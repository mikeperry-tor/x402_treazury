//! Snapshot-derived refund visibility; never a balance or spending ledger.
use super::*;
use crate::rotation::assignment::BootstrapPolicy;

pub(crate) struct RefundObservation {
    pub job: String,
    pub operation: String,
    pub pool: String,
    pool_id: String,
    archived: bool,
    pub check_source: bool,
}

impl Store {
    pub(crate) fn funding_refund_observed(&self, operation: &str) -> Result<bool> {
        let Some((observed_revision, true)) = self.refund_observations.get(operation) else {
            return Ok(false);
        };
        let revision: i64 = self
            .db
            .query_row("SELECT MAX(revision) FROM snapshots", [], |r| r.get(0))?;
        Ok(*observed_revision == revision)
    }

    /// Observe refunds from current and superseded attempts.
    #[cfg(test)]
    pub(crate) fn funding_refund_page(&self, after: &str) -> Result<Vec<(String, String, String)>> {
        Ok(self
            .refund_observation_page(after, true, &[], None)?
            .into_iter()
            .map(|item| (item.job, item.operation, item.pool))
            .collect())
    }

    pub(crate) fn refund_observation_page(
        &self,
        after: &str,
        include_passive: bool,
        configured: &[String],
        bootstrap: Option<&BootstrapPolicy>,
    ) -> Result<Vec<RefundObservation>> {
        #[cfg(test)]
        self.inventory_read_fault(inventory::Read::FundingRefundPage)?;
        let mut page = self.funding_refund_candidates(after, include_passive)?;
        if include_passive {
            for item in &mut page {
                item.check_source =
                    self.refund_source_check_enabled(item, configured, bootstrap)?;
            }
        }
        Ok(page)
    }

    fn funding_refund_candidates(
        &self,
        after: &str,
        include_passive: bool,
    ) -> Result<Vec<RefundObservation>> {
        Ok(self.db.prepare("WITH refunds AS (
                SELECT j.job_id,j.operation_id,0 AS archived,EXISTS(
                    SELECT 1 FROM outgoing x JOIN treasury_operations t ON t.id=x.id
                    JOIN funding_jobs f ON f.id=j.job_id
                    WHERE x.id=j.operation_id AND x.state='RESOLVED' AND t.submission='CONFIRMED'
                      AND f.state!='COMPLETE' AND f.readiness_requirement IS NULL
                ) AS check_source FROM funding_progress j
                WHERE j.operation_id>?1 AND j.quote IS NOT NULL
                  AND (EXISTS(SELECT 1 FROM outgoing x WHERE x.id=j.operation_id) OR EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=j.operation_id))
                  AND NOT(typeof(j.provider_success)='integer' AND j.provider_success!=0)
                  AND ((typeof(j.provider_failed)='integer' AND j.provider_failed!=0) OR (typeof(j.provider_refunded)='integer' AND j.provider_refunded!=0))
                UNION ALL
                SELECT r.job_id,r.operation_id,1,COALESCE(source.submission='CONFIRMED',0) FROM funding_recovery r
                JOIN funding_progress j ON j.job_id=r.job_id
                JOIN funding_jobs f ON f.id=j.job_id
                JOIN outgoing x ON x.id=r.operation_id
                LEFT JOIN treasury_operations source ON source.id=x.id
                LEFT JOIN treasury_operations replacement ON replacement.id=j.operation_id
                LEFT JOIN outgoing pending ON pending.id=j.operation_id
                WHERE r.operation_id>?1 AND r.operation_id!=j.operation_id AND r.quote IS NOT NULL
                  AND ((typeof(r.provider_failed)='integer' AND r.provider_failed!=0) OR (typeof(r.provider_refunded)='integer' AND r.provider_refunded!=0))
                  AND NOT(typeof(r.provider_success)='integer' AND r.provider_success!=0)
                  AND ((?3 AND (EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=x.id)
                      OR EXISTS(SELECT 1 FROM source_disposition_history h WHERE h.id=x.id AND h.submission='EXPIRED')))
                      OR (
                        x.state='RESOLVED' AND source.submission='CONFIRMED'
                        AND f.state!='COMPLETE' AND f.readiness_requirement IS NULL
                        AND NOT EXISTS(SELECT 1 FROM funding_progress s WHERE s.job_id=f.id AND s.quote IS NOT NULL
                            AND typeof(s.provider_success)='integer' AND s.provider_success!=0)
                        AND NOT EXISTS(SELECT 1 FROM funding_recovery s WHERE s.job_id=f.id AND s.quote IS NOT NULL
                            AND typeof(s.provider_success)='integer' AND s.provider_success!=0)
                        AND ((replacement.id IS NULL AND pending.id IS NULL)
                             OR (pending.state='PREPARED' AND replacement.submission='PREPARED'
                                 AND typeof(replacement.attempts)='integer' AND replacement.attempts=0))
                  ))
            )
            SELECT r.job_id,r.operation_id,p.name,p.id,r.archived,r.check_source FROM refunds r
            JOIN funding_jobs f ON f.id=r.job_id JOIN pools p ON p.id=f.pool_id
            WHERE ?3 OR NOT EXISTS (
                SELECT 1 FROM expired_operations e JOIN outgoing x ON x.id=e.id
                WHERE e.id=r.operation_id AND x.state='RESOLVED'
                  AND NOT EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=e.id AND t.submission='CONFIRMED')
            )
            ORDER BY r.operation_id LIMIT ?2")?
            .query_map(params![after, history::PAGE_SIZE as i64, include_passive], |r| {
                Ok(RefundObservation {
                    job: r.get(0)?,
                    operation: r.get(1)?,
                    pool: r.get(2)?,
                    pool_id: r.get(3)?,
                    archived: r.get(4)?,
                    check_source: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn refund_source_check_enabled(
        &self,
        item: &RefundObservation,
        configured: &[String],
        bootstrap: Option<&BootstrapPolicy>,
    ) -> Result<bool> {
        if !item.check_source {
            return Ok(false);
        }
        if !item.archived {
            return capacity::funding_claim_present(&self.db, &item.job);
        }
        if self.funding_restriction != super::super::restriction::FundingRestriction::Ordinary
            || !configured.contains(&item.pool)
        {
            return Ok(false);
        }
        let deferred = bootstrap.is_some_and(|policy| policy.deferred_groups.contains(&item.pool));
        Ok((!deferred || self.bootstrap_funding_active(&item.pool_id)?)
            && capacity::funding_claim_present(&self.db, &item.job)?)
    }

    pub(crate) fn funding_refund_scan_pools(
        &self,
        configured: &[String],
        bootstrap: Option<&BootstrapPolicy>,
    ) -> Result<std::collections::BTreeSet<String>> {
        let mut after = String::new();
        let mut pools = std::collections::BTreeSet::new();
        let revision: i64 = self
            .db
            .query_row("SELECT MAX(revision) FROM snapshots", [], |r| r.get(0))?;
        loop {
            // An expired deposit can be observed from other scans without
            // keeping the treasury awake solely to look for its refund.
            let page = self.funding_refund_candidates(&after, false)?;
            if page.is_empty() {
                return Ok(pools);
            }
            for item in page {
                if (!item.archived
                    || self.refund_source_check_enabled(&item, configured, bootstrap)?)
                    && match self.refund_observations.get(&item.operation) {
                        Some((seen, received)) if *seen == revision => !received,
                        _ => match self.saved_funding_refund_address(&item.job, &item.operation) {
                            Ok(address) => address.is_some(),
                            Err(error) if database_busy(&error) => return Err(error),
                            Err(_) => false,
                        },
                    }
                {
                    pools.insert(item.pool);
                }
                after = item.operation;
            }
        }
    }

    pub(crate) fn funding_refund_receiver(
        &self,
        job: &str,
        operation: &str,
        revision: i64,
    ) -> Result<Option<String>> {
        if self
            .refund_observations
            .get(operation)
            .is_some_and(|(seen, _)| *seen == revision)
        {
            return Ok(None);
        }
        self.saved_funding_refund_address(job, operation)
    }

    fn saved_funding_refund_address(&self, job: &str, operation: &str) -> Result<Option<String>> {
        let (quote, _) = self.funding_status_request(job, operation)?;
        let quote: super::super::near::Quote = serde_json::from_slice(&quote)?;
        let address = quote.request["refundTo"]
            .as_str()
            .context("saved refund receiver missing")?;
        if super::super::near::require_shielded_refund(&self.network().chain(), address).is_err() {
            return Ok(None);
        }
        Ok(Some(address.to_owned()))
    }

    /// Called only by the SDK owner after inspecting the persisted snapshot.
    pub(crate) fn observe_funding_refund(
        &mut self,
        job: &str,
        operation: &str,
        revision: i64,
        received: bool,
    ) -> Result<bool> {
        let current: bool = self.db.query_row(
            "SELECT (SELECT MAX(revision) FROM snapshots)=?3 AND (
                EXISTS(SELECT 1 FROM funding_progress WHERE job_id=?1 AND operation_id=?2)
                OR EXISTS(SELECT 1 FROM funding_recovery r WHERE r.job_id=?1 AND r.operation_id=?2
                    AND ((typeof(r.provider_failed)='integer' AND r.provider_failed!=0) OR (typeof(r.provider_refunded)='integer' AND r.provider_refunded!=0))
                    AND NOT(typeof(r.provider_success)='integer' AND r.provider_success!=0)
                    AND (EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=r.operation_id)
                         OR EXISTS(SELECT 1 FROM outgoing x JOIN treasury_operations t ON t.id=x.id
                                   WHERE x.id=r.operation_id AND x.state='RESOLVED' AND t.submission='CONFIRMED')
                         OR EXISTS(SELECT 1 FROM source_disposition_history h WHERE h.id=r.operation_id AND h.submission='EXPIRED')))
            )",
            params![job, operation, revision],
            |row| row.get(0),
        )?;
        if !current {
            return Ok(false);
        }
        let changed = self
            .refund_observations
            .get(operation)
            .is_none_or(|(_, previous)| *previous != received);
        self.refund_observations
            .insert(operation.to_owned(), (revision, received));
        Ok(changed)
    }
}
