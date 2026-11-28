//! Advisory observations and scheduling flags. None grants payment authority.
use super::*;
#[derive(Debug)]
pub(crate) struct AdvisoryIdentityUnavailable;
impl std::fmt::Display for AdvisoryIdentityUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("advisory_wallet_identity_unavailable")
    }
}
impl std::error::Error for AdvisoryIdentityUnavailable {}
impl Store {
    /// Explicit inspection resolves configured names without decoding unrelated
    /// wallet balances, keys, or financial history, and never declares a pool.
    pub(crate) fn advisory_pools(&self, names: &[String]) -> Result<Vec<String>> {
        let mut query = self.db.prepare("SELECT id FROM pools WHERE name=?1")?;
        let mut pools = Vec::new();
        for name in names {
            if let Some(pool) = query.query_row([name], |row| row.get(0)).optional()? {
                pools.push(pool);
            }
        }
        Ok(pools)
    }
    pub(crate) fn low_balance(&mut self, pool: &str, wallet: &str) -> Result<()> {
        // A deferred WAL transaction upgrades an existing read. A competing
        // writer reports BUSY without parking the Store on its busy timeout.
        let tx = self.db.transaction()?;
        let active: bool = tx
            .query_row(
                "SELECT role='ACTIVE' FROM wallets WHERE pool_id=?1 AND id=?2 AND role!='RETIRED'",
                params![pool, wallet],
                |row| row.get(0),
            )
            .optional()?
            .context("missing payment wallet")?;
        let persisted = tx
            .execute(
                "UPDATE wallets SET low_balance=1,refresh_pending=1 WHERE pool_id=?1 AND id=?2",
                params![pool, wallet],
            )
            .and_then(|_| tx.commit());
        match persisted {
            Ok(()) => {
                self.deferred_balance_refreshes.remove(wallet);
            }
            Err(ref error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) =>
            {
                self.deferred_balance_refreshes.insert(wallet.to_owned());
            }
            Err(error) => return Err(error.into()),
        }
        if active {
            self.active_insufficient_funds
                .insert(pool.into(), wallet.into());
            self.funding_changes.notify_one();
        }
        self.notify_capacity_changed(pool);
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn pending_balances(
        &self,
        pool: &str,
        after: i64,
    ) -> Result<Vec<(i64, Option<String>)>> {
        let mut query = self.db.prepare("SELECT sequence,id FROM wallets WHERE pool_id=?1 AND role!='RETIRED' AND (refresh_pending=1 OR low_balance=1) AND sequence>?2 ORDER BY sequence LIMIT 64")?;
        Ok(query
            .query_map(params![pool, after], |row| {
                Ok((
                    row.get(0)?,
                    row.get_ref(1)?.as_str().ok().map(str::to_owned),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    /// Paging never decodes another wallet's address or estimate. A bad row can
    /// advance by sequence while its accepted financial records remain untouched.
    pub(crate) fn advisory_wallet_page(
        &self,
        pool: &str,
        after: i64,
        through: i64,
    ) -> Result<Vec<(i64, Option<String>)>> {
        #[cfg(test)]
        self.inventory_read_fault(super::inventory::Read::WalletPage)?;
        let mut query=self.db.prepare("SELECT sequence,id FROM wallets WHERE pool_id=?1 AND (role IN ('ACTIVE','RETAINED','READY') OR (role='ALLOCATED' AND EXISTS(SELECT 1 FROM funding_jobs f WHERE f.wallet_id=wallets.id AND f.readiness_requirement IS NULL))) AND sequence>?2 AND sequence<=?3 ORDER BY sequence LIMIT ?4")?;
        Ok(query
            .query_map(
                params![pool, after, through, super::history::PAGE_SIZE as i64],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get_ref(1)?.as_str().ok().map(str::to_owned),
                    ))
                },
            )?
            .collect::<rusqlite::Result<_>>()?)
    }
    /// Keep pending demand discoverable until a result is published.
    pub(crate) fn begin_balance(&mut self, pool: &str, wallet: &str) -> Result<String> {
        let tx = self.db.transaction()?;
        let address: Option<String> = tx
            .query_row(
                "SELECT address FROM wallets WHERE pool_id=?1 AND id=?2",
                params![pool, wallet],
                |row| Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned)),
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => {
                    anyhow::Error::new(AdvisoryIdentityUnavailable)
                }
                other => other.into(),
            })?;
        let address = address.context(AdvisoryIdentityUnavailable)?;
        let deferred = self.deferred_balance_refreshes.contains(wallet);
        tx.execute(
            "UPDATE wallets SET refresh_pending=0,
                low_balance=CASE WHEN refresh_pending=1 OR ?2 THEN 1 ELSE low_balance END WHERE id=?1",
            params![wallet, deferred],
        )?;
        tx.commit()?;
        self.deferred_balance_refreshes.remove(wallet);
        Ok(address)
    }
    pub(crate) fn finish_balance(
        &mut self,
        pool: &str,
        wallet: &str,
        result: Option<U256>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        let mut refill_changed = false;
        let mut reserve_became_ready = false;
        let mut payer_restored = false;
        let mut wallet_address = None;
        match result {
            Some(value) => {
                let previous = tx
                    .query_row(
                        "SELECT role,balance,low_balance,address FROM wallets WHERE pool_id=?1 AND id=?2",
                        params![pool, wallet],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                advisory_balance(row, 1)?,
                                row.get_ref(2)?.as_i64().ok() == Some(1),
                                row.get_ref(3)?.as_str().ok().map(str::to_owned),
                            ))
                        },
                    )
                    .optional()?;
                refill_changed = previous.as_ref().is_some_and(|(role, balance, _, _)| {
                    matches!(role.as_str(), "ACTIVE" | "READY") && *balance != Some(value)
                });
                payer_restored = previous.as_ref().is_some_and(|(role, balance, low, _)| {
                    positive_capacity_restored(role, *balance, value) || *low && value > U256::ZERO
                });
                wallet_address = previous.and_then(|(_, _, _, address)| address);
                tx.execute("UPDATE wallets SET balance=?3,low_balance=refresh_pending,balance_refresh_error=NULL WHERE pool_id=?1 AND id=?2",params![pool,wallet,value.to_string()])?;
                let initial_claim: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM funding_jobs WHERE wallet_id=?1)",
                    [wallet],
                    |r| r.get(0),
                )?;
                if initial_claim {
                    reserve_became_ready = super::funding::publish_observed_credit(
                        &tx,
                        wallet,
                        value,
                        &self.funding_changes,
                    )?;
                }
            }
            None => {
                tx.execute("UPDATE wallets SET balance_refresh_error='observation_unavailable' WHERE pool_id=?1 AND id=?2",params![pool,wallet])?;
            }
        }
        tx.commit()?;
        if payer_restored {
            self.note_restored_payer(pool, wallet);
        }
        let usable_ready = reserve_became_ready
            && self.usable_managed_signer(pool, wallet, wallet_address.as_deref())?;
        self.note_refill_balance_change(pool, usable_ready, refill_changed || reserve_became_ready);
        if result.is_some() {
            self.request_retirement_after_scalar(wallet);
        }
        self.notify_capacity_changed(pool);
        Ok(())
    }
}

