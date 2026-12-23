//! Finalization of operator-requested expiry recovery after wallet/chain proof.
use super::*;

pub(crate) struct ExpirySource {
    pub(crate) operation: String,
    pub(crate) started_at: Option<u64>,
    pub(crate) was_confirmed: bool,
    pub(crate) ordinary: bool,
}

const RESERVE_EXPIRY_CANDIDATES: &str = "
    SELECT e.id,e.revision,a.job_id,p.id AS pool,p.name,w.id AS wallet,
           m.job_id IS NOT NULL AS released
    FROM expired_operations e
    JOIN outgoing x ON x.id=e.id AND x.state='RESOLVED'
    JOIN (
        SELECT operation_id,job_id FROM funding_progress
        UNION SELECT operation_id,job_id FROM funding_recovery
    ) a ON a.operation_id=e.id
    JOIN funding_jobs f ON f.id=a.job_id
    JOIN pools p ON p.id=f.pool_id
    JOIN wallets w ON w.id=f.wallet_id AND w.pool_id=p.id
    LEFT JOIN reserve_releases m ON m.job_id=f.id
    WHERE NOT EXISTS(SELECT 1 FROM direct_operations d WHERE d.id=e.id)
      AND NOT EXISTS(SELECT 1 FROM treasury_operations t
                     WHERE t.id=e.id AND t.submission='CONFIRMED')
      AND (
          (m.job_id IS NOT NULL AND w.role='RETAINED') OR
          (m.job_id IS NULL AND w.role='READY' AND w.balance='0'
           AND f.readiness_requirement IS NOT NULL
           AND p.enabled=1 AND p.payment_limit IS NOT NULL
           AND EXISTS(SELECT 1 FROM reserve_claims c WHERE c.pool_id=f.pool_id
                      AND c.slot=f.allocation_kind AND c.generation=f.claim_generation
                      AND c.wallet_id=w.id AND c.enabled=1)
           AND NOT EXISTS(SELECT 1 FROM payment_attempts q
                          WHERE q.wallet_id=w.id AND q.state!='RESOLVED'))
      )";

const OWNED_SOURCE_EXISTS: &str = "(EXISTS(SELECT 1 FROM funding_progress j WHERE j.operation_id=x.id) OR EXISTS(SELECT 1 FROM funding_recovery r WHERE r.operation_id=x.id) OR EXISTS(SELECT 1 FROM direct_operations d WHERE d.id=x.id AND d.kind='send'))";

