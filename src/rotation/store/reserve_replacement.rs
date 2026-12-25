//! Replace completed, uncredited reserve inventory without reopening old work.
use super::balances::advisory_balance;
use super::*;

const RELEASE_TABLE: &str = "reserve_releases";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReserveRelease {
    pub operation_id: String,
    pub job_id: String,
    pub kind: String,
}

enum ReserveAttemptState {
    Closed,
    Stalled {
        operation: String,
        reason: &'static str,
    },
    UnreadableWithoutOperation,
}

fn has_table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )?)
}

pub(super) fn initialize(db: &Connection) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    if !has_table(&tx, RELEASE_TABLE)? {
        tx.execute_batch(
            "CREATE TABLE reserve_releases (
                operation_id TEXT PRIMARY KEY NOT NULL,
                job_id TEXT NOT NULL UNIQUE REFERENCES funding_jobs(id),
                kind TEXT NOT NULL CHECK(kind IN ('manual','automatic')),
                prior_credit INTEGER NOT NULL DEFAULT 0 CHECK(prior_credit IN (0,1))
            );",
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn release_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReserveRelease> {
    Ok(ReserveRelease {
        operation_id: row.get(0)?,
        job_id: row.get(1)?,
        kind: row.get(2)?,
    })
}

pub(super) fn read_releases(db: &Connection) -> Result<Vec<ReserveRelease>> {
    // Inspection also supports schema-23 stores before their next write-open.
    let mut releases = if has_table(db, RELEASE_TABLE)? {
        db.prepare("SELECT operation_id,job_id,kind FROM reserve_releases")?
            .query_map([], release_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    releases.sort_by(|a, b| a.job_id.cmp(&b.job_id));
    Ok(releases)
}

fn read_job_release(db: &Connection, job: &str) -> Result<Option<ReserveRelease>> {
    Ok(db
        .query_row(
            "SELECT operation_id,job_id,kind FROM reserve_releases WHERE job_id=?1",
            [job],
            release_row,
        )
        .optional()?)
}

pub(super) fn job_released(db: &Connection, job: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM reserve_releases WHERE job_id=?1)",
        [job],
        |row| row.get(0),
    )?)
}

fn is_direct_operation(db: &Connection, operation: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM direct_operations WHERE id=?1)",
        [operation],
        |row| row.get(0),
    )?)
}

#[derive(Default)]
struct ReleaseBatch {
    opened: Vec<(ReserveRelease, &'static str)>,
    vanished: Vec<String>,
    next: Option<u64>,
}

#[derive(Clone, Copy)]
struct ReleaseContext<'a> {
    now: u64,
    policy: ReserveRecoveryPolicy,
    urgent: bool,
    ready_proof: Option<&'a super::super::base::BalanceCertificate>,
}

struct ReserveSlot {
    pool: String,
    wallet: String,
    kind: String,
    generation: i64,
}

#[derive(Clone, Copy)]
pub(crate) struct ReserveRecoveryPolicy {
    pub timeout: u64,
    pub max_unresolved: u32,
}

struct OccupiedReserve {
    slot: ReserveSlot,
    job: String,
    operation: Option<String>,
    started_at: Option<u64>,
    provider_observed_at: Option<u64>,
    ready: bool,
    address: Option<String>,
    balance: Option<U256>,
}

impl OccupiedReserve {
    fn stall_started(&self, now: u64) -> u64 {
        self.started_at.or(self.provider_observed_at).unwrap_or(now)
    }

    fn stall_due(&self, started: u64, policy: ReserveRecoveryPolicy) -> u64 {
        started.saturating_add(policy.timeout)
    }
}

pub(super) struct ReserveStall {
    pub(super) job: String,
    pub(super) operation: String,
    pub(super) aged: bool,
    pub(super) release_available: bool,
}

fn retain_and_vacate(db: &rusqlite::Transaction<'_>, slot: &ReserveSlot) -> Result<()> {
    let next = slot
        .generation
        .checked_add(1)
        .context("reserve_generation_overflow")?;
    ensure!(
        db.execute(
            "UPDATE wallets SET role='RETAINED' WHERE id=?1 AND pool_id=?2 AND role IN ('ALLOCATED','READY')",
            params![slot.wallet, slot.pool],
        )? == 1,
        "reserve wallet role or owner changed"
    );
    ensure!(
        db.execute(
            "UPDATE reserve_claims SET wallet_id=NULL,generation=?5 WHERE pool_id=?1 AND slot=?2
            AND wallet_id=?3 AND generation=?4 AND enabled=1",
            params![slot.pool, slot.kind, slot.wallet, slot.generation, next],
        )? == 1,
        "reserve claim changed"
    );
    Ok(())
}

