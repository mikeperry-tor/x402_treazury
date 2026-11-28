//! Capacity roles and exact reserve ownership. All mutation helpers run inside
//! the serialized store owner's transaction; none performs network I/O.
use super::*;
use crate::rotation::config::ReservesConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AllocationKind {
    Small,
    Large,
}
impl AllocationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Large => "large",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaymentOwnership {
    pub role: String,
    pub slot: Option<String>,
    pub claim_generation: Option<i64>,
    pub payment_limit: U256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FundingClaim {
    pub target: U256,
    pub maximum_output: U256,
}

const CURRENT_FUNDING_CLAIM: &str = "SELECT c.target,c.maximum_output FROM funding_jobs f JOIN wallets w ON w.id=f.wallet_id AND w.pool_id=f.pool_id JOIN pools p ON p.id=w.pool_id JOIN reserve_claims c ON c.pool_id=p.id AND c.slot=f.allocation_kind WHERE f.id=?1 AND p.enabled=1 AND p.payment_limit IS NOT NULL AND c.enabled=1 AND f.readiness_requirement IS NULL AND f.completion_outcome IS NULL AND (c.wallet_id=f.wallet_id AND c.generation=f.claim_generation)";

pub(super) fn funding_claim_present(db: &Connection, job: &str) -> Result<bool> {
    Ok(db.query_row(
        &format!("SELECT EXISTS({CURRENT_FUNDING_CLAIM})"),
        [job],
        |r| r.get(0),
    )?)
}

/// Current authority for accepting a quote or entering preparation. Accepted
/// prepared work uses its original capability instead of this new-work predicate.
pub(super) fn current_funding_claim(db: &Connection, job: &str) -> Result<Option<FundingClaim>> {
    let row: Option<(String, String)> = db
        .query_row(CURRENT_FUNDING_CLAIM, [job], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    row.map(|(target, maximum)| {
        Ok(FundingClaim {
            target: amount(&target)?,
            maximum_output: amount(&maximum)?,
        })
    })
    .transpose()
}

/// Shared eligibility predicate for selection and the final signing commit.
/// Stored configuration is authoritative, including an explicitly unlimited cap.
pub(super) fn payment_ownership(
    db: &Connection,
    pool: &str,
    wallet: &str,
) -> Result<Option<PaymentOwnership>> {
    type OwnershipRow = (bool, Option<String>, String, Option<String>, Option<i64>);
    let row: Option<OwnershipRow> = db.query_row(
        "SELECT p.enabled,p.payment_limit,w.role,c.slot,c.generation FROM wallets w JOIN pools p ON p.id=w.pool_id LEFT JOIN funding_jobs f ON f.wallet_id=w.id LEFT JOIN reserve_claims c ON c.pool_id=w.pool_id AND c.wallet_id=w.id AND c.enabled=1 AND c.slot=f.allocation_kind AND c.generation=f.claim_generation WHERE w.id=?1 AND p.id=?2",
        params![wallet,pool], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
    let Some((enabled, limit, role, slot, generation)) = row else {
        return Ok(None);
    };
    let Some(limit) = limit else { return Ok(None) };
    if !enabled
        || !matches!(role.as_str(), "ACTIVE" | "RETAINED" | "READY")
        || (role == "READY" && slot.is_none())
    {
        return Ok(None);
    }
    Ok(Some(PaymentOwnership {
        role,
        slot,
        claim_generation: generation,
        payment_limit: amount(&limit).context(MalformedPaymentLimit)?,
    }))
}

#[derive(Debug)]
pub(super) struct MalformedPaymentLimit;
impl std::fmt::Display for MalformedPaymentLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid atomic amount")
    }
}
impl std::error::Error for MalformedPaymentLimit {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ConsumedReserve {
    pub slot: String,
    pub generation: i64,
    pub next_generation: i64,
}

/// Invoke only inside the authorization journal transaction, after its admission
/// predicates. An unsigned selection must never call this helper.
pub(super) fn consume_reserve(
    db: &Connection,
    pool: &str,
    wallet: &str,
) -> Result<Option<ConsumedReserve>> {
    let ownership = payment_ownership(db, pool, wallet)?.context("payment_wallet_ineligible")?;
    if ownership.role != "READY" {
        return Ok(None);
    }
    promote_ready(db, pool, wallet, ownership).map(Some)
}

/// Shared atomic role/claim mechanics. Caller owns an immediate transaction and
/// establishes either journal admission or the background promotion predicates.
pub(super) fn promote_ready(
    db: &Connection,
    pool: &str,
    wallet: &str,
    ownership: PaymentOwnership,
) -> Result<ConsumedReserve> {
    ensure!(ownership.role == "READY", "reserve_role_conflict");
    let slot = ownership.slot.context("reserve_claim_missing")?;
    let generation = ownership
        .claim_generation
        .context("reserve_claim_missing")?;
    let next_generation = generation
        .checked_add(1)
        .context("reserve_generation_overflow")?;
    ensure!(db.execute("UPDATE reserve_claims SET wallet_id=NULL,generation=?5 WHERE pool_id=?1 AND slot=?2 AND wallet_id=?3 AND generation=?4 AND enabled=1",params![pool,slot,wallet,generation,next_generation])? == 1,"reserve_claim_conflict");
    db.execute(
        "UPDATE wallets SET role='RETAINED' WHERE pool_id=?1 AND role='ACTIVE'",
        [pool],
    )?;
    ensure!(
        db.execute(
            "UPDATE wallets SET role='ACTIVE' WHERE id=?1 AND pool_id=?2 AND role='READY'",
            params![wallet, pool]
        )? == 1,
        "reserve_role_conflict"
    );
    Ok(ConsumedReserve {
        slot,
        generation,
        next_generation,
    })
}

/// Shared role publication after immutable destination readiness has been
/// recorded in this transaction. Reports whether a usable reserve becomes READY.
pub(super) fn publish_funded_role(db: &Connection, wallet: &str) -> Result<bool> {
    let (wallet,pool,kind,generation,role,ready,usable): (String,String,String,i64,String,bool,bool) = db.query_row(
        "SELECT w.id,w.pool_id,f.allocation_kind,f.claim_generation,w.role,f.readiness_requirement IS NOT NULL,w.address,w.balance FROM funding_jobs f JOIN wallets w ON w.id=f.wallet_id WHERE f.wallet_id=?1",
        [wallet], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,super::early_rotation::valid_address(r.get_ref(6)?) && r.get_ref(7)?.as_str().ok().and_then(|value| amount(value).ok()).is_some_and(|balance| balance > U256::ZERO))))?;
    ensure!(ready, "destination_readiness_missing");
    // Repeat completion cannot restore consumed inventory or overwrite retirement.
    if role != "ALLOCATED" {
        return Ok(false);
    }
    let claim: Option<(bool,i64)> = db.query_row("SELECT c.enabled=1 AND p.enabled=1,c.generation FROM reserve_claims c JOIN pools p ON p.id=c.pool_id WHERE c.pool_id=?1 AND c.slot=?2 AND c.wallet_id=?3",params![pool,kind,wallet],|r| Ok((r.get(0)?,r.get(1)?))).optional()?;
    let (enabled, current) = claim.context("funded_reserve_claim_missing")?;
    ensure!(current == generation, "funded_reserve_claim_conflict");
    let next_role = if enabled {
        "READY"
    } else {
        let next = current
            .checked_add(1)
            .context("reserve_generation_overflow")?;
        db.execute("UPDATE reserve_claims SET wallet_id=NULL,generation=?4 WHERE pool_id=?1 AND slot=?2 AND wallet_id=?3",params![pool,kind,wallet,next])?;
        "RETAINED"
    };
    let updated = db.execute(
        "UPDATE wallets SET role=?2 WHERE id=?1 AND role='ALLOCATED'",
        params![wallet, next_role],
    )?;
    Ok(enabled && usable && updated != 0)
}