impl Store {
    pub(crate) fn expiry_operation_evidence(&self, id: &str) -> Result<Zeroizing<Vec<u8>>> {
        if !self.operation_pending(id)? {
            let current_expiry: bool = self.db.query_row(
                &format!(
                    "SELECT EXISTS(
                        SELECT 1 FROM outgoing x WHERE x.id=?1 AND x.state='RESOLVED'
                          AND (EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=x.id)
                               OR {OWNED_SOURCE_EXISTS}
                                  AND (EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=x.id AND t.submission='CONFIRMED')
                                       OR EXISTS(SELECT 1 FROM source_disposition_history h
                                                 WHERE h.id=x.id AND h.submission='EXPIRED')))
                    )"
                ),
                [id],
                |row| row.get(0),
            )?;
            ensure!(current_expiry, "transaction is not pending");
        }
        self.prepared_bytes(id)
    }

    /// Earlier signed sources on the same funding claim require current
    /// chain evidence. Unsigned quote refreshes have no outgoing journal.
    pub(crate) fn superseded_funding_sources(
        &self,
        replacement: &str,
        after: &str,
    ) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare(
                "SELECT r.operation_id FROM funding_progress j
             JOIN funding_recovery r ON r.job_id=j.job_id
             JOIN outgoing x ON x.id=r.operation_id
             WHERE j.operation_id=?1 AND r.operation_id!=j.operation_id
               AND r.operation_id>?2
             ORDER BY r.operation_id LIMIT ?3",
            )?
            .query_map(
                params![replacement, after, history::PAGE_SIZE as i64],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn live_expiry_sources(&self, after: &str) -> Result<Vec<ExpirySource>> {
        #[cfg(test)]
        self.inventory_read_fault(inventory::Read::ExpirySources)?;
        Ok(self
            .db
            .prepare(&format!(
                "WITH reserve AS ({RESERVE_EXPIRY_CANDIDATES}), expired AS (
                SELECT id FROM expired_operations WHERE id>?1
                UNION SELECT id FROM source_disposition_history WHERE id>?1 AND submission='EXPIRED'
             ), sources AS (
                 SELECT e.id FROM expired e JOIN funding_recovery r ON r.operation_id=e.id
                 JOIN funding_jobs f ON f.id=r.job_id
                 JOIN funding_progress j ON j.job_id=f.id
                 JOIN treasury_operations t ON t.id=e.id
                 WHERE f.readiness_requirement IS NULL
                   AND (j.operation_id!=e.id OR t.submission='CONFIRMED'
                        OR (typeof(j.provider_failed)='integer' AND j.provider_failed!=0)
                        OR (typeof(j.provider_refunded)='integer' AND j.provider_refunded!=0))
                 UNION
                 SELECT x.id FROM outgoing x JOIN treasury_operations t ON t.id=x.id
                 WHERE x.id>?1 AND x.state='RESOLVED' AND t.submission='CONFIRMED'
                   AND {OWNED_SOURCE_EXISTS}
                 UNION
                 SELECT x.id FROM outgoing x WHERE x.id>?1 AND x.state='PREPARED'
                   AND EXISTS(SELECT 1 FROM source_disposition_history h
                              WHERE h.id=x.id AND h.submission='CONFIRMED')
             ), candidates AS (
                 SELECT id,1 AS ordinary FROM sources
                 UNION ALL SELECT id,0 FROM reserve WHERE id>?1
             ), selected AS (
                 SELECT id,MAX(ordinary) AS ordinary FROM candidates GROUP BY id
             )
             SELECT s.id,h.started_at,t.submission='CONFIRMED',s.ordinary FROM selected s
             JOIN treasury_operations t ON t.id=s.id
             LEFT JOIN funding_progress j ON j.operation_id=s.id
             LEFT JOIN funding_health h ON h.job_id=j.job_id
             ORDER BY s.id LIMIT ?2",
            ))?
            .query_map(params![after, history::PAGE_SIZE as i64], |row| {
                Ok(ExpirySource {
                    operation: row.get(0)?,
                    started_at: broadcast_start(row, 1)?,
                    was_confirmed: row.get(2)?,
                    ordinary: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn has_confirmed_source_for_reconciliation(&self) -> Result<bool> {
        self.db
            .query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM outgoing x JOIN treasury_operations t ON t.id=x.id
                     WHERE x.state='RESOLVED' AND t.submission='CONFIRMED' AND {OWNED_SOURCE_EXISTS})"
                ),
                [],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub(crate) fn confirmed_source_broadcast_starts(&self) -> Result<Vec<(String, u64)>> {
        let mut query = self.db.prepare(
            "SELECT j.operation_id,h.started_at FROM funding_health h
             JOIN funding_progress j ON j.job_id=h.job_id
             JOIN treasury_operations t ON t.id=j.operation_id
             JOIN outgoing x ON x.id=t.id AND x.state='RESOLVED'
             WHERE t.submission='CONFIRMED' AND h.started_at IS NOT NULL",
        )?;
        let mut starts = Vec::new();
        for row in query.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, broadcast_start(row, 1)?))
        })? {
            let (operation, started) = row?;
            if let Some(started) = started
                && !self.managed_source_provider_fulfilled(&operation)?
                && !self.funding_refund_observed(&operation)?
            {
                starts.push((operation, started));
            }
        }
        Ok(starts)
    }

    pub(crate) fn managed_source_provider_fulfilled(&self, operation: &str) -> Result<bool> {
        funding::optional_provider_evidence(
            self.funding_evidence()
                .provider_succeeded(&self.db, operation),
        )
    }

    pub(crate) fn source_provider_fulfilled_for_scan(&self, id: &str) -> Result<bool> {
        Ok(self.managed_source_provider_fulfilled(id)?
            || self.direct_source_succeeded_for_observation(id)?)
    }

    /// Reopen the original journal after a completed canonical scan removes
    /// its saved confirmation. Preserve first-disclosure history and bytes.
    pub(crate) fn reopen_displaced_source(&mut self, id: &str, revision: i64) -> Result<bool> {
        self.require_expiry_scan(revision)?;
        if self.direct_source_succeeded_for_observation(id)? {
            return Ok(false);
        }
        let evidence = funding::FundingEvidence::new(&self.key, &self.id, self.network.name());
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if funding::optional_provider_evidence(evidence.provider_succeeded(&tx, id))?
            || !tx.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM outgoing x JOIN treasury_operations t ON t.id=x.id
                     WHERE x.id=?1 AND x.state='RESOLVED' AND t.submission='CONFIRMED'
                       AND {OWNED_SOURCE_EXISTS})"
                ),
                [id],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(false);
        }
        displace_confirmation(&tx, id, revision)?;
        tx.execute("UPDATE outgoing SET state='PREPARED' WHERE id=?1", [id])?;
        tx.commit()?;
        self.note_spendability_changed();
        Ok(true)
    }

    pub(crate) fn superseded_source_refunded(
        &self,
        operation: &str,
    ) -> Result<Option<(String, String)>> {
        self.db.query_row(
            "SELECT r.job_id,p.name FROM funding_recovery r JOIN funding_jobs f ON f.id=r.job_id
             JOIN pools p ON p.id=f.pool_id JOIN outgoing x ON x.id=r.operation_id
             JOIN treasury_operations t ON t.id=x.id WHERE r.operation_id=?1
               AND x.state='RESOLVED' AND t.submission='CONFIRMED' AND r.quote IS NOT NULL
               AND typeof(r.provider_refunded)='integer' AND r.provider_refunded!=0
               AND NOT(typeof(r.provider_success)='integer' AND r.provider_success!=0)",
            [operation], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(Into::into)
    }

    pub(super) fn funding_expiry_scan_current(&self) -> Result<bool> {
        let state = self.treasury_sync_state()?;
        Ok(state.sync.is_some_and(|sync| {
            sync.phase == SyncPhase::Ready
                && sync.snapshot_revision == state.snapshot_revision
                && sync.at_observed_tip()
        }))
    }

    pub(super) fn stale_funding_expiry_pools(
        &self,
        configured: &[String],
        bootstrap: Option<&crate::rotation::assignment::BootstrapPolicy>,
    ) -> Result<std::collections::BTreeSet<String>> {
        let mut pools = std::collections::BTreeSet::new();
        if configured.is_empty() {
            return Ok(pools);
        }
        let covered = self.funding_expiry_scan_current()?;
        let mut query = self.db.prepare(
            "SELECT f.id,p.name,e.id,p.id FROM expired_operations e
             JOIN funding_progress j ON j.operation_id=e.id
             JOIN funding_jobs f ON f.id=j.job_id
             JOIN pools p ON p.id=f.pool_id
             WHERE f.readiness_requirement IS NULL
               AND NOT EXISTS(SELECT 1 FROM treasury_operations t
                              WHERE t.id=e.id AND t.submission='CONFIRMED')
               AND (e.revision!=(SELECT MAX(revision) FROM snapshots) OR NOT ?1)",
        )?;
        let jobs = query.query_map([covered], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for result in jobs {
            let (job, pool, operation, pool_id) = result?;
            if !pools.contains(&pool)
                && self.expiry_scan_group_active(configured, bootstrap, &pool_id, &pool)?
                && capacity::funding_claim_present(&self.db, &job)?
            {
                match self
                    .funding_evidence()
                    .claim_succeeded(&self.db, &operation)
                {
                    Ok(false) => {
                        pools.insert(pool);
                    }
                    Ok(true) => {}
                    Err(error) if error.is::<funding::FundingAttemptEvidenceError>() => {}
                    Err(error) => return Err(error),
                }
            }
        }
        let mut query = self.db.prepare(&format!(
            "WITH reserve AS ({RESERVE_EXPIRY_CANDIDATES})
             SELECT id,job_id,pool,name,wallet FROM reserve
             WHERE NOT released AND (revision!=(SELECT MAX(revision) FROM snapshots) OR NOT ?1)"
        ))?;
        for row in query.query_map([covered], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })? {
            let (operation, job, pool, name, wallet) = row?;
            if !pools.contains(&name)
                && self.expiry_scan_group_active(configured, bootstrap, &pool, &name)?
                && self.ready_reserve_expiry_probe_needed(&pool, &wallet)?
                && self.reserve_expiry_has_exact_owner(&operation, &job)?
                && !self.managed_source_provider_fulfilled(&operation)?
            {
                pools.insert(name);
            }
        }
        Ok(pools)
    }

    fn expiry_scan_group_active(
        &self,
        configured: &[String],
        bootstrap: Option<&crate::rotation::assignment::BootstrapPolicy>,
        id: &str,
        name: &str,
    ) -> Result<bool> {
        self.group_funding_active(configured, bootstrap, id, name)
    }

    fn ready_reserve_expiry_probe_needed(&self, pool: &str, wallet: &str) -> Result<bool> {
        if !self.reserve_recovery_policies.contains_key(pool) || !self.needs_ready_probe(pool)? {
            return Ok(false);
        }
        let Some((_, certificate)) = self.evidence_cache.get(wallet) else {
            return Ok(false);
        };
        match evidence::check_balance(&self.db, self.evidence_namespace, certificate) {
            Ok(support) => Ok(support.observation.remainder() == U256::ZERO),
            Err(error) if error.is::<crate::rotation::base::evidence::EvidenceFailure>() => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn reserve_expiry_has_exact_owner(&self, operation: &str, job: &str) -> Result<bool> {
        match funding::operation_job(&self.db, operation) {
            Ok(owner) => Ok(owner.as_deref() == Some(job)),
            Err(error) if error.is::<scheduling::FundingDecodeFailure>() => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn reserve_expiry_refresh_needed(&self, operation: &str) -> Result<bool> {
        let candidate: Option<(String, String, String, bool)> = self
            .db
            .query_row(
                &format!(
                    "WITH reserve AS ({RESERVE_EXPIRY_CANDIDATES})
                      SELECT job_id,pool,wallet,released FROM reserve
                      WHERE id=?1 AND revision!=(SELECT MAX(revision) FROM snapshots)"
                ),
                [operation],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((job, pool, wallet, released)) = candidate else {
            let current_stale: Option<String> = self
                .db
                .query_row(
                    "SELECT f.id FROM expired_operations e
                     JOIN funding_progress j ON j.operation_id=e.id
                     JOIN funding_jobs f ON f.id=j.job_id
                     WHERE e.id=?1 AND f.readiness_requirement IS NULL
                       AND NOT EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=e.id AND t.submission='CONFIRMED')
                       AND e.revision!=(SELECT MAX(revision) FROM snapshots)",
                    [operation],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(job) = current_stale else {
                return Ok(false);
            };
            if !capacity::funding_claim_present(&self.db, &job)? {
                return Ok(false);
            }
            return match self.funding_evidence().claim_succeeded(&self.db, operation) {
                Ok(succeeded) => Ok(!succeeded),
                Err(error) if error.is::<funding::FundingAttemptEvidenceError>() => Ok(false),
                Err(error) => Err(error),
            };
        };
        Ok(self.reserve_expiry_has_exact_owner(operation, &job)?
            && (released || self.ready_reserve_expiry_probe_needed(&pool, &wallet)?))
    }

    #[cfg(test)]
    pub(crate) fn prepared_snapshot(&self, id: &str) -> Result<Zeroizing<Vec<u8>>> {
        let (revision, bytes): (i64,Vec<u8>) = self.db.query_row("SELECT s.revision,s.bytes FROM outgoing o JOIN snapshots s ON s.revision=o.revision WHERE o.id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?)))?;
        unseal(
            &self.key,
            &format!("v1:{}:{}:snapshot:{revision}", self.id, self.network.name()),
            &bytes,
        )
    }
    /// Evidence is checked by Treasury, never supplied by a CLI/MCP caller.
    pub(crate) fn resolve_expired(&mut self, id: &str, revision: i64) -> Result<()> {
        let restored: bool = self.db.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM outgoing x JOIN treasury_operations t ON t.id=x.id
                 WHERE x.id=?1 AND x.state='RESOLVED' AND t.submission='CONFIRMED'
                   AND {OWNED_SOURCE_EXISTS})"
            ),
            [id],
            |row| row.get(0),
        )?;
        // Displacing a confirmation requires a fresh proof even if an older
        // expiry row remains in the journal.
        let prior: Option<(i64, bool)> = self.db.query_row(
            "SELECT revision,EXISTS(SELECT 1 FROM outgoing WHERE id=?1 AND state='RESOLVED') FROM expired_operations WHERE id=?1 AND NOT ?2",
            params![id, restored], |row| Ok((row.get(0)?,row.get(1)?))).optional()?;
        let mut reserve_refresh = false;
        if let Some((proven_revision, closed)) = prior {
            ensure!(closed, "expired operation ownership conflict");
            if proven_revision == revision {
                return Ok(());
            }
            reserve_refresh = self.reserve_expiry_refresh_needed(id)?;
            if !reserve_refresh
                && !self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM funding_progress j JOIN funding_jobs f ON f.id=j.job_id
                      WHERE j.operation_id=?1 AND f.readiness_requirement IS NULL)",
                    [id],
                    |row| row.get::<_, bool>(0),
                )?
            {
                return Ok(());
            }
        }
        let sync = self.require_expiry_scan(revision)?;
        let expiry = self.signed_expiry_height(id)?;
        let height = sync.height.context("missing recovery height")?;
        ensure!(
            expiry > 0 && height >= u64::from(expiry) + u64::from(sync.confirmations),
            crate::rotation::transaction::RecoveryEvidenceError::ExpiryNotBuried
        );
        if self.direct_source_succeeded_for_observation(id)? {
            return Ok(());
        }
        let evidence = funding::FundingEvidence::new(&self.key, &self.id, self.network.name());
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if funding::optional_provider_evidence(evidence.provider_succeeded(&tx, id))? {
            return Ok(());
        }
        if restored {
            displace_confirmation(&tx, id, revision)?;
        } else if prior.is_some() {
            // Reserve refreshes keep the first historical proof and one current proof.
            if !reserve_refresh
                || !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM source_disposition_history
                     WHERE id=?1 AND submission='EXPIRED')",
                    [id],
                    |row| row.get::<_, bool>(0),
                )?
            {
                super::source_reconciliation::archive_expiry(&tx, id)?;
            }
        } else {
            ensure!(
                tx.execute(
                    "UPDATE outgoing SET state='RESOLVED' WHERE id=?1 AND state='PREPARED'",
                    [id]
                )? == 1,
                "operation is not pending"
            );
        }
        tx.execute(
            "INSERT INTO expired_operations VALUES (?1,?2,?3)
             ON CONFLICT(id) DO UPDATE SET height=excluded.height,revision=excluded.revision",
            params![id, i64::try_from(height)?, revision],
        )?;
        if prior.is_some() {
            tx.commit()?;
            if reserve_refresh {
                self.funding_changes.notify_one();
            }
            return Ok(());
        }
        // Canonical closure does not grant another attempt. Preserve the original
        // operation, quote, refund binding and exact bytes until a separate
        // current-authority check permits reauthorization on the same job.
        let job: Option<String> = tx
            .query_row(
                "SELECT job_id FROM funding_progress WHERE operation_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(job) = job {
            super::funding::archive_funding_progress(&tx, &job, None, true)?;
            tx.execute("UPDATE funding_progress SET last_error='funding_attempt_closed; current authority required for another attempt' WHERE job_id=?1",[&job])?;
        }
        tx.commit()?;
        self.note_spendability_changed();
        Ok(())
    }

    fn require_expiry_scan(&self, revision: i64) -> Result<SyncObservation> {
        let observation: String = self.db.query_row(
            "SELECT observation FROM treasury_sync WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let sync: SyncObservation = serde_json::from_str(&observation)?;
        let current_revision: i64 = self.db.query_row(
            "SELECT revision FROM snapshots ORDER BY revision DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        ensure!(
            current_revision == revision
                && (sync.phase == SyncPhase::Ready && sync.snapshot_revision == revision),
            "expiry recovery requires completed unchanged snapshot"
        );
        ensure!(
            sync.at_observed_tip(),
            crate::rotation::transaction::RecoveryEvidenceError::TipLag
        );
        Ok(sync)
    }
}