fn insert_release(
    tx: &rusqlite::Transaction<'_>,
    slot: &ReserveSlot,
    receipt: &ReserveRelease,
    prior_credit: bool,
) -> Result<()> {
    retain_and_vacate(tx, slot)?;
    tx.execute(
        "INSERT INTO reserve_releases(operation_id,job_id,kind,prior_credit)
         VALUES (?1,?2,?3,?4)",
        params![
            receipt.operation_id,
            receipt.job_id,
            receipt.kind,
            i64::from(prior_credit),
        ],
    )?;
    Ok(())
}

fn occupied_reserves(db: &Connection, pool: &str) -> Result<Vec<OccupiedReserve>> {
    let mut query = db.prepare(
        "SELECT c.wallet_id,c.slot,c.generation,f.id,h.started_at,
            (SELECT MIN(observed) FROM (
                 SELECT j.provider_observed_at AS observed FROM funding_progress j WHERE j.job_id=f.id
                 UNION ALL SELECT r.provider_observed_at FROM funding_recovery r
                 WHERE r.job_id=f.id
                   AND NOT EXISTS(SELECT 1 FROM funding_quote_refreshes q
                                  WHERE q.operation_id=r.operation_id)
             ) WHERE typeof(observed)='integer' AND observed>=0),
            w.role='READY',w.address,w.balance,p_cur.operation_id
         FROM reserve_claims c
         JOIN pools p ON p.id=c.pool_id
         JOIN wallets w ON w.id=c.wallet_id AND w.pool_id=c.pool_id
         JOIN funding_jobs f ON f.wallet_id=w.id AND f.pool_id=c.pool_id
            AND f.allocation_kind=c.slot AND f.claim_generation=c.generation
         LEFT JOIN funding_health h ON h.job_id=f.id
         LEFT JOIN funding_progress p_cur ON p_cur.job_id=f.id
         WHERE c.pool_id=?1 AND p.enabled=1 AND p.payment_limit IS NOT NULL
            AND c.enabled=1 AND (
                (w.role='ALLOCATED' AND f.readiness_requirement IS NULL)
                OR (w.role='READY' AND f.readiness_requirement IS NOT NULL
                    AND NOT EXISTS(SELECT 1 FROM payment_attempts a
                                   WHERE a.wallet_id=w.id AND a.state!='RESOLVED'))
            )
         ORDER BY c.slot DESC",
    )?;
    Ok(query
        .query_map([pool], |row| {
            let (Some(wallet), Some(kind), Some(generation), Some(job)) = (
                row.get_ref(0)?.as_str().ok(),
                row.get_ref(1)?.as_str().ok(),
                row.get_ref(2)?.as_i64().ok(),
                row.get_ref(3)?.as_str().ok(),
            ) else {
                return Ok(None);
            };
            Ok(Some(OccupiedReserve {
                slot: ReserveSlot {
                    pool: pool.to_owned(),
                    wallet: wallet.to_owned(),
                    kind: kind.to_owned(),
                    generation,
                },
                job: job.to_owned(),
                operation: row.get_ref(9)?.as_str().ok().map(str::to_owned),
                started_at: row
                    .get::<_, i64>(4)
                    .ok()
                    .and_then(|value| u64::try_from(value).ok()),
                provider_observed_at: row
                    .get::<_, Option<i64>>(5)?
                    .and_then(|value| u64::try_from(value).ok()),
                ready: row.get(6)?,
                address: row.get_ref(7)?.as_str().ok().map(str::to_owned),
                balance: advisory_balance(row, 8)?,
            }))
        })?
        .filter_map(|row| row.transpose())
        .collect::<rusqlite::Result<_>>()?)
}

