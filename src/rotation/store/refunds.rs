//! Snapshot-derived refund visibility; never a balance or spending ledger.
use super::*;
use crate::rotation::assignment::BootstrapPolicy;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefundReceipt {
    Missing,
    Confirming,
    Confirmed,
}

pub(super) struct RefundSnapshot {
    pub revision: i64,
    pub receipt: RefundReceipt,
    pub source_confirmed: bool,
}

pub(crate) enum RefundProbe {
    Observed(RefundReceipt),
    Receiver(String),
    Unsupported,
}

pub(crate) struct RefundObservation {
    pub job: String,
    pub operation: String,
    pub pool: String,
    pool_id: String,
    pub archived: bool,
    pub released: bool,
    pub check_source: bool,
}

impl Store {
    pub(crate) fn funding_refund_observed(&self, operation: &str) -> Result<bool> {
        let Some(observation) = self
            .refund_observations
            .get(operation)
            .filter(|seen| seen.receipt == RefundReceipt::Confirmed)
        else {
            return Ok(false);
        };
        let revision: i64 = self
            .db
            .query_row("SELECT MAX(revision) FROM snapshots", [], |r| r.get(0))?;
        Ok(observation.revision == revision)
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
        let mut cursor = after.to_owned();
        loop {
            let page: Vec<RefundObservation> = self.db.prepare("WITH refunds AS (
                SELECT j.job_id,j.operation_id,0 AS archived,m.job_id IS NOT NULL AS released,EXISTS(
                    SELECT 1 FROM outgoing x JOIN treasury_operations t ON t.id=x.id
                    JOIN funding_jobs f ON f.id=j.job_id
                    WHERE x.id=j.operation_id AND x.state='RESOLVED' AND t.submission='CONFIRMED'
                      AND f.state!='COMPLETE' AND f.readiness_requirement IS NULL
                ) AS check_source FROM funding_progress j
                LEFT JOIN reserve_releases m ON m.job_id=j.job_id
                LEFT JOIN funding_recovery archived_copy ON archived_copy.job_id=j.job_id
                    AND archived_copy.operation_id=j.operation_id
                WHERE j.operation_id>?1 AND (j.quote IS NOT NULL OR archived_copy.quote IS NOT NULL)
                  AND (EXISTS(SELECT 1 FROM outgoing x WHERE x.id=j.operation_id) OR EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=j.operation_id))
                  AND (CASE WHEN m.job_id IS NOT NULL THEN ?3 ELSE
                    ((typeof(j.provider_failed)='integer' AND j.provider_failed!=0)
                        OR (typeof(j.provider_refunded)='integer' AND j.provider_refunded!=0)
                        OR (typeof(archived_copy.provider_failed)='integer' AND archived_copy.provider_failed!=0)
                        OR (typeof(archived_copy.provider_refunded)='integer' AND archived_copy.provider_refunded!=0)) END)
                UNION ALL
                SELECT r.job_id,r.operation_id,1,m.job_id IS NOT NULL,COALESCE(source.submission='CONFIRMED',0)
                FROM funding_recovery r
                LEFT JOIN funding_progress j ON j.job_id=r.job_id
                LEFT JOIN reserve_releases m ON m.job_id=r.job_id
                JOIN funding_jobs f ON f.id=r.job_id
                JOIN outgoing x ON x.id=r.operation_id
                LEFT JOIN treasury_operations source ON source.id=x.id
                LEFT JOIN treasury_operations replacement ON replacement.id=j.operation_id
                LEFT JOIN outgoing pending ON pending.id=j.operation_id
                WHERE r.operation_id>?1 AND r.operation_id IS NOT j.operation_id AND r.quote IS NOT NULL
                  AND ((m.job_id IS NOT NULL AND ?3) OR (m.job_id IS NULL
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
                  ))))
            )
            SELECT r.job_id,r.operation_id,p.name,p.id,r.archived,r.released,r.check_source FROM refunds r
            JOIN funding_jobs f ON f.id=r.job_id JOIN pools p ON p.id=f.pool_id
            WHERE ?3 OR NOT EXISTS (
                SELECT 1 FROM expired_operations e JOIN outgoing x ON x.id=e.id
                WHERE e.id=r.operation_id AND x.state='RESOLVED'
                  AND NOT EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=e.id AND t.submission='CONFIRMED')
            )
            ORDER BY r.operation_id LIMIT ?2")?
            .query_map(params![cursor, history::PAGE_SIZE as i64, include_passive], |r| {
                Ok(RefundObservation {
                    job: r.get(0)?,
                    operation: r.get(1)?,
                    pool: r.get(2)?,
                    pool_id: r.get(3)?,
                    archived: r.get(4)?,
                    released: r.get(5)?,
                    check_source: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
            let Some(last) = page.last() else {
                return Ok(Vec::new());
            };
            cursor.clone_from(&last.operation);
            let mut authenticated = Vec::new();
            for item in page {
                if item.released && include_passive {
                    authenticated.push(item);
                    continue;
                }
                match self.funding_attempt_facts(&item.job, &item.operation) {
                    Ok(facts)
                        if !facts.provider_success
                            && (facts.provider_failed || facts.provider_refunded) =>
                    {
                        authenticated.push(item)
                    }
                    Ok(_) => {}
                    Err(error) if error.is::<funding::FundingAttemptEvidenceError>() => {}
                    Err(error) => return Err(error),
                }
            }
            if !authenticated.is_empty() {
                return Ok(authenticated);
            }
        }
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
        if item.released {
            return Ok(true);
        }
        if !item.archived {
            return capacity::funding_claim_present(&self.db, &item.job);
        }
        if self.funding_restriction != super::super::restriction::FundingRestriction::Ordinary {
            return Ok(false);
        }
        Ok(
            self.group_funding_active(configured, bootstrap, &item.pool_id, &item.pool)?
                && capacity::funding_claim_present(&self.db, &item.job)?,
        )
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
            // Expired deposits and manually released reserves retain their
            // receivers for scans requested by other work.
            let page = self.funding_refund_candidates(&after, false)?;
            if page.is_empty() {
                return Ok(pools);
            }
            for item in page {
                if (!item.archived
                    || self.refund_source_check_enabled(&item, configured, bootstrap)?)
                    && match self.refund_observations.get(&item.operation) {
                        Some(seen) if seen.revision == revision => {
                            seen.receipt != RefundReceipt::Confirmed
                        }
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

    #[cfg(test)]
    pub(crate) fn funding_refund_receiver(
        &self,
        job: &str,
        operation: &str,
        revision: i64,
    ) -> Result<Option<String>> {
        if self
            .refund_observations
            .get(operation)
            .is_some_and(|seen| seen.revision == revision)
        {
            return Ok(None);
        }
        self.saved_funding_refund_address(job, operation)
    }

    pub(crate) fn refund_probe(
        &mut self,
        job: &str,
        operation: &str,
        revision: i64,
        source_confirmed: bool,
    ) -> Result<RefundProbe> {
        if let Some(seen) = self
            .refund_observations
            .get_mut(operation)
            .filter(|seen| seen.revision == revision)
        {
            seen.source_confirmed |= source_confirmed;
            return Ok(RefundProbe::Observed(seen.receipt));
        }
        Ok(self
            .saved_funding_refund_address(job, operation)?
            .map_or(RefundProbe::Unsupported, RefundProbe::Receiver))
    }

    pub(crate) fn saved_funding_refund_address(
        &self,
        job: &str,
        operation: &str,
    ) -> Result<Option<String>> {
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

    #[cfg(test)]
    pub(crate) fn observe_funding_refund(
        &mut self,
        job: &str,
        operation: &str,
        revision: i64,
        received: bool,
    ) -> Result<bool> {
        let receipt = if received {
            RefundReceipt::Confirmed
        } else {
            RefundReceipt::Missing
        };
        self.record_funding_refund(job, operation, revision, receipt, false)
    }

    /// Called only by the SDK owner after inspecting the persisted snapshot.
    pub(crate) fn record_funding_refund(
        &mut self,
        job: &str,
        operation: &str,
        revision: i64,
        receipt: RefundReceipt,
        source_confirmed: bool,
    ) -> Result<bool> {
        let current: bool = self.db.query_row(
            "SELECT (SELECT MAX(revision) FROM snapshots)=?3 AND (
                EXISTS(SELECT 1 FROM funding_progress WHERE job_id=?1 AND operation_id=?2)
                OR EXISTS(SELECT 1 FROM funding_recovery r WHERE r.job_id=?1 AND r.operation_id=?2
                    AND ((EXISTS(SELECT 1 FROM reserve_releases m WHERE m.job_id=r.job_id)
                        AND EXISTS(SELECT 1 FROM outgoing x WHERE x.id=r.operation_id))
                    OR (((typeof(r.provider_failed)='integer' AND r.provider_failed!=0) OR (typeof(r.provider_refunded)='integer' AND r.provider_refunded!=0))
                    AND NOT(typeof(r.provider_success)='integer' AND r.provider_success!=0)
                    AND (EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=r.operation_id)
                         OR EXISTS(SELECT 1 FROM outgoing x JOIN treasury_operations t ON t.id=x.id
                                   WHERE x.id=r.operation_id AND x.state='RESOLVED' AND t.submission='CONFIRMED')
                         OR EXISTS(SELECT 1 FROM source_disposition_history h WHERE h.id=r.operation_id AND h.submission='EXPIRED')))))
            )",
            params![job, operation, revision],
            |row| row.get(0),
        )?;
        if !current {
            return Ok(false);
        }
        let previous = self.refund_observations.get(operation);
        let changed = previous.is_none_or(|seen| seen.receipt != receipt);
        let new_confirmed_receipt = receipt == RefundReceipt::Confirmed
            && previous.is_none_or(|seen| seen.revision != revision || seen.receipt != receipt);
        let source_confirmed = source_confirmed
            || previous.is_some_and(|seen| seen.revision == revision && seen.source_confirmed);
        self.refund_observations.insert(
            operation.to_owned(),
            RefundSnapshot {
                revision,
                receipt,
                source_confirmed,
            },
        );
        if changed {
            self.treasury_changes.notify_one();
        }
        if new_confirmed_receipt {
            self.funding_changes.notify_one();
        }
        Ok(changed)
    }
}