/// Reopen-only slot configuration changes affect new work. Incomplete allocations
/// preserve their wallet, generation, original allocation floor and recovery history.
pub(super) fn configure_reserves(
    db: &Connection,
    pool: &str,
    reserves: &ReservesConfig,
    limit: Option<U256>,
) -> Result<()> {
    for (slot, config) in [
        ("small", Some(reserves.small_policy(limit)?)),
        ("large", reserves.large_policy()?),
    ] {
        if let Some(config) = config {
            db.execute("INSERT INTO reserve_claims(pool_id,slot,enabled,target,maximum_output) VALUES (?1,?2,1,?3,?4) ON CONFLICT(pool_id,slot) DO UPDATE SET enabled=1,target=excluded.target,maximum_output=excluded.maximum_output",params![pool,slot,config.minimum().to_string(),config.maximum().to_string()])?;
        } else {
            let ready: Option<(String,i64)>=db.query_row("SELECT c.wallet_id,c.generation FROM reserve_claims c JOIN wallets w ON w.id=c.wallet_id WHERE c.pool_id=?1 AND c.slot=?2 AND w.role='READY'",params![pool,slot],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            if let Some((wallet, generation)) = ready {
                let next = generation
                    .checked_add(1)
                    .context("reserve_generation_overflow")?;
                db.execute("UPDATE wallets SET role='RETAINED' WHERE id=?1", [&wallet])?;
                db.execute("UPDATE reserve_claims SET wallet_id=NULL,generation=?3 WHERE pool_id=?1 AND slot=?2",params![pool,slot,next])?;
            }
            db.execute(
                "UPDATE reserve_claims SET enabled=0 WHERE pool_id=?1 AND slot=?2",
                params![pool, slot],
            )?;
        }
    }
    Ok(())
}

/// Disputes remain on the historical retirement record. Neither a changed proof
/// nor a repair annotation reactivates a retired signer or authorizes funding.
pub(super) fn dispute_support(
    db: &Connection,
    wallet: &str,
    hash: &str,
    reason: &str,
) -> Result<()> {
    ensure!(
        matches!(reason, "chain_repair_required" | "evidence_repair_required"),
        "invalid retirement dispute reason"
    );
    db.execute("UPDATE wallet_retirements SET disputed=?3 WHERE wallet_id=?1 AND (confirmed_hash=?2 OR latest_hash=?2 OR checkpoint_hash=?2)",params![wallet,hash,reason])?;
    Ok(())
}
pub(super) fn dispute_endpoint_support(db: &Connection, endpoint: &str) -> Result<()> {
    db.execute(
        "UPDATE wallet_retirements SET disputed='evidence_repair_required' WHERE endpoint=?1",
        [endpoint],
    )?;
    Ok(())
}

fn validate_group_name(name: &str) -> Result<()> {
    ensure!(
        regex::Regex::new("^[a-z][a-z0-9_]*$")?.is_match(name),
        "invalid pool name"
    );
    Ok(())
}

impl Store {
    /// Change a lookup name while preserving the durable group and all its work.
    pub fn rename_capacity_group(&mut self, old: &str, new: &str) -> Result<String> {
        validate_group_name(old)?;
        validate_group_name(new)?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let id: String = tx
            .query_row("SELECT id FROM pools WHERE name=?1", [old], |r| r.get(0))
            .optional()?
            .context("source wallet group does not exist")?;
        if old != new {
            let occupied: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pools WHERE name=?1)",
                [new],
                |r| r.get(0),
            )?;
            ensure!(!occupied, "destination wallet group already exists");
            tx.execute("UPDATE pools SET name=?2 WHERE id=?1", params![id, new])?;
        }
        tx.commit()?;
        Ok(id)
    }
    /// Configuration creates the group and its declared empty slots only. The
    /// separate funding owner checks allocation authority for every vacancy.
    pub fn ensure_capacity_group(
        &mut self,
        name: &str,
        reserves: &ReservesConfig,
        limit: Option<U256>,
        retirement: u64,
    ) -> Result<String> {
        validate_group_name(name)?;
        reserves.validate()?;
        ensure!(
            retirement <= i64::MAX as u64,
            "retirement tolerance overflow"
        );
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row("SELECT id FROM pools WHERE name=?1", [name], |r| r.get(0))
            .optional()?;
        let id = existing.unwrap_or_else(|| Uuid::new_v4().to_string());
        tx.execute("INSERT INTO pools(id,name,payment_limit,retirement_tolerance) VALUES (?1,?2,?3,?4) ON CONFLICT(name) DO UPDATE SET enabled=1,payment_limit=excluded.payment_limit,retirement_tolerance=excluded.retirement_tolerance",params![id,name,limit.unwrap_or(U256::MAX).to_string(),retirement.to_string()])?;
        configure_reserves(&tx, &id, reserves, limit)?;
        tx.commit()?;
        Ok(id)
    }
    /// Same existing identity selection as payment, without role publication or allocation.
    pub(crate) fn documentation_address(&self, pool: &str) -> Result<String> {
        documentation_address(&self.db, pool)
    }

    /// Current unsigned identity availability, without publishing a retained role.
    /// The eventual payment must resolve identity and validate admission again.
    pub(crate) fn payment_identity_available(&self, pool: &str) -> Result<bool> {
        Ok(default_identity(&self.db, pool)?.is_some())
    }

    /// Diagnostic fact only: no nonretired wallet exists that observation could restore.
    /// A false identity lookup alone cannot establish this fact.
    pub(crate) fn payment_identity_requires_creation(&self, pool: &str) -> Result<bool> {
        let (exists, restorable): (bool, bool) = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pools WHERE id=?1), EXISTS(SELECT 1 FROM wallets WHERE pool_id=?1 AND role!='RETIRED')",
            [pool], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(exists, "missing capacity group");
        Ok(!restorable)
    }

    /// Initialize authority explicitly; migration never derives a payment cap
    /// from historical targets. None here is explicit unlimited, persisted as MAX.
    pub fn configure_capacity_group(
        &mut self,
        pool: &str,
        limit: Option<U256>,
        retirement: u64,
        reserves: &ReservesConfig,
    ) -> Result<()> {
        ensure!(
            retirement <= i64::MAX as u64,
            "retirement tolerance overflow"
        );
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure!(
            tx.execute(
                "UPDATE pools SET enabled=1,payment_limit=?2,retirement_tolerance=?3 WHERE id=?1",
                params![
                    pool,
                    limit.unwrap_or(U256::MAX).to_string(),
                    retirement.to_string()
                ]
            )? == 1,
            "missing capacity group"
        );
        configure_reserves(&tx, pool, reserves, limit)?;
        tx.commit()?;
        Ok(())
    }

    /// Fill one current vacancy. The funding owner calls small, large
    /// in that order, with independent commits so an obstructed slot cannot undo
    /// another allocation. Holdings and treasury forecasts are absent here.
    pub fn allocate_capacity_kind(
        &mut self,
        pool: &str,
        kind: AllocationKind,
        auto_fund: bool,
    ) -> Result<Option<String>> {
        ensure!(auto_fund, "automatic_funding_disabled");
        self.funding_restriction
            .require_new_funding("capacity_allocation")?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (enabled, name): (bool, String) = tx.query_row(
            "SELECT enabled=1 AND payment_limit IS NOT NULL,name FROM pools WHERE id=?1",
            [pool],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(enabled, "capacity_group_disabled");

        let slot = kind.as_str();
        let claim:Option<(i64,String,String)>=tx.query_row("SELECT generation,target,maximum_output FROM reserve_claims WHERE pool_id=?1 AND slot=?2 AND enabled=1 AND wallet_id IS NULL",params![pool,slot],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        let Some((generation, target, maximum)) = claim else {
            return Ok(None);
        };
        if !super::bootstrap::claim_selected(
            self.bootstrap_selection.as_ref(),
            &name,
            slot,
            generation,
        ) {
            return Ok(None);
        }
        let minimum = amount(&target).context(super::bootstrap::StartupInventoryError)?;
        let maximum = amount(&maximum).context(super::bootstrap::StartupInventoryError)?;
        ensure!(
            minimum > U256::ZERO && maximum >= minimum,
            super::bootstrap::StartupInventoryError
        );
        let last_sequence: Option<i64> = tx.query_row(
            "SELECT MAX(sequence) FROM wallets WHERE pool_id=?1",
            [pool],
            |r| r.get(0),
        )?;
        let sequence = last_sequence
            .unwrap_or(-1)
            .checked_add(1)
            .context(super::bootstrap::StartupInventoryError)?;
        let job = allocation_jobs(
            self.funding_permits.as_ref(),
            &tx,
            &self.id,
            pool,
            &[sequence],
        )?
        .remove(0);
        let wallet = allocate_claim(
            &tx,
            &self.key,
            &self.id,
            self.network,
            pool,
            sequence,
            &job,
            kind,
            generation,
            &target,
        )?;
        ensure!(tx.execute("UPDATE reserve_claims SET wallet_id=?4 WHERE pool_id=?1 AND slot=?2 AND generation=?3 AND wallet_id IS NULL AND enabled=1",params![pool,slot,generation,wallet])?==1,"reserve_claim_conflict");
        tx.commit()?;
        self.notify_capacity_changed(pool);
        Ok(Some(job))
    }
}

const ROLE_IDENTITY_SQL: &str = "SELECT w.id,w.role,w.address FROM wallets w JOIN pools p ON p.id=w.pool_id WHERE p.id=?1 AND p.enabled=1 AND p.payment_limit IS NOT NULL AND w.role=?2 ORDER BY w.sequence";
const READY_IDENTITY_SQL: &str = "SELECT w.id,w.role,w.address FROM wallets w JOIN reserve_claims c ON c.wallet_id=w.id WHERE w.pool_id=?1 AND w.role=?2 AND c.enabled=1 ORDER BY CASE c.slot WHEN 'small' THEN 0 ELSE 1 END,w.sequence";

#[derive(Debug)]
pub(super) struct MalformedWalletIdentity;
impl std::fmt::Display for MalformedWalletIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("wallet identity unavailable; malformed wallet address and no healthy eligible alternative")
    }
}
impl std::error::Error for MalformedWalletIdentity {}