// Root the lookup in the exact current slot, not historical completions.
const BLOCKED_SLOT: &str = "SELECT f.id FROM reserve_claims c JOIN pools p ON p.id=c.pool_id JOIN wallets w ON w.id=c.wallet_id AND w.pool_id=c.pool_id JOIN funding_jobs f ON f.wallet_id=w.id AND f.pool_id=c.pool_id AND f.allocation_kind=c.slot AND f.claim_generation=c.generation WHERE c.pool_id=?1 AND c.slot=?2 AND p.enabled=1 AND c.enabled=1 AND w.role='ALLOCATED' AND f.readiness_requirement IS NULL";
const COMPLETED_WITHOUT_CREDIT: &str = " AND f.completion_outcome IS NOT NULL";

fn blocked_job(db: &Connection, pool: &str, slot: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            &format!("{BLOCKED_SLOT}{COMPLETED_WITHOUT_CREDIT}"),
            params![pool, slot],
            |r| Ok(r.get_ref(0)?.as_str().ok().map(str::to_owned)),
        )
        .optional()?
        .flatten())
}

pub(super) fn reported_blocked_job(
    db: &Connection,
    pool: &str,
    slot: &str,
) -> Result<Option<String>> {
    let completion = if scheduling::facts_layout_installed(db)? {
        COMPLETED_WITHOUT_CREDIT
    } else {
        " AND f.state='COMPLETE'"
    };
    Ok(db
        .query_row(
            &format!("{BLOCKED_SLOT}{completion}"),
            params![pool, slot],
            |row| row.get(0),
        )
        .optional()?)
}

