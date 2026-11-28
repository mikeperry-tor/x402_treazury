//! Advisory early rotation and refill eligibility. No network work.
use super::*;
use crate::rotation::{base::evidence::EvidenceFailure, error::WalletSignerFailure};
use hmac::{Hmac, Mac};
use sha2::Sha256;

const DOMAIN: &[u8] = b"x402_treazury/early-rotation/v1";

fn random_block(key: &[u8; 32], ids: [&str; 3], counter: u64) -> [u8; 32] {
    let mut mac =
        <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(key).expect("HMAC accepts a 32-byte key");
    mac.update(DOMAIN);
    for id in ids {
        mac.update(&(id.len() as u64).to_be_bytes());
        mac.update(id.as_bytes());
    }
    mac.update(&counter.to_be_bytes());
    mac.finalize().into_bytes().into()
}

// Discard the incomplete residue bucket at the bottom of the 256-bit range.
fn uniform_offset(sample: U256, width: U256) -> Option<U256> {
    let reject_below = (U256::MAX % width + U256::from(1)) % width;
    (sample >= reject_below).then(|| sample % width)
}

fn threshold(key: &[u8; 32], ids: [&str; 3], credit: U256, cap: U256) -> Result<U256> {
    let upper = cap.min(credit / U256::from(4));
    let lower = upper / U256::from(5);
    if lower == upper {
        return Ok(lower);
    }
    let width = upper - lower + U256::from(1);
    let mut counter = 0u64;
    loop {
        let sample = U256::from_be_bytes(random_block(key, ids, counter));
        if let Some(offset) = uniform_offset(sample, width) {
            return Ok(lower + offset);
        }
        counter = counter
            .checked_add(1)
            .context("threshold stream exhausted")?;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefillTier {
    Lazy,
    Urgent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RefillBalances {
    pub(crate) active: Option<U256>,
    pub(crate) ready: U256,
    pub(crate) retained: U256,
}

pub(crate) struct RefillReconciliation {
    pub(crate) pool: Option<String>,
    pub(crate) tier: Result<Option<RefillTier>>,
    pub(crate) balances: Option<RefillBalances>,
    pub(crate) opened_vacancy: bool,
    pub(crate) promotion_error: Option<anyhow::Error>,
    pub(crate) stall_due: Option<u64>,
}

pub(super) struct ActiveHealth {
    wallet: String,
    pub(super) low: bool,
    used: bool,
    usable: bool,
}

struct FundedReady {
    wallet: String,
    refresh_pending: bool,
}

impl Store {
    pub(super) fn active_wallet_health(&self, pool: &str) -> Result<Option<ActiveHealth>> {
        type Active = (
            String,
            Option<String>,
            Option<String>,
            String,
            bool,
            Option<String>,
        );
        let active: Option<Active> = self.db.query_row(
            "SELECT w.id,w.balance,f.readiness_requirement,p.payment_limit,EXISTS(SELECT 1 FROM payment_attempts a WHERE a.wallet_id=w.id AND a.pool_id=p.id),w.address FROM pools p JOIN wallets w ON w.pool_id=p.id LEFT JOIN funding_jobs f ON f.wallet_id=w.id WHERE p.id=?1 AND p.enabled=1 AND p.payment_limit IS NOT NULL AND w.role='ACTIVE'",
            [pool], |r| Ok((r.get(0)?,r.get_ref(1)?.as_str().ok().map(str::to_owned),r.get_ref(2)?.as_str().ok().map(str::to_owned),r.get(3)?,r.get(4)?,r.get_ref(5)?.as_str().ok().map(str::to_owned)))
        ).optional()?;
        let Some((wallet, balance, credit, cap, used, address)) = active else {
            return Ok(None);
        };
        let usable = self.usable_managed_signer(pool, &wallet, address.as_deref())?;
        let (Some(balance), Some(credit)) = (
            balance.as_deref().and_then(|v| amount(v).ok()),
            credit
                .as_deref()
                .and_then(|v| amount(v).ok())
                .filter(|v| *v > U256::ZERO),
        ) else {
            return Ok((!usable).then_some(ActiveHealth {
                wallet,
                low: false,
                used,
                usable: false,
            }));
        };
        let low =
            balance <= threshold(&self.key, [&self.id, pool, &wallet], credit, amount(&cap)?)?;
        Ok(Some(ActiveHealth {
            wallet,
            low,
            used,
            usable,
        }))
    }

    pub(super) fn managed_signer_failure(
        &self,
        pool: &str,
        wallet: &str,
        address: Option<&str>,
    ) -> Result<Option<&'static str>> {
        let Some(address) = address else {
            return Ok(Some("missing_address"));
        };
        let signer = self
            .wallet_secret(pool, wallet)
            .and_then(|key| super::super::manager::managed_signer(&key, address));
        match signer {
            Ok(_) => Ok(None),
            Err(error) => match error.downcast_ref::<WalletSignerFailure>() {
                Some(failure) => Ok(Some(failure.reason())),
                None => Err(error),
            },
        }
    }

    pub(super) fn usable_managed_signer(
        &self,
        pool: &str,
        wallet: &str,
        address: Option<&str>,
    ) -> Result<bool> {
        Ok(self
            .managed_signer_failure(pool, wallet, address)?
            .is_none())
    }

    pub(super) fn note_refill_balance_change(
        &mut self,
        pool: &str,
        reserve_ready: bool,
        balance_changed: bool,
    ) {
        if reserve_ready {
            self.active_insufficient_funds.remove(pool);
        }
        if reserve_ready || balance_changed {
            self.funding_changes.notify_one();
        }
    }

    pub(super) fn has_refill_vacancy(&self, pool: &str) -> Result<bool> {
        let vacant: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM reserve_claims WHERE pool_id=?1 AND enabled=1 AND wallet_id IS NULL)",
            [pool], |row| row.get(0),
        )?;
        Ok(vacant
            || self.replaceable_blocked_job(pool, "small")?.is_some()
            || self.replaceable_blocked_job(pool, "large")?.is_some())
    }

    fn refill_pool(&self, name: &str) -> Result<Option<String>> {
        if self.funding_restriction != super::super::restriction::FundingRestriction::Ordinary {
            return Ok(None);
        }
        enabled_pool(&self.db, name)
    }

    pub(super) fn refill_wallet_health(&self, pool: &str) -> Result<(RefillTier, bool)> {
        let active = self.active_wallet_health(pool)?;
        let has_ready = !self.funded_ready_candidates(pool)?.is_empty();
        let promote = has_ready
            && active
                .as_ref()
                .is_some_and(|active| !active.usable || (active.low && active.used));
        let healthy = has_ready || active.is_some_and(|active| self.healthy_active(pool, &active));
        let tier = if healthy {
            RefillTier::Lazy
        } else {
            RefillTier::Urgent
        };
        Ok((tier, promote))
    }

    pub(super) fn healthy_active(&self, pool: &str, active: &ActiveHealth) -> bool {
        active.usable
            && !active.low
            && self.active_insufficient_funds.get(pool) != Some(&active.wallet)
    }

    pub(super) fn needs_ready_probe(&self, pool: &str) -> Result<bool> {
        if self.funding_permits.is_some()
            || self.funding_restriction != super::super::restriction::FundingRestriction::Ordinary
            || self
                .active_wallet_health(pool)?
                .is_some_and(|active| self.healthy_active(pool, &active))
            || self.has_refill_vacancy(pool)?
        {
            return Ok(false);
        }
        for ready in self.funded_ready_candidates(pool)? {
            let Some((_, certificate)) = self.evidence_cache.get(&ready.wallet) else {
                continue;
            };
            if ready.refresh_pending || self.deferred_balance_refreshes.contains(&ready.wallet) {
                continue;
            }
            match evidence::check_balance(&self.db, self.evidence_namespace, certificate) {
                Ok(support) if support.observation.available() > U256::ZERO => return Ok(false),
                Ok(_) => {}
                Err(error) if error.is::<EvidenceFailure>() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    pub(crate) fn reconcile_refill_with_recovery(
        &mut self,
        name: &str,
        now: u64,
        policy: ReserveRecoveryPolicy,
    ) -> Result<RefillReconciliation> {
        if let Some(pool) = enabled_pool(&self.db, name)? {
            self.reserve_recovery_policies
                .insert(pool, (name.to_owned(), policy));
        }
        let stall_due = match self.refill_pool(name)? {
            Some(pool) => {
                self.repair_damaged_ready_reserves(name, &pool)?;
                self.release_stalled_reserves(name, &pool, now, policy)?
            }
            None => None,
        };
        let mut state = self.reconcile_refill(name)?;
        state.stall_due = stall_due;
        Ok(state)
    }

    /// Preserve vacancy eligibility when the advisory promotion fails.
    pub(crate) fn reconcile_refill(&mut self, name: &str) -> Result<RefillReconciliation> {
        let pool = enabled_pool(&self.db, name)?;
        if self.funding_restriction != super::super::restriction::FundingRestriction::Ordinary {
            return Ok(RefillReconciliation {
                pool,
                tier: Ok(None),
                balances: None,
                opened_vacancy: false,
                promotion_error: None,
                stall_due: None,
            });
        }
        let Some(pool) = pool else {
            return Ok(RefillReconciliation {
                pool: None,
                tier: Ok(None),
                balances: None,
                opened_vacancy: false,
                promotion_error: None,
                stall_due: None,
            });
        };
        let vacancy = self.has_refill_vacancy(&pool)?;
        let (tier, promote) = self.refill_wallet_health(&pool)?;
        let promotion = if promote {
            self.promote_low_active_inner(name, false)
        } else {
            Ok(false)
        };
        let promoted = matches!(promotion, Ok(true));
        let tier = if promoted {
            self.has_refill_vacancy(&pool).and_then(|vacancy| {
                vacancy
                    .then(|| self.refill_wallet_health(&pool).map(|(tier, _)| tier))
                    .transpose()
            })
        } else {
            Ok(vacancy.then_some(tier))
        };
        let balances = if matches!(tier, Ok(Some(_))) {
            self.refill_balances(&pool).ok()
        } else {
            None
        };
        Ok(RefillReconciliation {
            tier,
            balances,
            pool: Some(pool),
            opened_vacancy: promoted && !vacancy,
            promotion_error: promotion.err(),
            stall_due: None,
        })
    }

    fn refill_balances(&self, pool: &str) -> Result<RefillBalances> {
        let mut statement = self.db.prepare(
            "SELECT role, balance FROM wallets WHERE pool_id=?1 AND role IN ('ACTIVE','READY','RETAINED')",
        )?;
        let rows = statement.query_map([pool], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get_ref(1)?.as_str().ok().map(str::to_owned),
            ))
        })?;
        let mut balances = RefillBalances::default();
        for row in rows {
            let (role, balance) = row?;
            let Some(value) = balance.as_deref().and_then(|raw| amount(raw).ok()) else {
                continue;
            };
            match role.as_str() {
                "ACTIVE" => balances.active = Some(value),
                "READY" => balances.ready = balances.ready.saturating_add(value),
                "RETAINED" => balances.retained = balances.retained.saturating_add(value),
                _ => {}
            }
        }
        Ok(balances)
    }

    pub(crate) fn fill_due_refill(&mut self, name: &str) -> Result<()> {
        let Some(pool) = self.refill_pool(name)? else {
            return Ok(());
        };
        // Late credit may have filled the vacancy that armed this timer.
        if self.has_refill_vacancy(&pool)? {
            if let Err(error) = self.promote_low_active_inner(name, false) {
                tracing::debug!(
                    wallet = name,
                    category = "early_rotation",
                    busy = super::database_busy(&error),
                    "Early wallet rotation could not complete before refill allocation; existing wallets remain usable"
                );
            }
            self.fill_funding_vacancies(name)?;
        }
        Ok(())
    }

    /// One current ACTIVE transition only; its replacement must first be used
    /// before it can qualify for early rotation. Estimates grant no authority.
    #[cfg(test)]
    pub(crate) fn promote_low_active(&mut self, name: &str) -> Result<bool> {
        self.promote_low_active_inner(name, true)
    }

    fn promote_low_active_inner(&mut self, name: &str, notify_funding: bool) -> Result<bool> {
        if self.funding_restriction != super::super::restriction::FundingRestriction::Ordinary {
            return Ok(false);
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let Some(pool) = enabled_pool(&tx, name)? else {
            return Ok(false);
        };
        if !self
            .active_wallet_health(&pool)?
            .is_some_and(|active| !active.usable || (active.used && active.low))
        {
            return Ok(false);
        }
        // payment_ownership verifies the enabled exact claim/generation. The
        // transaction prevents another admission from consuming it concurrently.
        for FundedReady { wallet: ready, .. } in self.funded_ready_candidates(&pool)? {
            if let Some(ownership) = capacity::payment_ownership(&tx, &pool, &ready)? {
                capacity::promote_ready(&tx, &pool, &ready, ownership)?;
                tx.commit()?;
                self.note_restored_payer(&pool, &ready);
                self.active_insufficient_funds.remove(&pool);
                if notify_funding {
                    self.funding_changes.notify_one();
                }
                self.notify_capacity_changed(&pool);
                tracing::info!(
                    wallet = name,
                    "A funded reserve became active and the previous wallet moved to retained inventory"
                );
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn funded_ready_candidates(&self, pool: &str) -> Result<Vec<FundedReady>> {
        let mut query = self.db.prepare(
            "SELECT w.id,w.address,w.balance,w.low_balance=1 OR w.refresh_pending=1 FROM reserve_claims c JOIN wallets w ON w.id=c.wallet_id AND w.pool_id=c.pool_id JOIN funding_jobs f ON f.wallet_id=w.id AND f.pool_id=c.pool_id AND f.allocation_kind=c.slot AND f.claim_generation=c.generation WHERE c.pool_id=?1 AND c.enabled=1 AND w.role='READY' AND f.readiness_requirement IS NOT NULL ORDER BY CASE c.slot WHEN 'small' THEN 0 ELSE 1 END",
        )?;
        let mut rows = query.query([pool])?;
        let mut candidates = Vec::new();
        while let Some(row) = rows.next()? {
            let balance = row
                .get_ref(2)?
                .as_str()
                .ok()
                .and_then(|value| amount(value).ok());
            if balance.is_some_and(|balance| balance > U256::ZERO) {
                let wallet = row.get::<_, String>(0)?;
                let address = row.get_ref(1)?.as_str().ok();
                if self.usable_managed_signer(pool, &wallet, address)? {
                    candidates.push(FundedReady {
                        wallet,
                        refresh_pending: row.get(3)?,
                    });
                }
            }
        }
        Ok(candidates)
    }
}

pub(super) fn valid_address(address: rusqlite::types::ValueRef<'_>) -> bool {
    address
        .as_str()
        .is_ok_and(|address| address.parse::<alloy_primitives::Address>().is_ok())
}

fn enabled_pool(db: &Connection, name: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT id FROM pools WHERE name=?1 AND enabled=1 AND payment_limit IS NOT NULL",
            [name],
            |row| row.get(0),
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_threshold_vectors_bounds_and_rejection() {
        let ids = ["treasury", "pool", "wallet"];
        let block = random_block(&[7; 32], ids, 0);
        // Independently generated with Python's standard hmac/hashlib.
        assert_eq!(
            alloy_primitives::hex::encode(block),
            "71076212e41c4b6a0c0cb4a1f030ca740abfcd97d97853b804a9ed77cb896527"
        );
        let draw = threshold(&[7; 32], ids, U256::from(4_000_000), U256::from(1_000_000)).unwrap();
        assert_eq!(draw, U256::from(908562));
        assert_eq!(
            draw,
            threshold(&[7; 32], ids, U256::from(25_000_000), U256::from(1_000_000)).unwrap()
        );
        assert_ne!(block, random_block(&[8; 32], ids, 0));
        assert_ne!(
            block,
            random_block(&[7; 32], ["treasury", "po", "olwallet"], 0)
        );
        assert_ne!(block, random_block(&[7; 32], ids, 1));
        for credit in [
            U256::ZERO,
            U256::from(1),
            U256::from(4),
            U256::from(25_000_000),
            U256::MAX,
        ] {
            for cap in [U256::ZERO, U256::from(1), U256::from(1_000_000), U256::MAX] {
                let upper = cap.min(credit / U256::from(4));
                let t = threshold(&[7; 32], ids, credit, cap).unwrap();
                assert!(t >= upper / U256::from(5) && t <= upper);
            }
        }
        let width = U256::from(10);
        for sample in 0..6 {
            assert_eq!(uniform_offset(U256::from(sample), width), None);
        }
        for sample in 6..26 {
            assert_eq!(
                uniform_offset(U256::from(sample), width),
                Some(U256::from(sample % 10))
            );
        }
    }

    fn funded(store: &mut Store, job: &funding::FundingJob, balance: u64) {
        store
            .record_funding_balance(
                &job.id,
                &job.operation_id,
                &job.wallet_id,
                &job.recipient,
                U256::from(balance),
            )
            .unwrap();
    }

    #[test]
    fn refill_urgency_tracks_current_active_and_survives_rpc_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let pool = store
            .ensure_capacity_group(
                "pool",
                &crate::rotation::test_capacity::small_reserve("4"),
                Some(U256::from(1_000_000)),
                0,
            )
            .unwrap();
        assert_eq!(
            store.reconcile_refill("pool").unwrap().tier.unwrap(),
            Some(RefillTier::Urgent)
        );
        store.fill_funding_vacancies("pool").unwrap();
        let first = store.funding_jobs().unwrap().pop().unwrap();
        assert_eq!(store.reconcile_refill("pool").unwrap().tier.unwrap(), None);
        funded(&mut store, &first, 4_000_000);
        let tx = store.db.transaction().unwrap();
        capacity::consume_reserve(&tx, &pool, &first.wallet_id).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            store.reconcile_refill("pool").unwrap().tier.unwrap(),
            Some(RefillTier::Lazy)
        );

        store.low_balance(&pool, &first.wallet_id).unwrap();
        store.begin_balance(&pool, &first.wallet_id).unwrap();
        store
            .finish_balance(&pool, &first.wallet_id, Some(U256::from(4_000_000)))
            .unwrap();
        assert_eq!(
            store.reconcile_refill("pool").unwrap().tier.unwrap(),
            Some(RefillTier::Urgent)
        );

        store.fill_funding_vacancies("pool").unwrap();
        let second = store.funding_jobs().unwrap().pop().unwrap();
        funded(&mut store, &second, 4_000_000);
        store.low_balance(&pool, &first.wallet_id).unwrap();
        let admission = store
            .prepare_advisory_payment(
                &pool,
                U256::ONE,
                "fixture",
                &crate::rotation::manager::PaymentCandidateHandle {
                    wallet: second.wallet_id,
                    address: second.recipient,
                },
            )
            .unwrap();
        let now = crate::rotation::base::now().unwrap();
        store
            .journal_authorization(
                &admission,
                Authorization {
                    payer: admission.address.clone(),
                    payee: "0x1111111111111111111111111111111111111111".into(),
                    nonce: "fixture".into(),
                    valid_after: now,
                    valid_before: now + 100,
                },
                None,
            )
            .unwrap();
        store.low_balance(&pool, &first.wallet_id).unwrap();
        assert_eq!(
            store.reconcile_refill("pool").unwrap().tier.unwrap(),
            Some(RefillTier::Lazy)
        );
    }

    #[test]
    fn credit_to_an_unusable_reserve_keeps_active_insufficient_funds() {
        for disabled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::create(
                &dir.path().join("state"),
                &dir.path().join("key"),
                1,
                b"fixture",
            )
            .unwrap();
            let cap = Some(U256::from(1_000_000));
            let pool = crate::rotation::test_capacity::declare_and_allocate!(
                store,
                "pool",
                crate::rotation::test_capacity::two_reserves("4"),
                cap,
                0
            )
            .unwrap();
            let jobs = store.funding_jobs().unwrap();
            let small = jobs
                .iter()
                .find(|job| store.funding_wallet_type(&job.id).unwrap() == "small")
                .unwrap();
            let large = jobs.iter().find(|job| job.id != small.id).unwrap();
            funded(&mut store, small, 4_000_000);
            let tx = store.db.transaction().unwrap();
            capacity::consume_reserve(&tx, &pool, &small.wallet_id).unwrap();
            tx.commit().unwrap();
            if disabled {
                store
                    .configure_capacity_group(
                        &pool,
                        cap,
                        0,
                        &crate::rotation::test_capacity::small_reserve("4"),
                    )
                    .unwrap();
            } else {
                store
                    .db
                    .execute(
                        "UPDATE wallets SET address='unreadable' WHERE id=?1",
                        [&large.wallet_id],
                    )
                    .unwrap();
            }
            store.low_balance(&pool, &small.wallet_id).unwrap();
            store
                .finish_balance(&pool, &large.wallet_id, Some(U256::from(4_000_000)))
                .unwrap();

            let role: String = store
                .db
                .query_row(
                    "SELECT role FROM wallets WHERE id=?1",
                    [&large.wallet_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(role, if disabled { "RETAINED" } else { "READY" });
            assert_eq!(
                store.reconcile_refill("pool").unwrap().tier.unwrap(),
                Some(RefillTier::Urgent)
            );
        }
    }

    #[test]
    fn proactive_rotation_skips_a_depleted_ready_for_the_funded_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let pool = crate::rotation::test_capacity::declare_and_allocate!(
            store,
            "pool",
            crate::rotation::test_capacity::two_reserves("4"),
            Some(U256::from(1_000_000)),
            0
        )
        .unwrap();
        let jobs = store.funding_jobs().unwrap();
        let active = jobs
            .iter()
            .find(|job| store.funding_wallet_type(&job.id).unwrap() == "small")
            .unwrap();
        let large = jobs.iter().find(|job| job.id != active.id).unwrap();
        for job in &jobs {
            funded(&mut store, job, 4_000_000);
        }
        let tx = store.db.transaction().unwrap();
        capacity::consume_reserve(&tx, &pool, &active.wallet_id).unwrap();
        tx.commit().unwrap();
        store.fill_funding_vacancies("pool").unwrap();
        let depleted = store
            .funding_jobs()
            .unwrap()
            .into_iter()
            .find(|job| !jobs.iter().any(|prior| prior.id == job.id))
            .unwrap();
        funded(&mut store, &depleted, 4_000_000);
        store
            .finish_balance(&pool, &depleted.wallet_id, Some(U256::ZERO))
            .unwrap();
        store
            .finish_balance(&pool, &active.wallet_id, Some(U256::ZERO))
            .unwrap();
        store.db.execute("INSERT INTO payment_attempts(id,pool_id,wallet_id,generation,amount,requirements_hash,state) VALUES ('used',?1,?2,0,'1','fixture','POSSIBLY_SUBMITTED')", params![pool,active.wallet_id]).unwrap();

        assert_eq!(
            store.reconcile_refill("pool").unwrap().tier.unwrap(),
            Some(RefillTier::Lazy)
        );
        let payer: String = store
            .db
            .query_row(
                "SELECT id FROM wallets WHERE pool_id=?1 AND role='ACTIVE'",
                [&pool],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payer, large.wallet_id);
        assert_eq!(store.funding_jobs().unwrap().len(), 3);
    }

    #[test]
    fn due_refill_preserves_vacancy_after_a_busy_promotion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let mut store = Store::create(&path, &dir.path().join("key"), 1, b"fixture").unwrap();
        let pool = crate::rotation::test_capacity::declare_and_allocate!(
            store,
            "pool",
            crate::rotation::test_capacity::two_reserves("4"),
            Some(U256::from(1_000_000)),
            0
        )
        .unwrap();
        let jobs = store.funding_jobs().unwrap();
        for job in &jobs {
            funded(&mut store, job, 4_000_000);
        }
        let active = &jobs[0];
        let reserve = &jobs[1];
        let tx = store.db.transaction().unwrap();
        capacity::consume_reserve(&tx, &pool, &active.wallet_id).unwrap();
        tx.commit().unwrap();
        store
            .finish_balance(&pool, &active.wallet_id, Some(U256::ZERO))
            .unwrap();
        store.db.execute("INSERT INTO payment_attempts(id,pool_id,wallet_id,generation,amount,requirements_hash,state) VALUES ('used',?1,?2,0,'1','fixture','POSSIBLY_SUBMITTED')", params![pool,active.wallet_id]).unwrap();

        store.db.busy_timeout(std::time::Duration::ZERO).unwrap();
        let writer = rusqlite::Connection::open(path.join("state.sqlite")).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let allocation = store.fill_due_refill("pool");
        assert!(super::super::database_busy(&allocation.unwrap_err()));
        assert_eq!(store.funding_jobs().unwrap().len(), 2);

        writer.execute_batch("ROLLBACK").unwrap();
        assert!(
            store
                .reconcile_refill("pool")
                .unwrap()
                .promotion_error
                .is_none()
        );
        store.fill_due_refill("pool").unwrap();
        assert_eq!(
            store.payment_candidate(&pool).unwrap().wallet,
            reserve.wallet_id
        );
        assert_eq!(store.funding_jobs().unwrap().len(), 4);
    }

    #[test]
    fn promotion_skips_damaged_signer_in_the_small_slot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )?;
        let pool = super::super::test_support::declare_two_reserves(
            &mut store,
            "pool",
            "4",
            Some(U256::from(1_000_000)),
            0,
        )?;
        let jobs = store.funding_jobs()?;
        let small = jobs
            .iter()
            .find(|job| store.funding_wallet_type(&job.id).unwrap() == "small")
            .unwrap();
        let large = jobs.iter().find(|job| job.id != small.id).unwrap();
        funded(&mut store, small, 4_000_000);
        funded(&mut store, large, 4_000_000);
        let tx = store.db.transaction()?;
        capacity::consume_reserve(&tx, &pool, &small.wallet_id)?;
        tx.commit()?;
        store.fill_funding_vacancies("pool")?;
        let replacement = store
            .funding_jobs()?
            .into_iter()
            .find(|job| !jobs.iter().any(|old| old.id == job.id))
            .unwrap();
        funded(&mut store, &replacement, 4_000_000);
        store.db.execute(
            "UPDATE wallets SET key=x'00' WHERE id=?1",
            [&replacement.wallet_id],
        )?;
        store.finish_balance(&pool, &small.wallet_id, Some(U256::ZERO))?;
        store.db.execute(
            "INSERT INTO payment_attempts(id,pool_id,wallet_id,generation,amount,requirements_hash,state) VALUES ('used',?1,?2,0,'1','fixture','POSSIBLY_SUBMITTED')",
            params![pool, small.wallet_id],
        )?;

        assert!(store.promote_low_active("pool")?);
        let ownership = capacity::payment_ownership(&store.db, &pool, &large.wallet_id)?.unwrap();
        assert_eq!(ownership.role, "ACTIVE");
        Ok(())
    }

    #[test]
    fn promotion_uses_saved_credit_and_journal_without_allocating_or_reopening_claims() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let reserves = crate::rotation::test_capacity::two_reserves("4");
        let pool = crate::rotation::test_capacity::declare_and_allocate!(
            store,
            "pool",
            reserves,
            Some(U256::from(1_000_000)),
            0
        )
        .unwrap();
        let jobs = store.funding_jobs().unwrap();
        for job in &jobs {
            funded(&mut store, job, 4_000_000);
        }
        let small = jobs
            .iter()
            .find(|j| store.funding_wallet_type(&j.id).unwrap() == "small")
            .unwrap()
            .clone();
        let tx = store.db.transaction().unwrap();
        capacity::consume_reserve(&tx, &pool, &small.wallet_id).unwrap();
        tx.commit().unwrap();
        store.fill_funding_vacancies("pool").unwrap();
        let replacement = store
            .funding_jobs()
            .unwrap()
            .into_iter()
            .find(|j| !jobs.iter().any(|old| old.id == j.id))
            .unwrap();
        funded(&mut store, &replacement, 4_000_000);
        let t = threshold(
            &store.key,
            [&store.id, &pool, &small.wallet_id],
            U256::from(4_000_000),
            U256::from(1_000_000),
        )
        .unwrap();
        store
            .db
            .execute(
                "UPDATE wallets SET balance=?2 WHERE id=?1",
                params![small.wallet_id, t.to_string()],
            )
            .unwrap();
        assert!(
            !store.promote_low_active("pool").unwrap(),
            "an unused ACTIVE must not churn"
        );
        store.db.execute("INSERT INTO payment_attempts(id,pool_id,wallet_id,generation,amount,requirements_hash,state) VALUES ('used',?1,?2,0,'1','fixture','POSSIBLY_SUBMITTED')", params![pool,small.wallet_id]).unwrap();
        store
            .db
            .execute(
                "UPDATE wallets SET balance='unknown' WHERE id=?1",
                [&small.wallet_id],
            )
            .unwrap();
        assert!(!store.promote_low_active("pool").unwrap());
        store
            .db
            .execute(
                "UPDATE wallets SET balance=?2 WHERE id=?1",
                params![small.wallet_id, (t + U256::from(1)).to_string()],
            )
            .unwrap();
        assert!(!store.promote_low_active("pool").unwrap());
        store
            .db
            .execute(
                "UPDATE wallets SET balance=?2 WHERE id=?1",
                params![small.wallet_id, t.to_string()],
            )
            .unwrap();
        let before = store.funding_jobs().unwrap().len();
        // Restrictions disable only this optional capability, not payer eligibility.
        store.pause_new_funding();
        assert!(!store.promote_low_active("pool").unwrap());
        store.funding_restriction = crate::rotation::restriction::FundingRestriction::Ordinary;
        store
            .db
            .execute(
                "UPDATE reserve_claims SET enabled=0 WHERE pool_id=?1 AND slot='large'",
                [&pool],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE wallets SET address='malformed' WHERE id=?1",
                [&replacement.wallet_id],
            )
            .unwrap();
        assert!(
            !store.promote_low_active("pool").unwrap(),
            "no usable READY means no rotation"
        );
        store
            .db
            .execute(
                "UPDATE wallets SET address=?2 WHERE id=?1",
                params![replacement.wallet_id, replacement.recipient],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE reserve_claims SET enabled=1 WHERE pool_id=?1 AND slot='large'",
                [&pool],
            )
            .unwrap();
        // Capture/signing can precede the background transition. The real journal
        // must then accept either original identity under its current role.
        let captured = [&small, &replacement].map(|job| {
            store
                .prepare_advisory_payment(
                    &pool,
                    U256::from(1),
                    "fixture",
                    &crate::rotation::manager::PaymentCandidateHandle {
                        wallet: job.wallet_id.clone(),
                        address: job.recipient.clone(),
                    },
                )
                .unwrap()
        });
        assert!(store.promote_low_active("pool").unwrap());
        assert_eq!(
            capacity::payment_ownership(&store.db, &pool, &small.wallet_id)
                .unwrap()
                .unwrap()
                .role,
            "RETAINED"
        );
        assert_eq!(
            capacity::payment_ownership(&store.db, &pool, &replacement.wallet_id)
                .unwrap()
                .unwrap()
                .role,
            "ACTIVE",
            "small reserve precedes large"
        );
        assert!(
            !store.promote_low_active("pool").unwrap(),
            "replacement is unused"
        );
        assert_eq!(
            store.funding_jobs().unwrap().len(),
            before,
            "promotion never allocates"
        );
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM payment_attempts", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT readiness_requirement FROM funding_jobs WHERE id=?1",
                    [&small.id],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "4000000"
        );
        let generation: i64 = store
            .db
            .query_row(
                "SELECT generation FROM reserve_claims WHERE pool_id=?1 AND slot='small'",
                [&pool],
                |r| r.get(0),
            )
            .unwrap();
        for (index, admission) in captured.iter().enumerate() {
            let now = crate::rotation::base::now().unwrap();
            store
                .journal_authorization(
                    admission,
                    Authorization {
                        payer: admission.address.clone(),
                        payee: "fixture".into(),
                        nonce: format!("nonce-{index}"),
                        valid_after: now,
                        valid_before: now + 300,
                    },
                    None,
                )
                .unwrap();
        }
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT generation FROM reserve_claims WHERE pool_id=?1 AND slot='small'",
                    [&pool],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            generation
        );
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM payment_attempts", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            3
        );
        let expected = threshold(
            &store.key,
            [&store.id, &pool, &small.wallet_id],
            U256::from(4_000_000),
            U256::from(1_000_000),
        )
        .unwrap();
        store.rename_capacity_group("pool", "renamed").unwrap();
        let id = store.id.clone();
        drop(store);
        let store = Store::open(&dir.path().join("state"), &dir.path().join("key"), &id).unwrap();
        assert_eq!(
            expected,
            threshold(
                &store.key,
                [&store.id, &pool, &small.wallet_id],
                U256::from(4_000_000),
                U256::from(1_000_000)
            )
            .unwrap()
        );
    }

    #[tokio::test]
    async fn queued_first_use_and_early_rotation_share_one_claim_in_both_orders() {
        fn prepare(store: &Store, pool: &str, job: &funding::FundingJob) -> PreparedPayment {
            store
                .prepare_advisory_payment(
                    pool,
                    U256::from(1),
                    "race-requirements",
                    &crate::rotation::manager::PaymentCandidateHandle {
                        wallet: job.wallet_id.clone(),
                        address: job.recipient.clone(),
                    },
                )
                .unwrap()
        }
        fn authorization(payment: &PreparedPayment, nonce: &str) -> Authorization {
            let now = crate::rotation::base::now().unwrap();
            Authorization {
                payer: payment.address.clone(),
                payee: "race-payee".into(),
                nonce: nonce.into(),
                valid_after: now,
                valid_before: now + 300,
            }
        }
        fn liability(store: &Store, id: &str) -> Vec<rusqlite::types::Value> {
            store.db.query_row(
                "SELECT id,pool_id,wallet_id,generation,amount,requirements_hash,state,payer,payee,nonce,valid_after,valid_before,reconciliation_sequence FROM payment_attempts WHERE id=?1",
                [id], |row| (0..13).map(|i| row.get(i)).collect(),
            ).unwrap()
        }
        fn readiness(store: &Store, job: &funding::FundingJob) -> (String, String, String) {
            store.db.query_row(
                "SELECT readiness_operation,readiness_requirement,readiness_capacity FROM funding_jobs WHERE id=?1",
                [&job.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap()
        }
        for journal_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::create(
                &dir.path().join("state"),
                &dir.path().join("key"),
                1,
                b"fixture",
            )
            .unwrap();
            let reserves = crate::rotation::test_capacity::two_reserves("4");
            let pool = crate::rotation::test_capacity::declare_and_allocate!(
                store,
                "pool",
                reserves,
                Some(U256::from(1_000_000)),
                0
            )
            .unwrap();
            let jobs = store.funding_jobs().unwrap();
            for job in &jobs {
                funded(&mut store, job, 4_000_000);
            }
            let active = jobs
                .iter()
                .find(|job| store.funding_wallet_type(&job.id).unwrap() == "small")
                .unwrap()
                .clone();
            let initial = prepare(&store, &pool, &active);
            store
                .journal_authorization(&initial, authorization(&initial, "initial-use"), None)
                .unwrap();
            let initial_liability = liability(&store, &initial.id);
            store.fill_funding_vacancies("pool").unwrap();
            let ready = store
                .funding_jobs()
                .unwrap()
                .into_iter()
                .find(|job| !jobs.iter().any(|old| old.id == job.id))
                .unwrap();
            funded(&mut store, &ready, 4_000_000);
            let threshold = threshold(
                &store.key,
                [&store.id, &pool, &active.wallet_id],
                U256::from(4_000_000),
                U256::from(1_000_000),
            )
            .unwrap();
            store
                .db
                .execute(
                    "UPDATE wallets SET balance=?2 WHERE id=?1",
                    params![active.wallet_id, threshold.to_string()],
                )
                .unwrap();
            // Capture both signing identities before either competing mutation.
            let active_payment = prepare(&store, &pool, &active);
            let ready_payment = prepare(&store, &pool, &ready);
            let ready_id = ready_payment.id.clone();
            let ready_auth = authorization(&ready_payment, "ready-first-use");
            let expected_ready = (
                ready_payment.id.clone(),
                pool.clone(),
                ready.wallet_id.clone(),
                "1".to_owned(),
                "race-requirements".to_owned(),
                "POSSIBLY_SUBMITTED".to_owned(),
                ready.recipient.clone(),
                ready_auth.payee.clone(),
                ready_auth.nonce.clone(),
                i64::try_from(ready_auth.valid_after).unwrap(),
                i64::try_from(ready_auth.valid_before).unwrap(),
            );
            let generation: i64 = store
                .db
                .query_row(
                    "SELECT generation FROM reserve_claims WHERE pool_id=?1 AND slot='small'",
                    [&pool],
                    |row| row.get(0),
                )
                .unwrap();
            let originals = store.funding_jobs().unwrap();
            let snapshots: Vec<_> = originals
                .iter()
                .map(|job| (serde_json::to_value(job).unwrap(), readiness(&store, job)))
                .collect();
            let (handle, worker) = StoreHandle::spawn(store);
            let (entered, entrance) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let blocking_handle = handle.clone();
            let blocker = tokio::spawn(async move {
                blocking_handle
                    .call(move |_| {
                        entered.send(()).unwrap();
                        wait.recv().unwrap();
                        Ok(())
                    })
                    .await
            });
            entrance.await.unwrap();
            let pending;
            let (journal_result, background_result) = {
                let journal = handle.call(move |store| {
                    store.journal_authorization(&ready_payment, ready_auth, None)
                });
                let background = handle.call(|store| {
                    let promoted = store.promote_low_active("pool")?;
                    store.fill_funding_vacancies("pool")?;
                    Ok(promoted)
                });
                let mut journal = std::pin::pin!(journal);
                let mut background = std::pin::pin!(background);
                // With the owner blocked and two free queue slots, each first poll
                // enqueues its real Store call and waits for its reply. Both calls
                // are pending together; poll order fixes FIFO order without sleeps.
                if journal_first {
                    pending = [
                        futures_util::poll!(journal.as_mut()).is_pending(),
                        futures_util::poll!(background.as_mut()).is_pending(),
                    ];
                } else {
                    pending = [
                        futures_util::poll!(background.as_mut()).is_pending(),
                        futures_util::poll!(journal.as_mut()).is_pending(),
                    ];
                }
                release.send(()).unwrap();
                tokio::join!(journal, background)
            };
            blocker.await.unwrap().unwrap();
            assert_eq!(pending, [true, true]);
            journal_result.unwrap();
            assert_eq!(background_result.unwrap(), !journal_first);
            let checked = handle.call(move |store| {
                let ready_liability = liability(store, &ready_id);
                let actual = store.db.query_row(
                    "SELECT id,pool_id,wallet_id,amount,requirements_hash,state,payer,payee,nonce,valid_after,valid_before FROM payment_attempts WHERE id=?1",
                    [&ready_id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?,r.get::<_,String>(6)?,r.get::<_,String>(7)?,r.get::<_,String>(8)?,r.get::<_,i64>(9)?,r.get::<_,i64>(10)?)),
                )?;
                assert_eq!(actual, expected_ready);
                let evidence: (String, Option<String>, Option<i64>) = store.db.query_row(
                    "SELECT payer_role,reserve_slot,claim_generation FROM payment_admission_evidence WHERE attempt_id=?1",
                    [&ready_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
                )?;
                assert_eq!(evidence, if journal_first {
                    ("READY".into(), Some("small".into()), Some(generation))
                } else {
                    ("ACTIVE".into(), None, None)
                });
                assert_eq!(capacity::payment_ownership(&store.db, &pool, &active.wallet_id)?.unwrap().role, "RETAINED");
                assert_eq!(capacity::payment_ownership(&store.db, &pool, &ready.wallet_id)?.unwrap().role, "ACTIVE");
                // A captured former ACTIVE remains chargeable after its role changes.
                store.journal_authorization(&active_payment, authorization(&active_payment, "retained-use"), None)?;
                let retained_liability = liability(store, &active_payment.id);
                for _ in 0..2 {
                    assert!(!store.promote_low_active("pool")?);
                    store.fill_funding_vacancies("pool")?;
                }
                for job in [&active, &ready] {
                    let balance: String = store.db.query_row("SELECT balance FROM wallets WHERE id=?1", [&job.wallet_id], |r| r.get(0))?;
                    assert_eq!(balance, if job.id == active.id { (threshold - U256::from(1)).to_string() } else { "3999999".into() });
                    funded(store, job, 0);
                    funded(store, job, 7);
                    assert!(!capacity::funding_claim_present(&store.db, &job.id)?);
                }
                // Repeated observations cannot restore consumed reserve ownership
                // or allocate another replacement for an already filled vacancy.
                store.fill_funding_vacancies("pool")?;
                assert_eq!(capacity::payment_ownership(&store.db, &pool, &active.wallet_id)?.unwrap().role, "RETAINED");
                assert_eq!(capacity::payment_ownership(&store.db, &pool, &ready.wallet_id)?.unwrap().role, "ACTIVE");
                let (replacement, next): (String, i64) = store.db.query_row(
                    "SELECT wallet_id,generation FROM reserve_claims WHERE pool_id=?1 AND slot='small'",
                    [&pool], |r| Ok((r.get(0)?,r.get(1)?)),
                )?;
                assert_eq!(next, generation + 1);
                assert!(!originals.iter().any(|job| job.wallet_id == replacement));
                assert_eq!(store.funding_jobs()?.len(), originals.len() + 1);
                assert_eq!(store.db.query_row("SELECT count(*) FROM wallets", [], |r| r.get::<_,i64>(0))?, i64::try_from(originals.len() + 1).unwrap());
                for (job, (snapshot, credit)) in originals.iter().zip(snapshots) {
                    assert_eq!(serde_json::to_value(store.funding_job(&job.id)?.unwrap())?, snapshot);
                    assert_eq!(readiness(store, job), credit);
                }
                assert_eq!(liability(store, &initial.id), initial_liability);
                assert_eq!(liability(store, &ready_id), ready_liability);
                assert_eq!(liability(store, &active_payment.id), retained_liability);
                assert_eq!(store.db.query_row("SELECT count(*) FROM payment_attempts", [], |r| r.get::<_,i64>(0))?, 3);
                Ok(())
            }).await;
            drop(handle);
            worker.await.unwrap();
            checked.unwrap();
        }
    }

    #[test]
    fn reconcile_refill_reports_active_and_total_retained_balances() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let pool = store
            .ensure_capacity_group(
                "pool",
                &crate::rotation::test_capacity::small_reserve("4"),
                Some(U256::from(1_000_000)),
                0,
            )
            .unwrap();
        store.fill_funding_vacancies("pool").unwrap();
        let active = store.funding_jobs().unwrap().pop().unwrap();
        funded(&mut store, &active, 4_000_000);
        let tx = store.db.transaction().unwrap();
        capacity::consume_reserve(&tx, &pool, &active.wallet_id).unwrap();
        tx.commit().unwrap();
        // Create two RETAINED wallets with cached balances plus the healthy ACTIVE wallet
        // while the small reserve slot remains vacant.
        store
            .db
            .execute(
                "INSERT INTO wallets(id,pool_id,sequence,address,key,target,role,balance) VALUES(?1,?2,90,'0x1111111111111111111111111111111111111111',X'01','4000000','RETAINED','750000'),(?3,?2,91,'0x2222222222222222222222222222222222222222',X'02','4000000','RETAINED','500000')",
                rusqlite::params!["ret-1", &pool, "ret-2"],
            )
            .unwrap();
        let state = store.reconcile_refill("pool").unwrap();
        assert_eq!(state.tier.unwrap(), Some(RefillTier::Lazy));
        assert_eq!(
            state.balances,
            Some(RefillBalances {
                active: Some(U256::from(4_000_000)),
                ready: U256::ZERO,
                retained: U256::from(1_250_000),
            })
        );
        // A populated READY wallet is also summed alongside ACTIVE and RETAINED.
        store
            .db
            .execute(
                "INSERT INTO wallets(id,pool_id,sequence,address,key,target,role,balance) VALUES(?1,?2,92,'0x3333333333333333333333333333333333333333',X'03','4000000','READY','3000000')",
                rusqlite::params!["ready-1", &pool],
            )
            .unwrap();
        let state = store.reconcile_refill("pool").unwrap();
        assert_eq!(state.tier.unwrap(), Some(RefillTier::Lazy));
        assert_eq!(
            state.balances,
            Some(RefillBalances {
                active: Some(U256::from(4_000_000)),
                ready: U256::from(3_000_000),
                retained: U256::from(1_250_000),
            })
        );
    }
}
