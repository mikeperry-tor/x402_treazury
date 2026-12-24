//! Indexed funding inventory and reporting; runtime due times own scheduling.
use super::funding::{FundingFacts, FundingJob};
use super::*;

pub(crate) const PAGE_SIZE: usize = 64;

pub(super) fn facts_layout_installed(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                       WHERE type='view' AND name='funding_delivery_candidates')",
        [],
        |row| row.get::<_, bool>(0),
    )?)
}

/// Replace the scheduling view once on schema-23 write-open.
pub(super) fn initialize(db: &Connection) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS operation_pending_preparation
         ON operation_network(operation_id) WHERE preparation IS NOT NULL;",
    )?;
    if facts_layout_installed(&tx)? {
        tx.commit()?;
        return Ok(());
    }
    tx.execute_batch(
        "UPDATE funding_jobs SET completion_outcome='LEGACY_UNCREDITED'
         WHERE state='COMPLETE' AND readiness_requirement IS NULL AND completion_outcome IS NULL;
         DROP VIEW IF EXISTS funding_completed_credit_due;
         DROP INDEX IF EXISTS funding_complete_uncredited;
         DROP INDEX IF EXISTS funding_complete_uncredited_by_id;
         CREATE INDEX funding_uncredited_jobs ON funding_jobs(id)
         WHERE readiness_requirement IS NULL;
         CREATE INDEX funding_uncredited_pool ON funding_jobs(pool_id,id)
         WHERE readiness_requirement IS NULL;
         CREATE INDEX funding_pending_completion ON funding_jobs(id)
         WHERE readiness_requirement IS NOT NULL AND completion_outcome IS NULL;
         CREATE VIEW funding_delivery_candidates AS
         SELECT f.id,f.wallet_id,f.pool_id,f.rowid AS sequence
         FROM funding_jobs f
         WHERE f.readiness_requirement IS NULL AND (
             EXISTS(SELECT 1 FROM funding_progress j WHERE j.job_id=f.id AND j.quote IS NOT NULL
                 AND typeof(j.provider_success)='integer' AND j.provider_success!=0)
             OR EXISTS(SELECT 1 FROM funding_progress j
                 JOIN reserve_releases m ON m.job_id=j.job_id
                 JOIN treasury_operations t ON t.id=j.operation_id
                 WHERE j.job_id=f.id AND (t.submission='CONFIRMED' OR t.attempts>0))
             OR EXISTS(SELECT 1 FROM funding_recovery r WHERE r.job_id=f.id AND r.quote IS NOT NULL
                 AND typeof(r.provider_success)='integer' AND r.provider_success!=0)
             OR EXISTS(SELECT 1 FROM funding_recovery r
                 JOIN treasury_operations t ON t.id=r.operation_id
                 WHERE r.job_id=f.id AND r.quote IS NOT NULL
                   AND (t.submission='CONFIRMED'
                        OR (t.attempts>0 AND EXISTS(SELECT 1 FROM outgoing x
                                                    WHERE x.id=t.id AND x.state='PREPARED'))))
         );",
    )?;
    tx.commit()?;
    Ok(())
}

/// Convert a fixture to the original schema-23 scheduling layout. Tests then
/// exercise the same migration as the production Store write-open.
#[cfg(test)]
pub(crate) fn restore_legacy_fixture_layout(db: &Connection) -> Result<()> {
    db.execute_batch(
        "DROP VIEW funding_delivery_candidates;
         DROP INDEX funding_uncredited_jobs;
         DROP INDEX funding_uncredited_pool;
         DROP INDEX funding_pending_completion;
         CREATE INDEX IF NOT EXISTS funding_unfinished_jobs ON funding_jobs(id) WHERE state!='COMPLETE';
         CREATE INDEX funding_complete_uncredited ON funding_jobs(pool_id,id)
         WHERE state='COMPLETE' AND readiness_requirement IS NULL;
         CREATE INDEX funding_complete_uncredited_by_id ON funding_jobs(id)
         WHERE state='COMPLETE' AND readiness_requirement IS NULL;
         CREATE VIEW funding_completed_credit_due AS
         SELECT id,wallet_id,pool_id,rowid AS sequence
         FROM funding_jobs WHERE state='COMPLETE' AND readiness_requirement IS NULL;",
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn migrate_legacy_fixture(db: &Connection) -> Result<()> {
    restore_legacy_fixture_layout(db)?;
    initialize(db)
}

/// One scheduling snapshot, captured entirely by the serialized store owner.
/// It is not authority for later work: operation-bound commits still revalidate.
pub(crate) struct FundingWork {
    pub job: FundingJob,
    pub facts: FundingFacts,
}

/// Created only by specific payload decoders, never by SQL execution/stepping.
#[derive(Debug)]
pub(super) struct FundingDecodeFailure;
impl std::fmt::Display for FundingDecodeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("funding_payload_decode_failed")
    }
}
impl std::error::Error for FundingDecodeFailure {}