/// Read-only default identity selection, also used by startup. A malformed
/// wallet cannot hide independent funded capacity; retain its diagnostic when
/// there is no eligible alternative. No balance acquisition or role change.
pub(super) fn default_identity(db: &Connection, pool: &str) -> Result<Option<(String, String)>> {
    let mut malformed_address = false;
    for role in ["ACTIVE", "RETAINED", "READY"] {
        let sql = if role == "READY" {
            READY_IDENTITY_SQL
        } else {
            ROLE_IDENTITY_SQL
        };
        let mut statement = db.prepare(sql)?;
        let mut rows = statement.query(params![pool, role])?;
        while let Some(row) = rows.next()? {
            let wallet: String = row.get(0)?;
            if payment_ownership(db, pool, &wallet)?.is_some() {
                let address = row.get_ref(2)?.as_str().ok();
                if address
                    .is_none_or(|address| address.parse::<alloy_primitives::Address>().is_err())
                {
                    malformed_address = true;
                    continue;
                }
                return Ok(Some((wallet, role.to_owned())));
            }
        }
    }
    ensure!(!malformed_address, MalformedWalletIdentity);
    Ok(None)
}

fn documentation_address(db: &Connection, pool: &str) -> Result<String> {
    let (wallet, _) = default_identity(db, pool)?
        .context("documentation wallet identity unavailable; no wallet was allocated")?;
    db.query_row(
        "SELECT address FROM wallets WHERE id=?1 AND pool_id=?2",
        params![wallet, pool],
        |r| r.get(0),
    )
    .map_err(Into::into)
}

#[cfg(test)]
pub(super) fn retire_with_support(
    db: &Connection,
    pool: &str,
    wallet: &str,
    support: &evidence::BalanceSupport,
    now: u64,
) -> Result<bool> {
    retire_with_verified_delivery(db, pool, wallet, support, now, || {
        funding::destination_obligation_pending(db, wallet)
    })
}