impl Store {
    /// Release only the still-bound reserve generation. The receipt owns the
    /// displaced job and never grants permission to modify a successor.
    pub(crate) fn release_reserve(
        &mut self,
        operation: &str,
    ) -> Result<(ReserveRelease, String, &'static str)> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        ensure!(
            !is_direct_operation(&tx, operation)?,
            "operation belongs to a direct swap"
        );
        let job = funding::operation_job(&tx, operation)?
            .context("operation does not belong to a managed funding job")?;
        let name = tx
            .query_row(
                "SELECT p.name FROM funding_jobs f JOIN pools p ON p.id=f.pool_id WHERE f.id=?1",
                [&job],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .context("managed funding job or wallet group missing")?;
        if let Some(mut receipt) = read_job_release(&tx, &job)? {
            ensure!(
                funding::operation_job(&tx, &receipt.operation_id)?.as_deref()
                    == Some(job.as_str())
                    && !is_direct_operation(&tx, &receipt.operation_id)?,
                "reserve release operation owner does not match"
            );
            let status = if receipt.kind == "automatic" {
                tx.execute(
                    "UPDATE reserve_releases SET kind='manual' WHERE job_id=?1",
                    [&job],
                )?;
                receipt.kind = "manual".to_owned();
                "acknowledged"
            } else {
                "already_released"
            };
            tx.commit()?;
            return Ok((receipt, name, status));
        }
        let (slot, ready) = tx
            .query_row(
                "SELECT c.pool_id,c.wallet_id,c.slot,c.generation,w.role='READY'
                         AND f.readiness_requirement IS NOT NULL
                 FROM funding_jobs f
                 JOIN reserve_claims c ON c.pool_id=f.pool_id AND c.slot=f.allocation_kind
                     AND c.wallet_id=f.wallet_id AND c.generation=f.claim_generation
                 JOIN wallets w ON w.id=c.wallet_id AND w.pool_id=c.pool_id
                 WHERE f.id=?1 AND c.enabled=1 AND w.role IN ('ALLOCATED','READY')",
                [&job],
                |row| {
                    Ok((
                        ReserveSlot {
                            pool: row.get(0)?,
                            wallet: row.get(1)?,
                            kind: row.get(2)?,
                            generation: row.get(3)?,
                        },
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .optional()?
            .context("funding job has no matching enabled reserve slot")?;
        let receipt = ReserveRelease {
            operation_id: operation.to_owned(),
            job_id: job,
            kind: "manual".to_owned(),
        };
        insert_release(&tx, &slot, &receipt, ready)?;
        tx.commit()?;
        self.notify_capacity_changed(&slot.pool);
        self.funding_changes.notify_one();
        Ok((receipt, name, "released"))
    }

    pub(super) fn repair_damaged_ready_reserves(&mut self, name: &str, pool: &str) -> Result<()> {
        if self.funding_permits.is_some()
            || self.funding_restriction != super::super::restriction::FundingRestriction::Ordinary
        {
            return Ok(());
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let mut repaired = Vec::new();
        for reserve in occupied_reserves(&tx, pool)? {
            if !reserve.ready {
                continue;
            }
            let Some(reason) = self.managed_signer_failure(
                pool,
                &reserve.slot.wallet,
                reserve.address.as_deref(),
            )?
            else {
                continue;
            };
            let credited = reserve.balance.is_some_and(|value| value > U256::ZERO);
            match self.stalled_reserve_attempt(&reserve.job, credited) {
                Ok(None) if !self.reserve_source_work_pending(&reserve.job)? => {}
                Ok(_) => continue,
                Err(error) if scheduling::is_local_funding_error(&error) => continue,
                Err(error) => return Err(error),
            }
            retain_and_vacate(&tx, &reserve.slot)?;
            repaired.push((reserve.slot, reserve.operation.unwrap_or_default(), reason));
        }
        tx.commit()?;
        if !repaired.is_empty() {
            self.notify_capacity_changed(pool);
            self.funding_changes.notify_one();
        }
        for (slot, operation, reason) in repaired {
            tracing::warn!(wallet=name, wallet_id=%slot.wallet, operation, reason,
                category="damaged_ready_signer",
                "A funded reserve was released because its signer could not be opened or did not match the saved address. Serving can fund a fresh reserve and the original wallet remains retained");
        }
        Ok(())
    }

    /// A blocked reserve opens one normal refill opportunity. Return the next
    /// age threshold so a still group can wake without polling for stalls.
    pub(super) fn release_stalled_reserves(
        &mut self,
        name: &str,
        pool: &str,
        now: u64,
        policy: ReserveRecoveryPolicy,
    ) -> Result<Option<u64>> {
        self.release_reserves(name, pool, now, policy, None)
    }

    pub(super) fn publish_reserve_probe(
        &mut self,
        pool: &str,
        wallet: &str,
        view: super::super::base::ChainView,
    ) -> Result<U256> {
        let proof = view.balance_certificates.get(wallet).cloned();
        let published = self.commit_scoped_view(pool, view, false, ScopedBalance::Latest)?;
        let value = published
            .balance_certificates
            .get(wallet)
            .map(|certificate| certificate.observation().latest.amount)
            .or_else(|| published.balances.get(wallet).copied())
            .context("reserve probe balance missing")?;
        if let Some(proof) = proof
            && proof.observation().remainder() == U256::ZERO
            && published
                .balance_certificates
                .get(wallet)
                .map(|cert| cert.observation())
                == Some(proof.observation())
            && let Some((name, policy)) = self.reserve_recovery_policies.get(pool).cloned()
            && self
                .release_reserves(
                    &name,
                    pool,
                    super::super::base::now()?,
                    policy,
                    Some(&proof),
                )?
                .is_some()
        {
            self.funding_changes.notify_one();
        }
        Ok(value)
    }

    fn cached_zero_ready_proof(&self, db: &Connection, wallet: &str) -> Result<bool> {
        let Some((_, certificate)) = self.evidence_cache.get(wallet) else {
            return Ok(false);
        };
        match evidence::check_balance(db, self.evidence_namespace, certificate) {
            Ok(support) => Ok(support.observation.remainder() == U256::ZERO),
            Err(error) if error.is::<crate::rotation::base::evidence::EvidenceFailure>() => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn stall_for_reserve(
        &self,
        reserve: &OccupiedReserve,
        credited: bool,
    ) -> Result<ReserveAttemptState> {
        match self.stalled_reserve_attempt(&reserve.job, credited) {
            Ok(Some((operation, reason))) => Ok(ReserveAttemptState::Stalled { operation, reason }),
            Ok(None) => Ok(ReserveAttemptState::Closed),
            // Liveness policy: a locally unreadable funding row on an occupied
            // slot still routes through bounded automatic detachment with a
            // corruption warning rather than bricking the group.
            Err(error) if scheduling::is_local_funding_error(&error) => {
                Ok(match reserve.operation.clone() {
                    Some(operation) => ReserveAttemptState::Stalled {
                        operation,
                        reason: "corrupt_funding_record",
                    },
                    None => ReserveAttemptState::UnreadableWithoutOperation,
                })
            }
            Err(error) => Err(error),
        }
    }

    fn reserve_stall_credit(
        &self,
        pool: &str,
        reserve: &OccupiedReserve,
        include_zero_ready: bool,
    ) -> Result<Option<bool>> {
        if reserve.ready {
            if self.usable_managed_signer(pool, &reserve.slot.wallet, reserve.address.as_deref())?
                && !(include_zero_ready && reserve.balance == Some(U256::ZERO))
            {
                return Ok(None);
            }
            Ok(Some(
                reserve.balance.is_some_and(|value| value > U256::ZERO),
            ))
        } else {
            Ok(Some(false))
        }
    }

    fn reserve_release_credit(
        &self,
        tx: &rusqlite::Transaction<'_>,
        pool: &str,
        reserve: &OccupiedReserve,
        ready_proof: Option<&super::super::base::BalanceCertificate>,
    ) -> Result<Option<(bool, bool)>> {
        match (reserve.ready, ready_proof) {
            (true, Some(proof)) if proof.observation().wallet == reserve.slot.wallet => {
                evidence::check_balance(tx, self.evidence_namespace, proof)?;
                Ok(Some((false, true)))
            }
            (true, None)
                if reserve.balance == Some(U256::ZERO)
                    && self.usable_managed_signer(
                        pool,
                        &reserve.slot.wallet,
                        reserve.address.as_deref(),
                    )?
                    && self.cached_zero_ready_proof(tx, &reserve.slot.wallet)? =>
            {
                Ok(Some((false, true)))
            }
            (_, None) => Ok(self
                .reserve_stall_credit(pool, reserve, false)?
                .map(|credited| (credited, false))),
            _ => Ok(None),
        }
    }

    fn try_release_reserve(
        &self,
        tx: &rusqlite::Transaction<'_>,
        reserve: OccupiedReserve,
        ctx: ReleaseContext<'_>,
        batch: &mut ReleaseBatch,
    ) -> Result<()> {
        let pool = reserve.slot.pool.as_str();
        let Some((credited, zero_proved)) =
            self.reserve_release_credit(tx, pool, &reserve, ctx.ready_proof)?
        else {
            return Ok(());
        };
        let (operation, reason) = match self.stall_for_reserve(&reserve, credited)? {
            ReserveAttemptState::Stalled { operation, reason } => (operation, reason),
            ReserveAttemptState::Closed => {
                if reserve.ready
                    && zero_proved
                    && !self.reserve_source_work_pending(&reserve.job)?
                {
                    retain_and_vacate(tx, &reserve.slot)?;
                    batch.vanished.push(reserve.slot.wallet);
                }
                return Ok(());
            }
            ReserveAttemptState::UnreadableWithoutOperation => return Ok(()),
        };
        if !ctx.urgent {
            return Ok(());
        }
        let started = reserve.stall_started(ctx.now);
        if reserve.started_at.is_none() {
            health::persist_stall_start(tx, &reserve.job, started)?;
        }
        let due = reserve.stall_due(started, ctx.policy);
        if due > ctx.now {
            batch.next = Some(batch.next.map_or(due, |previous: u64| previous.min(due)));
            return Ok(());
        }
        if ctx.policy.max_unresolved == 0
            || !self.reserve_release_available(pool, ctx.policy.max_unresolved)?
        {
            return Ok(());
        }
        let receipt = ReserveRelease {
            operation_id: operation,
            job_id: reserve.job,
            kind: "automatic".to_owned(),
        };
        insert_release(tx, &reserve.slot, &receipt, reserve.ready)?;
        batch.opened.push((receipt, reason));
        Ok(())
    }

    fn release_reserves(
        &mut self,
        name: &str,
        pool: &str,
        now: u64,
        policy: ReserveRecoveryPolicy,
        ready_proof: Option<&super::super::base::BalanceCertificate>,
    ) -> Result<Option<u64>> {
        if self.funding_permits.is_some()
            || self.funding_restriction != super::super::restriction::FundingRestriction::Ordinary
        {
            return Ok(None);
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let urgent = self.refill_wallet_health(pool)?.0 == RefillTier::Urgent;
        if !urgent && ready_proof.is_none() {
            return Ok(None);
        }
        let ctx = ReleaseContext {
            now,
            policy,
            urgent,
            ready_proof,
        };
        let mut batch = ReleaseBatch::default();
        for reserve in occupied_reserves(&tx, pool)? {
            self.try_release_reserve(&tx, reserve, ctx, &mut batch)?;
        }
        tx.commit()?;
        if !batch.opened.is_empty() || !batch.vanished.is_empty() {
            self.notify_capacity_changed(pool);
            self.funding_changes.notify_one();
        }
        for wallet in batch.vanished {
            tracing::warn!(wallet=name, wallet_id=%wallet, category="ready_reserve_credit_vanished",
                "A reserve's Base credit disappeared and its original swap has closed. Serving can fund a fresh reserve while the original wallet remains retained");
        }
        for (receipt, reason) in batch.opened {
            if reason == "corrupt_funding_record" {
                tracing::warn!(wallet=name, operation=%receipt.operation_id, reason,
                    category="reserve_corrupt_funding_released",
                    "A reserve slot was released after a local funding record could not be decoded, which may indicate wallet database corruption. Inspect wallet status and storage health; serving can fund a fresh reserve up to the configured stalled-swap limit while the original wallet remains retained");
            } else {
                tracing::warn!(wallet=name, operation=%receipt.operation_id, reason,
                    category="reserve_stall_released",
                    "A stalled swap was released from its reserve slot. Serving can fund a fresh reserve while the original swap remains under observation");
            }
        }
        Ok(batch.next)
    }

    pub(super) fn reserve_probe_needed(&self, pool: &str, wallet: &str) -> Result<bool> {
        let candidate: Option<(Option<String>, Option<U256>, bool)> = self
            .db
            .query_row(
                "SELECT w.address,w.balance,w.refresh_pending!=0 FROM funding_jobs f
                 JOIN wallets w ON w.id=f.wallet_id AND w.pool_id=f.pool_id
                 JOIN pools p ON p.id=f.pool_id
                 WHERE f.pool_id=?1 AND w.id=?2 AND p.enabled=1
                   AND p.payment_limit IS NOT NULL AND w.role='READY'
                   AND f.readiness_requirement IS NOT NULL
                   AND EXISTS(SELECT 1 FROM reserve_claims c WHERE c.pool_id=f.pool_id
                              AND c.slot=f.allocation_kind AND c.generation=f.claim_generation
                              AND c.wallet_id=w.id AND c.enabled=1)
                   AND NOT EXISTS(SELECT 1 FROM payment_attempts a
                                  WHERE a.wallet_id=w.id AND a.state!='RESOLVED')",
                params![pool, wallet],
                |row| {
                    Ok((
                        row.get_ref(0)?.as_str().ok().map(str::to_owned),
                        balances::advisory_balance(row, 1)?,
                        row.get(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((address, balance, refresh_pending)) = candidate else {
            return Ok(false);
        };
        if !self.usable_managed_signer(pool, wallet, address.as_deref())? {
            return Ok(false);
        }
        if balance == Some(U256::ZERO)
            && !refresh_pending
            && !self.deferred_balance_refreshes.contains(wallet)
            && self.cached_zero_ready_proof(&self.db, wallet)?
        {
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn reserve_probe_query(
        &self,
        pool: &str,
        wallet: &str,
        probe_ready: bool,
    ) -> Result<Option<super::super::base::ChainQuery>> {
        let ready_needed = probe_ready
            && self.reserve_recovery_policies.contains_key(pool)
            && self.needs_ready_probe(pool)?;
        if ready_needed && self.reserve_probe_needed(pool, wallet)? {
            return Ok(Some(self.scoped_chain_query(
                pool,
                vec![wallet.to_owned()],
                Vec::new(),
            )?));
        }
        Ok(None)
    }

    fn reserve_release_available(&self, pool: &str, maximum: u32) -> Result<bool> {
        // A receipt without its job binding can still own an unresolved
        // delivery. Count it where ownership cannot narrow the bound to a group.
        let mut query = self.db.prepare(
            "SELECT f.id,(m.prior_credit=0 AND f.readiness_requirement IS NOT NULL)
             FROM reserve_releases m LEFT JOIN funding_jobs f ON f.id=m.job_id
             WHERE m.kind='automatic' AND (f.pool_id=?1 OR f.rowid IS NULL)",
        )?;
        let mut open = 0;
        for row in query.query_map([pool], |row| {
            Ok((
                row.get_ref(0)?.as_str().ok().map(str::to_owned),
                row.get::<_, bool>(1)?,
            ))
        })? {
            let (job, credited) = row?;
            if credited {
                continue;
            }
            let unresolved = match job
                .as_deref()
                .map(|job| self.stalled_reserve_attempt(job, false))
                .transpose()
            {
                Ok(None) => true,
                Ok(Some(stall)) => stall.is_some(),
                Err(error) if scheduling::is_local_funding_error(&error) => true,
                Err(error) => return Err(error),
            };
            if unresolved {
                open += 1;
                if open >= maximum {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub(super) fn reserve_stalls(&self, pool: &str, now: u64) -> Result<Vec<ReserveStall>> {
        let Some((_, policy)) = self.reserve_recovery_policies.get(pool) else {
            return Ok(Vec::new());
        };
        let mut stalls = Vec::new();
        for reserve in occupied_reserves(&self.db, pool)? {
            let Some(credited) = self.reserve_stall_credit(pool, &reserve, true)? else {
                continue;
            };
            let ReserveAttemptState::Stalled { operation, .. } =
                self.stall_for_reserve(&reserve, credited)?
            else {
                continue;
            };
            let started = reserve.stall_started(now);
            let aged = now >= reserve.stall_due(started, *policy);
            stalls.push(ReserveStall {
                job: reserve.job,
                operation,
                aged,
                release_available: policy.max_unresolved > 0
                    && self.funding_permits.is_none()
                    && self.reserve_release_available(pool, policy.max_unresolved)?,
            });
        }
        Ok(stalls)
    }

    /// One startup notice per blocked current slot; polling does not repeat it.
    pub(crate) fn report_blocked_reserves(&self, name: &str) -> Result<()> {
        let pool: Option<String> = self
            .db
            .query_row(
                "SELECT id FROM pools WHERE name=?1 AND enabled=1",
                [name],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(pool) = pool {
            for kind in [AllocationKind::Small, AllocationKind::Large] {
                if let Some(job) = blocked_job(&self.db, &pool, kind.as_str())? {
                    tracing::info!(
                        wallet = name,
                        slot = kind.as_str(),
                        job_id = job,
                        "Completed funding still occupies an uncredited reserve; awaiting automatic replacement checks, including original Zcash source ownership; existing wallets remain usable"
                    );
                }
            }
        }
        Ok(())
    }
    pub(super) fn replaceable_blocked_job(&self, pool: &str, slot: &str) -> Result<Option<String>> {
        let Some(job) = blocked_job(&self.db, pool, slot)? else {
            return Ok(None);
        };
        let replaceable = match self.stalled_reserve_attempt(&job, false) {
            Ok(None) => !self.reserve_source_work_pending(&job)?,
            Ok(Some(_)) => false,
            Err(error) if scheduling::is_local_funding_error(&error) => false,
            Err(error) => return Err(error),
        };
        Ok(replaceable.then_some(job))
    }

    /// Automatic funding may replace inventory, never replay a completed job.
    /// An interrupted pass can leave a vacancy; ordinary allocation fills it.
    pub(super) fn replace_completed_reserve(
        &mut self,
        pool: &str,
        kind: AllocationKind,
    ) -> Result<()> {
        self.funding_restriction
            .require_new_funding("capacity_allocation")?;
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let Some(job) = self.replaceable_blocked_job(pool, kind.as_str())? else {
            return Ok(());
        };
        let (wallet, generation): (String, i64) = tx.query_row(
            "SELECT wallet_id,claim_generation FROM funding_jobs WHERE id=?1",
            [&job],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        retain_and_vacate(
            &tx,
            &ReserveSlot {
                pool: pool.to_owned(),
                wallet,
                kind: kind.as_str().to_owned(),
                generation,
            },
        )?;
        tx.commit()?;
        self.notify_capacity_changed(pool);
        tracing::info!(
            pool_id = pool,
            slot = kind.as_str(),
            job_id = job,
            "Completed funding left an uncredited reserve; old wallet and financial history retained; a fresh reserve will be allocated automatically"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "reserve_replacement_tests.rs"]
mod tests;