fn displace_confirmation(tx: &rusqlite::Transaction<'_>, id: &str, revision: i64) -> Result<()> {
    super::source_reconciliation::archive_expiry(tx, id)?;
    tx.execute(
        "INSERT OR IGNORE INTO source_disposition_history(id,submission,revision) VALUES (?1,'CONFIRMED',?2)",
        params![id, revision],
    )?;
    tx.execute(
        "UPDATE treasury_operations SET submission='UNKNOWN' WHERE id=?1",
        [id],
    )?;
    Ok(())
}

fn broadcast_start(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(index)? {
        ValueRef::Integer(value) => u64::try_from(value).ok(),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn submitted() -> Result<(
        tempfile::TempDir,
        Store,
        funding::FundingJob,
        SyncObservation,
    )> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"initial",
        )?;
        let pool = crate::rotation::test_capacity::declare_and_allocate!(
            s,
            "a",
            crate::rotation::test_capacity::two_reserves("5"),
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0
        )?;
        let job = s.funding_jobs()?.remove(0);
        s.save_fixture_quote(
            &job,
            &serde_json::to_vec(
                &serde_json::json!({"request":{"amount":job.target,"recipient":job.recipient}}),
            )?,
        )?;
        s.accept_preparation(&job.operation_id, Some(&pool), 100, None)?;
        s.prepare_with_facts(
            &job.operation_id,
            1,
            b"prepared",
            crate::rotation::store::test_support::transaction_raw(20).as_slice(),
            Some(TransactionFacts {
                txid: crate::rotation::store::test_support::transaction_txid(20),
                expiry_height: 20,
                amount_zatoshis: 80,
                fee_zatoshis: 20,
                deadline: Some(1000),
            }),
        )?;
        assert!(!s.funding_facts(&job.id, &job.operation_id)?.status_needed());
        s.request_broadcast(&job.operation_id, 1, 1, false)?;
        assert!(s.funding_facts(&job.id, &job.operation_id)?.status_needed());
        let observation = SyncObservation {
            phase: SyncPhase::Ready,
            last_error: None,
            snapshot_revision: 2,
            started_snapshot_revision: None,
            checked_at: Some(100),
            checkpoint_at: 100,
            scanned_blocks: 22,
            target_height: Some(22),
            observed_tip_height: Some(22),
            height: Some(22),
            confirmations: 2,
            confirmed_pool_balances_zatoshis: None,
            confirmed_shielded_zatoshis: 1000,
            spendable_shielded_zatoshis: 1000,
        };
        Ok((dir, s, job, observation))
    }

    #[test]
    fn displaced_confirmation_reopens_without_stale_expiry() -> Result<()> {
        let (_dir, mut s, job, observation) = submitted()?;
        let id = &job.operation_id;
        s.confirm_spend(id)?;
        s.db.execute("INSERT INTO expired_operations VALUES (?1,22,2)", [id])?;
        let mut shallow = observation.clone();
        shallow.height = Some(19);
        shallow.target_height = Some(19);
        shallow.observed_tip_height = Some(19);
        let revision = s.save_sync_snapshot(2, b"displaced", Some(shallow))?;
        assert!(
            s.stale_funding_expiry_pools(&["a".into()], None)?
                .is_empty()
        );
        assert!(
            s.live_expiry_sources("")?.iter().any(|source| {
                source.operation == *id && source.was_confirmed && source.ordinary
            })
        );
        assert!(s.reopen_displaced_source(id, revision)?);
        assert!(s.operation_pending(id)?);
        assert_eq!(s.source_observation(id)?, Some(("UNKNOWN".into(), 1)));
        assert!(s.request_broadcast(id, 1, 19, false).is_err());
        assert!(s.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM source_disposition_history
             WHERE id=?1 AND submission='EXPIRED' AND revision=2 AND height=22)",
            [id],
            |row| row.get::<_, bool>(0)
        )?);
        let revision = s.save_sync_snapshot(revision, b"buried", Some(observation))?;
        s.resolve_expired(id, revision)?;
        assert_eq!(s.source_observation(id)?, Some(("EXPIRED".into(), 1)));
        assert!(!s.operation_pending(id)?);
        assert!(funding::verified_funding_source_expiry(&s.db, id)?);
        Ok(())
    }

    #[test]
    fn expiry_release_is_revision_guarded_and_preserves_job_identity() -> Result<()> {
        let (dir, mut s, job, observation) = submitted()?;
        let pool = job.pool_id.clone();
        let mut shallow = observation.clone();
        shallow.height = Some(21);
        s.save_sync_snapshot(2, b"shallow", Some(shallow))?;
        assert!(s.resolve_expired(&job.operation_id, 3).is_err());
        assert!(s.operation_pending(&job.operation_id)?);
        let mut revision = 3;
        for tip in [None, Some(23)] {
            let mut lagged = observation.clone();
            lagged.observed_tip_height = tip;
            revision = s.save_sync_snapshot(revision, b"lagged", Some(lagged))?;
            let error = s.resolve_expired(&job.operation_id, revision).unwrap_err();
            assert_eq!(
                error.downcast_ref::<crate::rotation::transaction::RecoveryEvidenceError>(),
                Some(&crate::rotation::transaction::RecoveryEvidenceError::TipLag)
            );
            assert!(s.operation_pending(&job.operation_id)?);
        }
        revision = s.save_sync_snapshot(revision, b"synced", Some(observation.clone()))?;
        assert!(s.resolve_expired(&job.operation_id, 2).is_err());
        s.resolve_expired(&job.operation_id, revision)?;
        assert_eq!(s.operation(&job.operation_id)?.submission, "EXPIRED");
        let facts = s.funding_facts(&job.id, &job.operation_id)?;
        assert!(facts.archived && facts.accepted_quote && facts.source_attempts == 1);
        assert!(
            facts.status_needed(),
            "source expiry does not close a disclosed swap's bridge obligation"
        );
        assert!(!s.operation_pending(&job.operation_id)?);
        let next = s.funding_jobs()?.remove(0);
        assert_eq!(next.operation_id, job.operation_id);
        assert_eq!(next.source_status.as_deref(), Some("EXPIRED"));
        assert!(
            s.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE job_id=?1 AND operation_id=?2)",
                params![job.id, job.operation_id],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
        // This proof only needs refreshing when the deferred group can spend.
        let bootstrap = crate::rotation::assignment::BootstrapPolicy {
            bootstrap_group: "bootstrap".into(),
            deferred_groups: vec!["a".into()],
        };
        s.set_sync_phase(SyncPhase::Preparing)?;
        assert!(
            s.stale_funding_expiry_pools(&["a".into()], Some(&bootstrap))?
                .is_empty()
        );
        assert!(s.activate_bootstrap_demand(&pool)?);
        assert!(
            s.stale_funding_expiry_pools(&["a".into()], Some(&bootstrap))?
                .contains("a")
        );
        s.set_sync_phase(SyncPhase::Ready)?;

        s.funding_restriction =
            super::super::super::restriction::FundingRestriction::DenyNewFunding;
        assert!(s.reauthorize_closed_funding(&job.id).is_err());
        assert_eq!(
            s.funding_job(&job.id)?.unwrap().operation_id,
            job.operation_id
        );
        s.funding_restriction = super::super::super::restriction::FundingRestriction::Ordinary;
        s.reauthorize_closed_funding(&job.id)?;
        let replacement = s.funding_job(&job.id)?.unwrap().operation_id;
        s.record_provider_outcome(
            &job.id,
            &job.operation_id,
            &crate::rotation::near::SwapStatus::Failed,
            100,
        )?;
        assert!(s.db.query_row(
            "SELECT provider_failed FROM funding_recovery WHERE job_id=?1 AND operation_id=?2",
            params![job.id, job.operation_id],
            |r| r.get::<_, bool>(0)
        )?);
        assert_eq!(s.funding_job(&job.id)?.unwrap().operation_id, replacement);
        assert_ne!(
            s.funding_job(&job.id)?.unwrap().operation_id,
            job.operation_id
        );
        assert!(
            s.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM funding_recovery WHERE job_id=?1 AND operation_id=?2)",
                params![job.id, job.operation_id],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
        s.resolve_expired(&job.operation_id, revision)?;
        assert_eq!(&*s.prepared_snapshot(&job.operation_id)?, b"prepared");
        s.confirm_spend(&job.operation_id)?;
        assert_eq!(s.operation(&job.operation_id)?.submission, "CONFIRMED");
        let treasury = s.id().to_owned();
        let recovery_revision = revision;
        let mut revision = s.snapshot()?.0;
        for _ in 0..10 {
            revision = s.save_snapshot(revision, b"new checkpoint")?;
        }
        let retained: Vec<i64> =
            s.db.prepare("SELECT revision FROM snapshots ORDER BY revision")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
        assert_eq!(retained, vec![2, recovery_revision, revision]);
        drop(s);
        let mut s = Store::open(
            &dir.path().join("state"),
            &dir.path().join("key"),
            &treasury,
        )?;
        assert_eq!(&*s.prepared_snapshot(&job.operation_id)?, b"prepared");
        assert_eq!(s.operation(&job.operation_id)?.submission, "CONFIRMED");

        // A later scan removes confirmation and buries the original expiry.
        s.db.execute(
            "INSERT INTO expired_operations VALUES (?1,22,?2)",
            params![job.operation_id, recovery_revision],
        )?;
        let proven_revision =
            s.save_sync_snapshot(revision, b"displaced", Some(observation.clone()))?;
        s.resolve_expired(&job.operation_id, proven_revision)?;
        assert!(funding::verified_funding_source_expiry(
            &s.db,
            &job.operation_id
        )?);
        let revision = s.save_sync_snapshot(proven_revision, b"passive", Some(observation))?;
        assert!(!s.reserve_expiry_refresh_needed(&job.operation_id)?);
        s.resolve_expired(&job.operation_id, revision)?;
        assert!(!funding::verified_funding_source_expiry(
            &s.db,
            &job.operation_id
        )?);

        // Releasing the current alias keeps the archived operation observable
        // without asking the treasury to scan for that displaced job.
        let (release, _, _) = s.release_reserve(&replacement)?;
        assert_eq!(release.job_id, job.id);
        assert!(
            s.stale_funding_expiry_pools(&["a".into()], None)?
                .is_empty()
        );
        assert!(
            s.live_expiry_sources("")?
                .iter()
                .any(|source| source.operation == job.operation_id)
        );
        assert!(s.reserve_expiry_refresh_needed(&job.operation_id)?);
        s.resolve_expired(&job.operation_id, revision)?;
        assert!(funding::verified_funding_source_expiry(
            &s.db,
            &job.operation_id
        )?);
        assert_eq!(s.funding_job(&job.id)?.unwrap().operation_id, replacement);
        assert_eq!(&*s.prepared_snapshot(&job.operation_id)?, b"prepared");
        assert!(s.source_previously_closed(&job.operation_id)?);
        Ok(())
    }
}