pub(super) fn retire_with_verified_delivery(
    db: &Connection,
    pool: &str,
    wallet: &str,
    support: &evidence::BalanceSupport,
    now: u64,
    delivery_pending: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    let observation = &support.observation;
    ensure!(
        observation.wallet == wallet,
        "retirement_evidence_binding_mismatch"
    );
    observation.validate()?;
    let (enabled,role,tolerance):(bool,String,Option<String>)=db.query_row("SELECT p.enabled,w.role,p.retirement_tolerance FROM wallets w JOIN pools p ON p.id=w.pool_id WHERE w.id=?1 AND p.id=?2",params![wallet,pool],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    let Some(tolerance) = tolerance else {
        return Ok(false);
    };
    let tolerance = amount(&tolerance)?;
    if !enabled || role != "RETAINED" || observation.remainder() > tolerance {
        return Ok(false);
    }
    let pending: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM payment_attempts WHERE wallet_id=?1 AND state!='RESOLVED')",
        [wallet],
        |r| r.get(0),
    )?;
    let owns_claim: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM reserve_claims WHERE wallet_id=?1 AND enabled=1)",
        [wallet],
        |r| r.get(0),
    )?;
    if pending || owns_claim || delivery_pending()? {
        return Ok(false);
    }
    ensure!(
        db.execute(
            "UPDATE wallets SET role='RETIRED' WHERE id=?1 AND pool_id=?2 AND role='RETAINED'",
            params![wallet, pool]
        )? == 1,
        "retirement_role_conflict"
    );
    db.execute("INSERT INTO wallet_retirements(wallet_id,pool_id,confirmed_amount,latest_amount,confirmed_height,confirmed_hash,latest_height,latest_hash,accepted_maximum,observed_bound,support,endpoint,checkpoint_hash,reason,recorded_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,'automatic',?14)",params![wallet,pool,observation.confirmed.amount.to_string(),observation.latest.amount.to_string(),i64::try_from(observation.confirmed.anchor.height)?,observation.confirmed.anchor.hash,i64::try_from(observation.latest.anchor.height)?,observation.latest.anchor.hash,tolerance.to_string(),observation.remainder().to_string(),serde_json::to_string(support)?,observation.endpoint,support.checkpoint.as_ref().map(|anchor|anchor.hash.as_str()),i64::try_from(now)?])?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn allocate_claim(
    db: &Connection,
    key: &[u8; 32],
    treasury: &str,
    network: TreasuryNetwork,
    pool: &str,
    sequence: i64,
    job: &str,
    kind: AllocationKind,
    generation: i64,
    target: &str,
) -> Result<String> {
    let signer = EvmSigner::random();
    let wallet = Uuid::new_v4().to_string();
    let secret = Zeroizing::new(signer.to_bytes().to_vec());
    let encrypted = seal(
        key,
        &format!("v1:{treasury}:{}:{pool}:evm:{wallet}", network.name()),
        &secret,
    )?;
    db.execute("INSERT INTO wallets(id,pool_id,sequence,address,key,target,role) VALUES (?1,?2,?3,?4,?5,?6,'ALLOCATED')",params![wallet,pool,sequence,signer.address().to_string(),encrypted,target])?;
    db.execute("INSERT INTO funding_jobs(id,wallet_id,state,target,pool_id,allocation_kind,claim_generation) VALUES (?1,?2,'QUEUED',?3,?4,?5,?6)",params![job,wallet,target,pool,kind.as_str(),generation])?;
    db.execute(
        "INSERT INTO funding_progress(job_id,operation_id,phase) VALUES (?1,?2,'\"ALLOCATED\"')",
        params![job, Uuid::new_v4().to_string()],
    )?;
    Ok(wallet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotation::base::{
        Anchor,
        evidence::{BalanceObservation, BalancePoint},
    };
    use crate::rotation::config::ReserveConfig;

    fn reserves(large: bool) -> ReservesConfig {
        ReservesConfig {
            small: ReserveConfig {
                funding_amount_usdc: Some("2".into()),
                min_funding_amount_usdc: None,
                max_funding_amount_usdc: None,
            },
            large: large.then(|| ReserveConfig {
                funding_amount_usdc: Some("10".into()),
                min_funding_amount_usdc: None,
                max_funding_amount_usdc: None,
            }),
        }
    }
    fn database() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        db.execute_batch(include_str!("schema.sql")).unwrap();
        db.execute("INSERT INTO pools(id,name,payment_limit,retirement_tolerance) VALUES ('pool','pool','100000000','0')",[]).unwrap();
        configure_reserves(&db, "pool", &reserves(true), None).unwrap();
        db
    }
    fn allocation(db: &Connection, kind: &str) -> String {
        let seq: i64 = db
            .query_row("SELECT COUNT(*) FROM wallets", [], |r| r.get(0))
            .unwrap();
        let job = format!("job-{seq}");
        let target = if kind == "large" {
            "10000000"
        } else {
            "2000000"
        };
        let generation: i64 = db
            .query_row(
                "SELECT generation FROM reserve_claims WHERE pool_id='pool' AND slot=?1",
                [kind],
                |r| r.get(0),
            )
            .unwrap();
        let allocation_kind = match kind {
            "small" => AllocationKind::Small,
            "large" => AllocationKind::Large,
            _ => panic!("invalid test reserve"),
        };
        let wallet = allocate_claim(
            db,
            &[0; 32],
            "test",
            TreasuryNetwork::Mainnet,
            "pool",
            seq,
            &job,
            allocation_kind,
            generation,
            target,
        )
        .unwrap();
        assert_eq!(db.execute("UPDATE reserve_claims SET wallet_id=?2 WHERE pool_id='pool' AND slot=?1 AND wallet_id IS NULL",params![kind,wallet]).unwrap(),1);
        job
    }
    fn active(db: &Connection) -> String {
        let job = allocation(db, "small");
        funded(db, &job);
        consume_reserve(db, "pool", &wallet(db, &job))
            .unwrap()
            .unwrap();
        job
    }
    fn wallet(db: &Connection, job: &str) -> String {
        db.query_row(
            "SELECT wallet_id FROM funding_jobs WHERE id=?1",
            [job],
            |r| r.get(0),
        )
        .unwrap()
    }
    fn role(db: &Connection, job: &str) -> String {
        db.query_row(
            "SELECT w.role FROM wallets w JOIN funding_jobs f ON f.wallet_id=w.id WHERE f.id=?1",
            [job],
            |r| r.get(0),
        )
        .unwrap()
    }
    fn support(
        db: &Connection,
        job: &str,
        confirmed: u64,
        latest: u64,
    ) -> evidence::BalanceSupport {
        let wallet = wallet(db, job);
        let address = db
            .query_row("SELECT address FROM wallets WHERE id=?1", [&wallet], |r| {
                r.get(0)
            })
            .unwrap();
        evidence::BalanceSupport {
            observation: BalanceObservation {
                wallet,
                address,
                network: "eip155:8453".into(),
                asset: crate::payment::USDC.into(),
                endpoint: "a".repeat(64),
                confirmations: 12,
                confirmed: BalancePoint {
                    anchor: Anchor {
                        height: 100,
                        hash: format!("0x{:064x}", 100),
                    },
                    amount: U256::from(confirmed),
                },
                latest: BalancePoint {
                    anchor: Anchor {
                        height: 112,
                        hash: format!("0x{:064x}", 112),
                    },
                    amount: U256::from(latest),
                },
            },
            checkpoint: None,
        }
    }
    fn funded(db: &Connection, job: &str) {
        let support = support(db, job, 10_000_000, 10_000_000);
        let wallet = wallet(db, job);
        funding::record_readiness(db, &wallet, &support).unwrap();
        publish_funded_role(db, &wallet).unwrap();
    }
    fn pending_payment(db: &Connection, id: &str, wallet: &str) {
        db.execute("INSERT INTO payment_attempts(id,pool_id,wallet_id,generation,amount,requirements_hash,state) VALUES (?1,'pool',?2,0,'1','fixture','POSSIBLY_SUBMITTED')",params![id,wallet]).unwrap();
    }

    #[test]
    fn unsigned_reserve_selection_is_read_only_and_payment_consumes_atomically() {
        let mut db = database();
        let prior = active(&db);
        let small = allocation(&db, "small");
        funded(&db, &small);
        let payer = wallet(&db, &small);
        for _ in 0..3 {
            assert_eq!(
                payment_ownership(&db, "pool", &payer)
                    .unwrap()
                    .unwrap()
                    .role,
                "READY"
            )
        }
        assert_eq!(role(&db, &small), "READY");
        {
            let tx = db.transaction().unwrap();
            consume_reserve(&tx, "pool", &payer).unwrap().unwrap();
            // A later journal failure rolls back the role and claim too.
        }
        assert_eq!(role(&db, &small), "READY");
        let tx = db.transaction().unwrap();
        let transition = consume_reserve(&tx, "pool", &payer).unwrap().unwrap();
        assert_eq!((transition.generation, transition.next_generation), (1, 2));
        pending_payment(&tx, "attempt", &payer);
        tx.commit().unwrap();
        funded(&db, &prior);
        assert_eq!(role(&db, &prior), "RETAINED");
        assert_eq!(role(&db, &small), "ACTIVE");
        let replacement = allocation(&db, "small");
        funded(&db, &replacement);
        funded(&db, &small);
        assert_eq!(role(&db, &small), "ACTIVE");
        assert_eq!(role(&db, &replacement), "READY");
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM payment_attempts", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
    #[test]
    fn disable_preserves_partial_claim_and_detaches_only_funded_reserve() {
        let mut db = database();
        let large = allocation(&db, "large");
        let payer = wallet(&db, &large);
        db.execute("UPDATE wallets SET balance='3000000' WHERE id=?1", [&payer])
            .unwrap();
        configure_reserves(&db, "pool", &reserves(false), None).unwrap();
        assert_eq!(role(&db, &large), "ALLOCATED");
        assert!(payment_ownership(&db, "pool", &payer).unwrap().is_none());
        assert_eq!(
            db.query_row(
                "SELECT wallet_id FROM reserve_claims WHERE slot='large'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            payer
        );
        configure_reserves(&db, "pool", &reserves(true), None).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT generation FROM reserve_claims WHERE slot='large'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        funded(&db, &large);
        let tx = db.transaction().unwrap();
        configure_reserves(&tx, "pool", &reserves(false), None).unwrap();
        tx.commit().unwrap();
        assert_eq!(role(&db, &large), "RETAINED");
        assert!(
            db.query_row(
                "SELECT wallet_id IS NULL AND generation=1 FROM reserve_claims WHERE slot='large'",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
        configure_reserves(&db, "pool", &reserves(true), None).unwrap();
        let next = allocation(&db, "large");
        assert_ne!(next, large);
        funded(&db, &large);
        assert_eq!(role(&db, &large), "RETAINED");
    }
    #[test]
    fn disabled_completion_retains_and_unconfigured_authority_never_pays() {
        let db = database();
        let large = allocation(&db, "large");
        configure_reserves(&db, "pool", &reserves(false), None).unwrap();
        funded(&db, &large);
        assert_eq!(role(&db, &large), "RETAINED");
        let payer = wallet(&db, &large);
        db.execute("UPDATE pools SET payment_limit=NULL", [])
            .unwrap();
        assert!(payment_ownership(&db, "pool", &payer).unwrap().is_none());
        db.execute("UPDATE pools SET payment_limit=?1", [U256::MAX.to_string()])
            .unwrap();
        assert_eq!(
            payment_ownership(&db, "pool", &payer)
                .unwrap()
                .unwrap()
                .payment_limit,
            U256::MAX
        );
        db.execute("UPDATE pools SET enabled=0", []).unwrap();
        assert!(payment_ownership(&db, "pool", &payer).unwrap().is_none());
    }
    #[test]
    fn retirement_uses_maximum_dual_zero_and_exact_destination_obligations() {
        let mut db = database();
        let prior = active(&db);
        let small = allocation(&db, "small");
        funded(&db, &prior);
        funded(&db, &small);
        let tx = db.transaction().unwrap();
        consume_reserve(&tx, "pool", &wallet(&tx, &small)).unwrap();
        tx.commit().unwrap();
        let retired = wallet(&db, &prior);
        let one = support(&db, &prior, 0, 1);
        assert!(!retire_with_support(&db, "pool", &retired, &one, 100).unwrap());
        db.execute("UPDATE pools SET retirement_tolerance='1'", [])
            .unwrap();
        // Provider annotations do not establish an incoming source obligation.
        pending_payment(&db, "pending", &retired);
        assert!(!retire_with_support(&db, "pool", &retired, &one, 100).unwrap());
        db.execute("UPDATE payment_attempts SET state='RESOLVED'", [])
            .unwrap();
        // Real unresolved authorizations protect retirement; workflow labels do not.
        let tx = db.transaction().unwrap();
        assert!(retire_with_support(&tx, "pool", &retired, &one, 100).unwrap());
        tx.commit().unwrap();
        assert_eq!(role(&db, &prior), "RETIRED");
        assert!(!retire_with_support(&db, "pool", &retired, &one, 100).unwrap());
        let record:(String,String,String)=db.query_row("SELECT confirmed_amount,latest_amount,observed_bound FROM wallet_retirements WHERE wallet_id=?1",[&retired],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(record, ("0".into(), "1".into(), "1".into()));
        assert_eq!(
            db.query_row(
                "SELECT state FROM funding_jobs WHERE id=?1",
                [&prior],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "QUEUED"
        );
        assert!(
            db.query_row(
                "SELECT LENGTH(key)>0 FROM wallets WHERE id=?1",
                [&retired],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
        assert!(payment_ownership(&db, "pool", &retired).unwrap().is_none());
        funded(&db, &prior);
        assert_eq!(role(&db, &prior), "RETIRED");
    }
    #[test]
    fn retirement_rechecks_role_enablement_and_both_exact_amounts() {
        for (confirmed, latest, tolerance, role, enabled, now, expected) in [
            (0, 0, 0, "RETAINED", true, 100, true),
            (0, 1, 0, "RETAINED", true, 100, false),
            (1, 0, 0, "RETAINED", true, 100, false),
            (2, 1, 1, "RETAINED", true, 100, false),
            (1, 2, 1, "RETAINED", true, 100, false),
            (1, 1, 1, "RETAINED", true, 100, true),
            (999, 999, 1_000, "RETAINED", true, 100, true),
            (1_000, 1_000, 1_000, "RETAINED", true, 100, true),
            (1_001, 1_000, 1_000, "RETAINED", true, 100, false),
            (1_000, 1_001, 1_000, "RETAINED", true, 100, false),
            (0, 0, 0, "ACTIVE", true, 100, false),
            (0, 0, 0, "READY", true, 100, false),
            (0, 0, 0, "RETAINED", false, 100, false),
            (0, 0, 0, "RETAINED", true, 201, true),
        ] {
            let mut db = database();
            let job = active(&db);
            funded(&db, &job);
            let wallet = wallet(&db, &job);
            db.execute(
                "UPDATE wallets SET role=?1 WHERE id=?2",
                params![role, wallet],
            )
            .unwrap();
            db.execute(
                "UPDATE pools SET enabled=?1,retirement_tolerance=?2",
                params![enabled, tolerance.to_string()],
            )
            .unwrap();
            let support = support(&db, &job, confirmed, latest);
            let tx = db.transaction().unwrap();
            assert_eq!(
                retire_with_support(&tx, "pool", &wallet, &support, now).unwrap(),
                expected
            );
            tx.commit().unwrap();
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM wallet_retirements", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                i64::from(expected)
            );
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM funding_jobs", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
        }
    }
    #[test]
    fn allocation_identity_is_immutable_and_requires_a_reserve_generation() {
        let db = database();
        let job = allocation(&db, "small");
        for change in [
            "allocation_kind='large'",
            "claim_generation=1",
            "target='999'",
        ] {
            assert!(
                db.execute(
                    &format!("UPDATE funding_jobs SET {change} WHERE id=?1"),
                    [&job]
                )
                .is_err()
            );
        }
        let payer = wallet(&db, &job);
        db.execute("DELETE FROM funding_progress WHERE job_id=?1", [&job])
            .unwrap();
        db.execute("DELETE FROM funding_jobs WHERE id=?1", [&job])
            .unwrap();
        for (kind, generation) in [("initial", Some(0)), ("small", None), ("large", Some(-1))] {
            assert!(db.execute("INSERT INTO funding_jobs(id,wallet_id,state,target,pool_id,allocation_kind,claim_generation) VALUES ('invalid',?1,'QUEUED','2','pool',?2,?3)", params![payer,kind,generation]).is_err());
        }
    }

    #[test]
    fn current_funding_authority_preserves_original_target_and_exact_claim() {
        let db = database();
        let small = allocation(&db, "small");
        let large = allocation(&db, "large");
        assert_eq!(
            current_funding_claim(&db, &small).unwrap().unwrap().target,
            U256::from(2_000_000)
        );
        assert_eq!(
            current_funding_claim(&db, &large).unwrap().unwrap().target,
            U256::from(10_000_000)
        );
        configure_reserves(&db, "pool", &reserves(false), None).unwrap();
        assert!(current_funding_claim(&db, &large).unwrap().is_none());
        let mut changed = reserves(true);
        changed.large.as_mut().unwrap().funding_amount_usdc = Some("20".into());
        configure_reserves(&db, "pool", &changed, None).unwrap();
        assert_eq!(
            current_funding_claim(&db, &large).unwrap().unwrap().target,
            U256::from(20_000_000)
        );
        assert_eq!(
            db.query_row(
                "SELECT target FROM funding_jobs WHERE id=?1",
                [&large],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "10000000"
        );
        funded(&db, &large);
        assert!(current_funding_claim(&db, &large).unwrap().is_none());
        db.execute("UPDATE pools SET enabled=0", []).unwrap();
        assert!(current_funding_claim(&db, &small).unwrap().is_none());
    }
    #[test]
    fn automatic_small_target_survives_reopen_until_claim_floor_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let key = dir.path().join("key");
        let reserves = ReservesConfig::default();
        let mut store = Store::create(&path, &key, 1, b"fixture").unwrap();
        let pool = store
            .ensure_capacity_group("pool", &reserves, Some(U256::from(100_000)), 0)
            .unwrap();
        let id = store
            .allocate_capacity_kind(&pool, AllocationKind::Small, true)
            .unwrap()
            .unwrap();
        let job = store.funding_job(&id).unwrap().unwrap();
        assert_eq!(job.target, "100000");
        let chosen = store
            .select_quote_terms_for_attempt(&id, &job.operation_id, "175000")
            .unwrap();
        assert_eq!(chosen.target, U256::from(175_000));
        let treasury = store.id.clone();
        drop(store);

        let mut store = Store::open(&path, &key, &treasury).unwrap();
        let resumed = store
            .select_quote_terms_for_attempt(&id, &job.operation_id, "200000")
            .unwrap();
        assert_eq!(resumed.target, chosen.target);
        store
            .configure_capacity_group(&pool, Some(U256::from(500_000)), 0, &reserves)
            .unwrap();
        let new_terms = store
            .select_quote_terms_for_attempt(&id, &job.operation_id, "600000")
            .unwrap();
        assert_eq!(new_terms.target, U256::from(600_000));
        assert_eq!(new_terms.ceiling, U256::from(3_000_000));
        assert_eq!(store.funding_job(&id).unwrap().unwrap().target, "100000");
    }

    #[test]
    fn independent_allocations_keep_committed_siblings_when_another_slot_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let pool = store
            .ensure_capacity_group("capacity", &reserves(true), Some(U256::from(100)), 0)
            .unwrap();
        let _small = store
            .allocate_capacity_kind(&pool, AllocationKind::Small, true)
            .unwrap()
            .unwrap();
        store.db.execute_batch("CREATE TRIGGER reject_large BEFORE INSERT ON funding_jobs WHEN NEW.allocation_kind='large' BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert!(
            store
                .allocate_capacity_kind(&pool, AllocationKind::Large, true)
                .is_err()
        );
        assert_eq!(
            store
                .db
                .query_row("SELECT COUNT(*) FROM wallets", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .db
                .query_row("SELECT COUNT(*) FROM funding_progress", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(
            store
                .allocate_capacity_kind(&pool, AllocationKind::Small, true)
                .unwrap()
                .is_none()
        );
        store.db.execute_batch("DROP TRIGGER reject_large").unwrap();
        assert!(
            store
                .allocate_capacity_kind(&pool, AllocationKind::Large, false)
                .is_err()
        );
        assert!(
            store
                .allocate_capacity_kind(&pool, AllocationKind::Large, true)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .db
                .query_row("SELECT COUNT(*) FROM wallets", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT COUNT(*) FROM operation_network WHERE preparation IS NOT NULL",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn disabled_group_late_credit_detaches_only_the_fulfilled_reserve() {
        let db = database();
        let small = allocation(&db, "small");
        let large = allocation(&db, "large");
        let large_wallet = wallet(&db, &large);
        db.execute("UPDATE pools SET enabled=0", []).unwrap();
        let partial = support(&db, &large, 1, 1);
        assert!(funding::record_readiness(&db, &large_wallet, &partial).unwrap());
        publish_funded_role(&db, &large_wallet).unwrap();
        funded(&db, &small);
        assert_eq!(role(&db, &small), "RETAINED");
        assert_eq!(role(&db, &large), "RETAINED");
        assert_eq!(
            db.query_row(
                "SELECT generation FROM reserve_claims WHERE slot='small'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert!(
            db.query_row(
                "SELECT wallet_id IS NULL FROM reserve_claims WHERE slot='large'",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
        assert!(current_funding_claim(&db, &large).unwrap().is_none());
        db.execute("UPDATE pools SET enabled=1", []).unwrap();
        assert!(current_funding_claim(&db, &large).unwrap().is_none());
        assert_eq!(role(&db, &small), "RETAINED");
    }

    #[test]
    fn retirement_ignores_obsolete_readiness_annotations() {
        let db = database();
        let job = active(&db);
        funded(&db, &job);
        let wallet = wallet(&db, &job);
        db.execute("UPDATE wallets SET role='RETAINED' WHERE id=?1", [&wallet])
            .unwrap();
        db.execute("UPDATE funding_jobs SET readiness_disputed='fixture',readiness_support='malformed' WHERE id=?1", [&job]).unwrap();
        let zero = support(&db, &job, 0, 0);
        assert!(retire_with_support(&db, "pool", &wallet, &zero, 100).unwrap());
        assert_eq!(role(&db, &job), "RETIRED");
    }

    #[test]
    fn payment_authority_is_explicit_and_independent_of_allocation_target() {
        let db = database();
        let job = active(&db);
        funded(&db, &job);
        let wallet = wallet(&db, &job);
        for cap in [U256::ZERO, U256::from(1), U256::from(50_000_000), U256::MAX] {
            db.execute("UPDATE pools SET payment_limit=?1", [cap.to_string()])
                .unwrap();
            assert_eq!(
                payment_ownership(&db, "pool", &wallet)
                    .unwrap()
                    .unwrap()
                    .payment_limit,
                cap
            );
            assert_eq!(
                db.query_row("SELECT target FROM funding_jobs WHERE id=?1", [&job], |r| r
                    .get::<_, String>(0))
                    .unwrap(),
                "2000000"
            );
        }
        db.execute("UPDATE pools SET payment_limit=NULL", [])
            .unwrap();
        assert!(payment_ownership(&db, "pool", &wallet).unwrap().is_none());
    }
    #[test]
    fn documentation_identity_never_allocates_or_promotes() {
        let db = database();
        let before = db.total_changes();
        assert!(documentation_address(&db, "pool").is_err());
        assert_eq!(db.total_changes(), before);
        let job = active(&db);
        db.execute("UPDATE wallets SET role='RETAINED'", [])
            .unwrap();
        let expected: String = db
            .query_row(
                "SELECT address FROM wallets WHERE id=?1",
                [wallet(&db, &job)],
                |r| r.get(0),
            )
            .unwrap();
        let before = db.total_changes();
        assert_eq!(documentation_address(&db, "pool").unwrap(), expected);
        assert_eq!(role(&db, &job), "RETAINED");
        assert_eq!(db.total_changes(), before);
    }

    #[test]
    fn documentation_identity_skips_malformed_active_without_mutating_siblings() {
        for sibling_role in ["RETAINED", "READY"] {
            let db = database();
            let prior = active(&db);
            let sibling = allocation(&db, "small");
            funded(&db, &sibling);
            db.execute(
                "UPDATE wallets SET address='private-invalid-address' WHERE id=?1",
                [wallet(&db, &prior)],
            )
            .unwrap();
            db.execute(
                "UPDATE wallets SET role=?1 WHERE id=?2",
                params![sibling_role, wallet(&db, &sibling)],
            )
            .unwrap();
            let expected: String = db
                .query_row(
                    "SELECT address FROM wallets WHERE id=?1",
                    [wallet(&db, &sibling)],
                    |r| r.get(0),
                )
                .unwrap();
            let before = db.total_changes();
            assert_eq!(documentation_address(&db, "pool").unwrap(), expected);
            assert_eq!(role(&db, &sibling), sibling_role);
            assert_eq!(db.total_changes(), before);
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM payment_attempts", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            db.execute(
                "UPDATE wallets SET address=X'00' WHERE id=?1",
                [wallet(&db, &sibling)],
            )
            .unwrap();
            let before = db.total_changes();
            let error = documentation_address(&db, "pool").unwrap_err().to_string();
            assert!(error.contains("malformed wallet address and no healthy eligible alternative"));
            assert!(!error.contains("private-invalid-address"));
            assert_eq!(db.total_changes(), before);
        }
    }

    #[tokio::test]
    async fn managed_documentation_client_uses_healthy_existing_identity_without_side_effects() {
        use crate::payment::{PaidClient, SpendPolicy};
        use crate::rotation::{base::BaseRpc, manager::ManagedPool};
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let mut state = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let pool = state
            .ensure_capacity_group("docs", &reserves(true), Some(U256::from(100)), 0)
            .unwrap();
        state.fill_funding_vacancies("docs").unwrap();
        let jobs = state.funding_jobs().unwrap();
        for job in &jobs {
            state
                .record_credit(&job.wallet_id, "1", "fixture", 100)
                .unwrap();
        }
        state
            .db
            .execute(
                "UPDATE wallets SET role='ACTIVE',address='private-invalid-address' WHERE id=?1",
                [&jobs[0].wallet_id],
            )
            .unwrap();
        let expected = crate::network::IsolationId::evm(&jobs[1].recipient).unwrap();
        let before = serde_json::to_value(state.status().unwrap()).unwrap();
        state.db.execute_batch("CREATE TRIGGER no_documentation_wallet_write BEFORE UPDATE ON wallets BEGIN SELECT RAISE(ABORT,'documentation wallet mutation'); END;
            CREATE TRIGGER no_documentation_claim_write BEFORE UPDATE ON reserve_claims BEGIN SELECT RAISE(ABORT,'documentation claim mutation'); END;
            CREATE TRIGGER no_documentation_allocation BEFORE INSERT ON wallets BEGIN SELECT RAISE(ABORT,'documentation allocation'); END;
            CREATE TRIGGER no_documentation_funding BEFORE INSERT ON funding_jobs BEGIN SELECT RAISE(ABORT,'documentation funding'); END;
            CREATE TRIGGER no_documentation_payment BEFORE INSERT ON payment_attempts BEGIN SELECT RAISE(ABORT,'documentation payment'); END;").unwrap();
        let (store, worker) = StoreHandle::spawn(state);
        let manager = ManagedPool::new(
            store.clone(),
            pool,
            BaseRpc::new("http://127.0.0.1:1").unwrap(),
            SpendPolicy::dollars("1").unwrap(),
        )
        .unwrap();
        let client = PaidClient::managed(Arc::new(manager));
        assert_eq!(client.documentation_identity().await.unwrap(), expected);
        let after = store
            .call(|state| Ok(serde_json::to_value(state.status()?)?))
            .await
            .unwrap();
        assert_eq!(after, before);
        drop(client);
        drop(store);
        worker.await.unwrap();
    }

    #[test]
    fn default_identity_preserves_authority_and_database_failures() {
        let db = database();
        let prior = active(&db);
        db.execute(
            "UPDATE wallets SET address='invalid' WHERE id=?1",
            [wallet(&db, &prior)],
        )
        .unwrap();
        db.execute("UPDATE pools SET payment_limit='invalid'", [])
            .unwrap();
        let error = default_identity(&db, "pool").unwrap_err().to_string();
        assert!(!error.contains("malformed wallet address"));
        db.execute(
            "ALTER TABLE reserve_claims RENAME TO unavailable_claims",
            [],
        )
        .unwrap();
        assert!(default_identity(&db, "pool").is_err());
    }

    #[test]
    fn unsigned_identity_prefers_sequence_and_never_consumes_ready() {
        let mut db = database();
        let prior = active(&db);
        let small = allocation(&db, "small");
        let large = allocation(&db, "large");
        for job in [&prior, &small, &large] {
            funded(&db, job);
        }
        let first = wallet(&db, &prior);
        let second = wallet(&db, &small);
        db.execute(
            "UPDATE wallets SET role='RETAINED' WHERE id IN (?1,?2)",
            params![first, second],
        )
        .unwrap();
        {
            let tx = db.transaction().unwrap();
            assert_eq!(
                default_identity(&tx, "pool")
                    .unwrap()
                    .map(|(wallet, _)| wallet),
                Some(first.clone())
            );
            // Cancellation/failure of the enclosing owner commit preserves roles.
        }
        assert_eq!(role(&db, &prior), "RETAINED");
        let tx = db.transaction().unwrap();
        assert_eq!(
            default_identity(&tx, "pool")
                .unwrap()
                .map(|(wallet, _)| wallet),
            Some(first.clone())
        );
        tx.commit().unwrap();
        assert_eq!(role(&db, &large), "READY");
        assert_eq!(
            db.query_row(
                "SELECT generation FROM reserve_claims WHERE slot='large'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM payment_attempts", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        // No cached observation exists; zero balance and unresolved liabilities
        // do not change the unsigned selected identity.
        pending_payment(&db, "pending-active", &first);
        db.execute(
            "UPDATE wallets SET balance='0',unresolved_exposure='1' WHERE id=?1",
            [&first],
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        assert_eq!(
            default_identity(&tx, "pool")
                .unwrap()
                .map(|(wallet, _)| wallet),
            Some(first.clone())
        );
        tx.commit().unwrap();
        assert_eq!(role(&db, &prior), "RETAINED");
        assert_eq!(role(&db, &small), "RETAINED");
        db.execute("UPDATE pools SET payment_limit='0'", [])
            .unwrap();
        assert_eq!(
            default_identity(&db, "pool")
                .unwrap()
                .map(|(wallet, _)| wallet),
            Some(first)
        );
        db.execute("UPDATE pools SET enabled=0", []).unwrap();
        assert!(
            default_identity(&db, "pool")
                .unwrap()
                .map(|(wallet, _)| wallet)
                .is_none()
        );
    }
    #[test]
    fn identity_lookup_work_is_independent_of_retired_and_retained_history() {
        use rusqlite::StatementStatus;
        let mut db = database();
        let prior = active(&db);
        funded(&db, &prior);
        let first = wallet(&db, &prior);
        let inspect = |db: &Connection, role: &str| {
            let mut stmt = db.prepare(ROLE_IDENTITY_SQL).unwrap();
            let chosen: Option<(String, String)> = stmt
                .query_row(params!["pool", role], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
                .unwrap();
            assert_eq!(stmt.get_status(StatementStatus::FullscanStep), 0);
            assert_eq!(stmt.get_status(StatementStatus::Sort), 0);
            (chosen, stmt.get_status(StatementStatus::VmStep))
        };
        let before = inspect(&db, "ACTIVE");
        let tx = db.transaction().unwrap();
        for n in 1000..21000 {
            tx.execute("INSERT INTO wallets(id,pool_id,sequence,address,key,target,role) VALUES (?1,'pool',?2,?1,X'00','1',?3)",params![format!("history-{n}"),n,if n%2==0 {"RETIRED"} else {"RETAINED"}]).unwrap();
        }
        tx.commit().unwrap();
        let after = inspect(&db, "ACTIVE");
        assert_eq!(before, after);
        assert_eq!(after.0.unwrap().0, first);
        db.execute("UPDATE wallets SET role='RETAINED' WHERE id=?1", [&first])
            .unwrap();
        assert!(inspect(&db, "ACTIVE").0.is_none());
        let retained = inspect(&db, "RETAINED");
        assert_eq!(retained.0.unwrap().0, first);
        assert!(retained.1 < 100, "retained fallback scanned history");
        assert_eq!(
            default_identity(&db, "pool")
                .unwrap()
                .map(|(wallet, _)| wallet),
            Some(first)
        );
    }

    #[test]
    fn current_lookup_indexes_preserve_inventory_through_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut store = Store::create(&state, &key, 1, b"fixture").unwrap();
        let id = store.id().to_owned();
        let pool = store
            .ensure_capacity_group("index_reopen", &reserves(true), Some(U256::from(100)), 0)
            .unwrap();
        store
            .allocate_capacity_kind(&pool, AllocationKind::Small, true)
            .unwrap();
        let before = serde_json::to_value(store.status().unwrap()).unwrap();
        drop(store);
        for _ in 0..2 {
            let reopened = Store::open(&state, &key, &id).unwrap();
            for index in [
                "wallet_role_sequence",
                "wallet_live_sequence",
                "funding_claim_lookup",
                "funding_recovery_job",
            ] {
                let exists: bool = reopened
                    .db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
                        [index],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(exists, "missing {index}");
            }
            assert_eq!(
                serde_json::to_value(reopened.status().unwrap()).unwrap(),
                before
            );
        }
    }
}

#[cfg(test)]
mod reserve_bootstrap_tests {
    use super::*;

    #[test]
    fn fresh_reserves_need_no_active_wallet_and_bootstrap_keeps_captured_generations() {
        for large in [false, true] {
            for reverse in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let state = dir.path().join("state");
                let key = dir.path().join("key");
                let mut store = Store::create(&state, &key, 1, b"fixture").unwrap();
                let mut config = super::super::test_support::reserves("2");
                if large {
                    config.large = Some(config.small.clone());
                }
                let pool = store
                    .ensure_capacity_group("fresh", &config, None, 0)
                    .unwrap();
                for _ in 0..3 {
                    store.fill_funding_vacancies("fresh").unwrap();
                }
                let count = if large { 2 } else { 1 };
                let mut jobs = store.funding_jobs().unwrap();
                assert_eq!(jobs.len(), count);
                assert_eq!(
                    store
                        .db
                        .query_row(
                            "SELECT COUNT(*) FROM funding_jobs WHERE allocation_kind='initial'",
                            [],
                            |r| r.get::<_, i64>(0)
                        )
                        .unwrap(),
                    0
                );
                let captured = store
                    .startup_groups(&["fresh".into()])
                    .unwrap()
                    .remove(0)
                    .claims;
                assert_eq!(captured.len(), count);
                if reverse {
                    jobs.reverse();
                }
                for (i, job) in jobs.iter().enumerate() {
                    store
                        .record_credit(&job.wallet_id, &job.target, "fixture", 100)
                        .unwrap();
                    let startup = store.startup_groups(&["fresh".into()]).unwrap().remove(0);
                    assert!(startup.serving_ready);
                    assert_eq!(startup.inventory_ready, i + 1 == count);
                }
                let id = store.id().to_owned();
                drop(store);
                let mut store = Store::open(&state, &key, &id).unwrap();
                assert!(store.status().unwrap().pools[0].inventory_ready);
                let before = store.status().unwrap();
                for _ in 0..3 {
                    assert!(store.payment_candidate(&pool).is_ok());
                    store.fill_funding_vacancies("fresh").unwrap();
                }
                assert_eq!(store.funding_jobs().unwrap().len(), count);
                assert!(
                    store.status().unwrap().pools[0]
                        .addresses
                        .iter()
                        .all(|w| w.role == "READY")
                );
                assert!(before.pools[0].addresses.iter().all(|w| w.role == "READY"));
                let payer = jobs[0].wallet_id.clone();
                let transition = {
                    let tx = store.db.transaction().unwrap();
                    let consumed = consume_reserve(&tx, &pool, &payer).unwrap().unwrap();
                    // A concurrent second admission on this payer cannot consume
                    // another generation; actual signing/journal races are in manager tests.
                    assert!(consume_reserve(&tx, &pool, &payer).unwrap().is_none());
                    tx.commit().unwrap();
                    consumed
                };
                assert!(!store.status().unwrap().pools[0].inventory_ready);
                for _ in 0..3 {
                    store.fill_funding_vacancies("fresh").unwrap();
                }
                assert_eq!(store.funding_jobs().unwrap().len(), count + 1);
                let replacement = store.db.query_row("SELECT wallet_id,generation FROM reserve_claims WHERE pool_id=?1 AND slot=?2", params![pool,transition.slot], |r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?))).unwrap();
                assert_ne!(replacement.0, payer);
                assert_eq!(replacement.1, transition.next_generation);
                let paths = store.startup_claim_paths(&pool, &captured).unwrap();
                assert_eq!(paths.len(), count);
                assert!(paths.iter().all(|path| path.destination_ready));
                assert!(
                    store
                        .startup_obstruction("fresh", &captured)
                        .unwrap()
                        .is_none()
                );
                drop(store);
                let mut store = Store::open(&state, &key, &id).unwrap();
                store.fill_funding_vacancies("fresh").unwrap();
                assert_eq!(store.funding_jobs().unwrap().len(), count + 1);
            }
        }
    }

    #[tokio::test]
    async fn concurrent_vacancy_passes_allocate_one_job_per_enabled_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let mut config = super::super::test_support::reserves("2");
        config.large = Some(config.small.clone());
        store
            .ensure_capacity_group("fresh", &config, None, 0)
            .unwrap();
        let (handle, worker) = StoreHandle::spawn(store);
        let results = futures_util::future::join_all(
            (0..16).map(|_| handle.call(|s| s.fill_funding_vacancies("fresh"))),
        )
        .await;
        assert!(results.into_iter().all(|result| result.is_ok()));
        handle
            .call(|s| {
                assert_eq!(s.funding_jobs()?.len(), 2);
                assert!(
                    s.status()?.pools[0]
                        .addresses
                        .iter()
                        .all(|wallet| wallet.role == "ALLOCATED")
                );
                Ok(())
            })
            .await
            .unwrap();
        drop(handle);
        worker.await.unwrap();
    }
}