pub(crate) fn is_local_funding_error(error: &anyhow::Error) -> bool {
    error.is::<FundingDecodeFailure>()
        || error.is::<super::funding::FundingAttemptEvidenceError>()
        || matches!(
            error.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::InvalidColumnType(_, column, _)) if column == "target"
        )
}
#[derive(Debug, Clone)]
pub(crate) struct MalformedFunding {
    pub id: String,
    pub operation: String,
}
impl std::fmt::Display for MalformedFunding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("malformed_funding_inventory")
    }
}
impl std::error::Error for MalformedFunding {}
pub(crate) type FundingEntry = (String, std::result::Result<FundingWork, MalformedFunding>);
#[derive(Clone)]
pub(crate) struct FundingStatusRequest {
    pub id: String,
    pub operation_id: String,
    pub pool_name: String,
    pub wallet_id: String,
}

pub(crate) type FundingStatusEntry = (
    (String, String),
    std::result::Result<Option<FundingStatusRequest>, MalformedFunding>,
);

// SQLite sorts TEXT by its raw bytes with the BINARY collation. Keep readable
// IDs as cursors and escape invalid UTF-8 and IDs that start with the escape.
// Offline recovery reports non-TEXT job keys by rowid.
fn funding_job_cursor(raw: &[u8], decoded: Option<&str>) -> String {
    match decoded {
        Some(id) if !id.starts_with('\0') => id.to_owned(),
        _ => format!("\0{}", alloy_primitives::hex::encode(raw)),
    }
}

fn funding_cursor_bytes(cursor: &str) -> Result<std::borrow::Cow<'_, [u8]>> {
    Ok(match cursor.strip_prefix('\0') {
        Some(encoded) => alloy_primitives::hex::decode(encoded)?.into(),
        None => cursor.as_bytes().into(),
    })
}

pub(crate) fn funding_cursor_reached(cursor: &str, id: &str) -> Result<bool> {
    Ok(funding_cursor_bytes(cursor)?.as_ref() >= id.as_bytes())
}

fn unreadable_funding_job(rowid: i64) -> MalformedFunding {
    MalformedFunding {
        id: format!("database row {rowid}"),
        operation: String::new(),
    }
}

#[cfg(test)]
#[path = "scheduling_tests.rs"]
mod inventory_tests;