/// An allocated wallet can become eligible on its first published credit.
pub(super) fn positive_capacity_restored(role: &str, before: Option<U256>, after: U256) -> bool {
    after > U256::ZERO && (role == "ALLOCATED" || before.unwrap_or_default() == U256::ZERO)
}

pub(super) fn advisory_balance(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<U256>> {
    Ok(row
        .get_ref(column)?
        .as_str()
        .ok()
        .and_then(|value| amount(value).ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_contention_preserves_refill_urgency_and_balance_demand() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let state = directory.path().join("state");
        let mut store = Store::create(&state, &directory.path().join("key"), 1, b"snapshot")?;
        let pool = crate::rotation::test_capacity::declare_and_allocate!(
            store,
            "bootstrap",
            crate::rotation::test_capacity::small_reserve("5"),
            Some(U256::from(1_000_000u64)),
            0
        )?;
        let current = store.funding_jobs()?.remove(0);
        let wallet = current.wallet_id;
        store
            .db
            .execute("UPDATE wallets SET role='ACTIVE' WHERE id=?1", [&wallet])?;
        let competing = Connection::open(state.join("state.sqlite"))?;
        competing.execute_batch("BEGIN IMMEDIATE")?;
        store.low_balance(&pool, &wallet)?;
        assert_eq!(store.active_insufficient_funds.get(&pool), Some(&wallet));
        assert!(store.pending_balances(&pool, -1)?.is_empty());
        let work = store
            .observation_page(&pool, -1, false)?
            .remove(0)
            .work
            .unwrap();
        assert!(work.scalar_requested);
        assert!(store.begin_balance(&pool, &wallet).is_err());
        assert!(store.deferred_balance_refreshes.contains(&wallet));
        competing.execute_batch("ROLLBACK")?;
        store.begin_balance(&pool, &wallet)?;
        assert!(!store.deferred_balance_refreshes.contains(&wallet));
        assert_eq!(store.pending_balances(&pool, -1)?.len(), 1);
        Ok(())
    }
}