impl Store {
    pub(crate) fn funding_recovery_ids(&self) -> Result<Vec<std::result::Result<String, i64>>> {
        Ok(self
            .db
            .prepare("SELECT rowid,id FROM funding_jobs ORDER BY rowid")?
            .query_map([], |row| {
                let id = match row.get_ref(1)?.as_str() {
                    Ok(id) => Ok(id.to_owned()),
                    Err(_) => Err(row.get(0)?),
                };
                Ok(id)
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Rows are never deleted. Capture committed insertion order independently
    /// from the indexed ID cursor so later UUIDs cannot join this pass.
    pub(crate) fn funding_work_boundary(&self) -> Result<i64> {
        #[cfg(test)]
        self.inventory_read_fault(super::inventory::Read::FundingBoundary)?;
        Ok(self
            .db
            .query_row("SELECT COALESCE(MAX(rowid),0) FROM funding_jobs", [], |r| {
                r.get(0)
            })?)
    }

    pub(crate) fn pending_preparation_checks(
        &self,
    ) -> Result<std::collections::BTreeMap<String, (String, String)>> {
        let mut query = self.db.prepare(
            "SELECT f.id, f.wallet_id, j.operation_id FROM reserve_claims c
             JOIN funding_jobs f ON f.pool_id=c.pool_id AND f.wallet_id=c.wallet_id
               AND f.allocation_kind=c.slot AND f.claim_generation=c.generation
             JOIN funding_progress j ON j.job_id=f.id
             WHERE f.readiness_requirement IS NULL AND j.quote IS NOT NULL AND typeof(j.operation_id)='text'
               AND NOT EXISTS(SELECT 1 FROM outgoing x WHERE x.id=j.operation_id)
               AND NOT EXISTS(SELECT 1 FROM operation_network n
                              WHERE n.operation_id=j.operation_id AND n.preparation IS NOT NULL)",
        )?;
        Ok(query
            .query_map([], |row| {
                let id = row.get_ref(0)?.as_str().ok();
                let wallet = row.get_ref(1)?.as_str().ok();
                let operation = row.get_ref(2)?.as_str().ok();
                Ok(id
                    .zip(wallet)
                    .zip(operation)
                    .map(|((id, wallet), operation)| {
                        (id.to_owned(), (wallet.to_owned(), operation.to_owned()))
                    }))
            })?
            .filter_map(|row| row.transpose())
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn funding_work_page(&self, after: &str, through: i64) -> Result<Vec<FundingEntry>> {
        #[cfg(test)]
        self.inventory_read_fault(super::inventory::Read::FundingPage)?;
        let after = funding_cursor_bytes(after)?;
        // Walk each job range once and start the source joins from their small
        // pending indexes. Starting them from jobs scans the remaining suffix
        // whenever the page merge waits for its next pending source.
        let ids = self.db.prepare("SELECT f.id,f.rowid FROM funding_jobs f INDEXED BY funding_uncredited_jobs
            LEFT JOIN wallets w ON w.id=f.wallet_id
            WHERE f.readiness_requirement IS NULL AND typeof(f.id)='text'
              AND f.id>CAST(?1 AS TEXT) AND f.rowid<=?2
              AND ((w.role='ALLOCATED' AND f.completion_outcome IS NULL
                    AND EXISTS(SELECT 1 FROM reserve_claims c WHERE c.pool_id=f.pool_id
                               AND c.slot=f.allocation_kind AND c.generation=f.claim_generation
                               AND c.wallet_id=f.wallet_id))
                   OR EXISTS(SELECT 1 FROM funding_delivery_candidates d WHERE d.id=f.id))
            UNION SELECT f.id,f.rowid FROM funding_jobs f INDEXED BY funding_pending_completion
            WHERE f.readiness_requirement IS NOT NULL AND f.completion_outcome IS NULL
              AND typeof(f.id)='text' AND f.id>CAST(?1 AS TEXT) AND f.rowid<=?2
            UNION SELECT f.id,f.rowid FROM outgoing x INDEXED BY outgoing_pending
            CROSS JOIN funding_progress j ON j.operation_id=x.id CROSS JOIN funding_jobs f ON f.id=j.job_id
            WHERE x.state='PREPARED' AND typeof(f.id)='text' AND f.id>CAST(?1 AS TEXT) AND f.rowid<=?2
            UNION SELECT f.id,f.rowid FROM operation_network n INDEXED BY operation_pending_preparation
            CROSS JOIN funding_progress j ON j.operation_id=n.operation_id CROSS JOIN funding_jobs f ON f.id=j.job_id
            WHERE n.preparation IS NOT NULL AND typeof(f.id)='text' AND f.id>CAST(?1 AS TEXT) AND f.rowid<=?2
              AND NOT EXISTS(SELECT 1 FROM funding_quote_refreshes q WHERE q.operation_id=n.operation_id)
            ORDER BY id LIMIT ?3")?
            .query_map(params![after.as_ref(),through,PAGE_SIZE as i64], |r| {
                let raw = r.get_ref(0)?.as_bytes().map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
                })?;
                Ok((raw.to_vec(), r.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut jobs = Vec::with_capacity(ids.len());
        for (raw, rowid) in ids {
            let id = std::str::from_utf8(&raw).ok();
            let cursor = funding_job_cursor(&raw, id);
            let Some(id) = id else {
                jobs.push((cursor, Err(unreadable_funding_job(rowid))));
                continue;
            };
            let result = (|| {
                let job = self.funding_job(id)?.context(FundingDecodeFailure)?;
                let facts = self.funding_work_facts(id, &job.operation_id)?;
                Ok(FundingWork { job, facts })
            })();
            let payload = match result {
                Ok(work) => Ok(work),
                Err(error) => Err(self.scope_funding_decode_failure(id, error)?),
            };
            jobs.push((cursor, payload));
        }
        Ok(jobs)
    }

    /// Exact unsettled requests retain their own Status lane across source-ID
    /// replacement and completed local funding jobs. Current copies win duplicates.
    pub(crate) fn funding_status_page(
        &self,
        after: &(String, String),
        through: i64,
    ) -> Result<Vec<FundingStatusEntry>> {
        #[cfg(test)]
        self.inventory_read_fault(super::inventory::Read::FundingPage)?;
        let after_job = funding_cursor_bytes(&after.0)?;
        // The cursor preserves raw text bytes even when a request cannot decode.
        let mut query=self.db.prepare("WITH requests AS (
            SELECT j.job_id,j.operation_id FROM funding_progress j
            WHERE (j.quote IS NOT NULL AND NOT(typeof(j.provider_success)='integer' AND j.provider_success!=0))
               OR EXISTS(SELECT 1 FROM funding_recovery r WHERE r.job_id=j.job_id AND r.operation_id=j.operation_id AND r.quote IS NOT NULL)
            UNION ALL SELECT r.job_id,r.operation_id FROM funding_recovery r WHERE r.quote IS NOT NULL AND (EXISTS(SELECT 1 FROM outgoing x WHERE x.id=r.operation_id) OR EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=r.operation_id)) AND NOT(typeof(r.provider_success)='integer' AND r.provider_success!=0) AND (NOT(typeof(r.provider_failed)='integer' AND r.provider_failed!=0) OR EXISTS(
             SELECT 1 FROM treasury_operations t
             WHERE t.id=r.operation_id AND t.submission='CONFIRMED'
               AND (EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=t.id)
                    OR EXISTS(SELECT 1 FROM source_disposition_history h
                              WHERE h.id=t.id AND h.submission='EXPIRED'))))
             AND NOT(typeof(r.provider_refunded)='integer' AND r.provider_refunded!=0)
             AND NOT EXISTS(SELECT 1 FROM funding_progress j WHERE j.job_id=r.job_id AND j.operation_id=r.operation_id))
            SELECT CAST(x.job_id AS BLOB),hex(x.operation_id),x.operation_id,f.rowid
            FROM requests x JOIN funding_jobs f ON f.id=x.job_id
            WHERE typeof(x.job_id)='text' AND typeof(x.operation_id)='text' AND f.rowid<=?3
              AND (x.job_id>CAST(?1 AS TEXT) OR (x.job_id=CAST(?1 AS TEXT) AND x.operation_id COLLATE BINARY>CAST(unhex(?2) AS TEXT)))
            ORDER BY x.job_id COLLATE BINARY,x.operation_id COLLATE BINARY LIMIT ?4")?;
        let ids = query
            .query_map(
                params![after_job.as_ref(), after.1, through, PAGE_SIZE as i64],
                |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get_ref(2)?.as_str().ok().map(str::to_owned),
                        r.get::<_, i64>(3)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut page = Vec::with_capacity(ids.len());
        for (raw_job, operation_cursor, decoded, rowid) in ids {
            let id = std::str::from_utf8(&raw_job).ok();
            let cursor = (funding_job_cursor(&raw_job, id), operation_cursor);
            let Some(id) = id else {
                page.push((cursor, Err(unreadable_funding_job(rowid))));
                continue;
            };
            let result = (|| -> Result<Option<FundingStatusRequest>> {
                let operation = decoded.as_ref().context(FundingDecodeFailure)?;
                // Status is an observational adapter. Mutable display phase and
                // health cannot veto an exact accepted request's outcome.
                let request = self.db.query_row(
                    "SELECT p.name,f.wallet_id,p.id FROM funding_jobs f JOIN pools p ON p.id=f.pool_id
                     JOIN wallets w ON w.id=f.wallet_id AND w.pool_id=f.pool_id WHERE f.id=?1",
                    [id],
                    |row| {
                        let pool = row.get_ref(0)?.as_str().or(row.get_ref(2)?.as_str()).ok();
                        let wallet = row.get_ref(1)?.as_str().ok();
                        Ok(pool.zip(wallet).map(|(pool, wallet)| FundingStatusRequest {
                            id: id.to_owned(),
                            pool_name: pool.to_owned(),
                            wallet_id: wallet.to_owned(),
                            operation_id: operation.clone(),
                        }))
                    },
                ).optional()?.flatten().context(FundingDecodeFailure)?;
                if !self.funding_status_needed(id, operation)? {
                    return Ok(None);
                }
                Ok(Some(request))
            })();
            let result = match result {
                Ok(job) => Ok(job),
                Err(error) if is_local_funding_error(&error) => Err(MalformedFunding {
                    id: id.to_owned(),
                    operation: decoded.unwrap_or_default(),
                }),
                Err(error) => return Err(error),
            };
            page.push((cursor, result));
        }
        Ok(page)
    }

    /// A completion belongs to its captured operation even if inventory has
    /// rolled over since publication failed. Never relabel its diagnostic.
    pub(crate) fn scope_funding_completion_failure(
        &self,
        id: &str,
        expected: &str,
        error: anyhow::Error,
    ) -> Result<Option<MalformedFunding>> {
        let fault = self.scope_funding_decode_failure(id, error)?;
        Ok((fault.operation == expected).then_some(fault))
    }

    /// Scope typed evidence failures to the captured job. No diagnosis from
    /// this observational read can repair, release, or replace source work.
    pub(crate) fn scope_funding_decode_failure(
        &self,
        id: &str,
        error: anyhow::Error,
    ) -> Result<MalformedFunding> {
        if !is_local_funding_error(&error) {
            return Err(error);
        }
        let operation = self.funding_current_operation(id)?.unwrap_or_default();
        Ok(MalformedFunding {
            id: id.to_owned(),
            operation,
        })
    }

    /// This is a source-owner decision about retained signed bytes, not an
    /// observation-health callback. Record the diagnostic for the expired quote window.
    pub(crate) fn mark_prepared_quote_window_exhausted(
        &mut self,
        job: &str,
        operation: &str,
        instant: u64,
        diagnostic: &str,
    ) -> Result<bool> {
        if self.operation(operation)?.attempts != 0 {
            return Ok(false);
        }
        let quote = self
            .managed_source_quote(operation)?
            .context("prepared funding quote missing")?;
        if quote.deadline > instant {
            return Ok(false);
        }
        let changed = self.db.execute("UPDATE funding_progress SET last_error=?3 WHERE job_id=?1 AND operation_id=?2 AND EXISTS(SELECT 1 FROM outgoing WHERE id=?2 AND state='PREPARED')",params![job,operation,diagnostic])?;
        if changed == 0 {
            return Ok(false);
        }
        self.notify_all_capacity_changed();
        Ok(true)
    }

    pub(crate) fn record_source_operator_requirement(
        &mut self,
        job: &str,
        operation: &str,
        diagnostic: &str,
    ) -> Result<()> {
        self.db.execute(
            "UPDATE funding_progress SET last_error=?3 WHERE job_id=?1 AND operation_id=?2 AND NOT EXISTS(SELECT 1 FROM funding_jobs f WHERE f.id=job_id AND f.completion_outcome IS NOT NULL)",
            params![job, operation, diagnostic],
        )?;
        Ok(())
    }

    /// Report the owner's combined outcomes without granting phase/financial
    /// authority. Exact operation binding discards late archived callbacks.
    pub fn record_funding_observation_health(
        &mut self,
        job: &str,
        operation: &str,
        next: u64,
        streak: u32,
        error: Option<&str>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        let completed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_jobs WHERE id=?1 AND completion_outcome IS NOT NULL AND readiness_requirement IS NOT NULL)",
            [job], |row| row.get(0),
        )?;
        let next = if completed { 0 } else { next };
        let error = if completed { None } else { error };
        let changed = tx.execute("UPDATE funding_progress SET next_poll=?3,last_error=?4 WHERE job_id=?1 AND operation_id=?2",params![job,operation,i64::try_from(next)?,error])?;
        if changed == 1 {
            let streak = if completed { 0 } else { streak };
            tx.execute("INSERT INTO funding_health(job_id,error_streak) VALUES(?1,?2) ON CONFLICT(job_id) DO UPDATE SET error_streak=excluded.error_streak",params![job,streak])?;
            if completed {
                tx.execute(
                    "UPDATE funding_health SET timed_out=0 WHERE job_id=?1",
                    [job],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_observation_callbacks_preserve_recovery_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        crate::rotation::test_capacity::declare_and_allocate!(
            store,
            "pool",
            crate::rotation::test_capacity::two_reserves("5"),
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0
        )
        .unwrap();
        let job = store.funding_jobs().unwrap().remove(0);
        store
            .record_funding_observation_health(
                &job.id,
                &job.operation_id,
                0,
                1,
                Some("quote_refresh_exhausted; no preparation started"),
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE funding_progress SET provider_incomplete=1 WHERE job_id=?1",
                [&job.id],
            )
            .unwrap();
        for error in [
            Some("base_credit_unverified; retry original observation"),
            None,
            Some("funding_status_unavailable; retry original deposit"),
        ] {
            store
                .record_funding_observation_health(&job.id, &job.operation_id, 100, 1, error)
                .unwrap();
            let saved = store.funding_job(&job.id).unwrap().unwrap();
            assert_eq!(saved.last_error.as_deref(), error);
            assert!(crate::rotation::store::funding::can_recover_facts(
                &store.funding_facts(&job.id, &job.operation_id).unwrap()
            ));
        }
        store
            .db
            .execute(
                "UPDATE funding_progress SET last_error=NULL WHERE job_id=?1",
                [&job.id],
            )
            .unwrap();
        store
            .record_funding_observation_health(
                &job.id,
                &job.operation_id,
                100,
                1,
                Some("funding_quote_failed; no preparation started"),
            )
            .unwrap();
        let unknown = store.funding_job(&job.id).unwrap().unwrap();
        assert_eq!(
            unknown.last_error.as_deref(),
            Some("funding_quote_failed; no preparation started")
        );
        assert!(crate::rotation::store::funding::can_recover_facts(
            &store.funding_facts(&job.id, &job.operation_id).unwrap()
        ));
        store
            .record_source_operator_requirement(
                &job.id,
                &job.operation_id,
                "funding_recovery_requires_operator; unresolved preparation",
            )
            .unwrap();
        for error in [
            None,
            Some("base_credit_unverified; retry original observation"),
        ] {
            store
                .record_funding_observation_health(&job.id, &job.operation_id, 200, 1, error)
                .unwrap();
            let blocked = store.funding_job(&job.id).unwrap().unwrap();
            assert_eq!(blocked.last_error.as_deref(), error);
            assert!(crate::rotation::store::funding::can_recover_facts(
                &store.funding_facts(&job.id, &job.operation_id).unwrap()
            ));
        }

        assert_eq!(
            store
                .funding_facts(&job.id, &job.operation_id)
                .unwrap()
                .source_attempts,
            0
        );
    }
}

#[cfg(test)]
mod source_disposition_tests {
    use super::*;
    #[test]
    fn policy_disposition_preserves_closed_attempt_proof_and_reauthorization() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        crate::rotation::test_capacity::declare_and_allocate!(
            store,
            "pool",
            crate::rotation::test_capacity::two_reserves("5"),
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0
        )
        .unwrap();
        let job = store.funding_jobs().unwrap().remove(0);
        store
            .close_unprepared_funding_for_operation(&job.id, &job.operation_id)
            .unwrap();
        store.disable_pool("pool").unwrap();
        for reason in [
            "funding_disabled",
            "recovery_attempt_limit_reached",
            "funding_disabled",
        ] {
            store
                .record_source_operator_requirement(
                    &job.id,
                    &job.operation_id,
                    &format!("funding_recovery_requires_operator; {reason}"),
                )
                .unwrap();
            store
                .record_funding_observation_health(&job.id, &job.operation_id, 100, 0, None)
                .unwrap();
            let current = store.funding_job(&job.id).unwrap().unwrap();
            assert_eq!(current.operation_id, job.operation_id);
            assert!(current.last_error.is_none());
            assert!(crate::rotation::store::funding::can_recover_facts(
                &store.funding_facts(&job.id, &job.operation_id).unwrap()
            ));
        }
        crate::rotation::test_capacity::declare_and_allocate!(
            store,
            "pool",
            crate::rotation::test_capacity::two_reserves("5"),
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0
        )
        .unwrap();
        store
            .reauthorize_closed_funding_for_operation(&job.id, &job.operation_id)
            .unwrap();
        let current = store.funding_job(&job.id).unwrap().unwrap();
        assert_ne!(current.operation_id, job.operation_id);
        assert!(!current.quoted && current.source_status.is_none());
        assert!(current.last_error.is_none());
        let archived: String = store
            .db
            .query_row(
                "SELECT operation_id FROM funding_recovery WHERE job_id=?1",
                [&job.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(archived, job.operation_id);
        let source_effects: i64 = store
            .db
            .query_row(
                "SELECT (SELECT COUNT(*) FROM outgoing)+(SELECT COUNT(*) FROM operation_network WHERE preparation IS NOT NULL)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source_effects, 0);
    }
}
