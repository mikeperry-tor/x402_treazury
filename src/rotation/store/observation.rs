//! Shared scalar observation ownership. Cadence grants no financial authority.
use super::*;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(crate) struct BalanceObservation {
    pub result: Result<U256>,
    pub next_due: Option<Instant>,
}

pub(crate) const CADENCE: Duration = Duration::from_secs(60);
pub(super) fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(
        CADENCE
            .as_secs()
            .saturating_mul(1u64 << failures.saturating_sub(1).min(3))
            .min(300),
    )
}

/// Storage/ownership failure cannot be treated as an unavailable advisory RPC.
#[derive(Debug)]
pub(crate) struct BalanceStoreUnavailable;
impl std::fmt::Display for BalanceStoreUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("balance observation storage unavailable")
    }
}

impl std::error::Error for BalanceStoreUnavailable {}

#[derive(Default)]
enum Outcome {
    Value(U256),
    #[default]
    Unavailable,
    StoreUnavailable,
    RpcFailure(super::super::base::RpcFailure),
}

#[cfg(test)]
mod tests;
#[derive(Default)]
pub(crate) struct Observation {
    due: Option<Instant>,
    failures: u32,
    outcome: Outcome,
}
pub(crate) type Owner = Arc<tokio::sync::Mutex<Observation>>;
pub(super) type Observers = Arc<Mutex<BTreeMap<String, Owner>>>;
impl StoreHandle {
    pub(crate) async fn balance_acquisition_owner(&self, wallet: &str) -> Owner {
        let (owner, expired_failures) = {
            let mut observers = self.balance_observers.lock().expect("balance observers");
            let mut expired_failures = Vec::new();
            observers.retain(|id, owner| {
                if Arc::strong_count(owner) == 1
                    && let Ok(state) = owner.try_lock()
                    && state.due.is_none_or(|due| due <= Instant::now())
                {
                    if state.failures == 0 {
                        return false;
                    }
                    expired_failures.push(id.clone());
                }
                true
            });
            let owner = observers.entry(wallet.to_owned()).or_default().clone();
            (owner, expired_failures)
        };
        if expired_failures.is_empty() {
            return owner;
        }
        // Live failures own their consecutive backoff even after becoming
        // due. Only a terminal wallet role permits discarding that history.
        // Cleanup is best effort and never gates the actual observation.
        let Ok(retired) = self
            .call(move |s| {
                let mut query = s.db.prepare_cached(
                    "SELECT role='RETIRED' AND NOT EXISTS(SELECT 1 FROM funding_delivery_candidates c
                        WHERE c.pool_id=w.pool_id AND c.wallet_id=w.id) FROM wallets w WHERE id=?1",
                )?;
                let mut retired = Vec::new();
                for id in expired_failures {
                    if query
                        .query_row([&id], |r| r.get::<_, bool>(0))
                        .optional()?
                        .unwrap_or(false)
                    {
                        retired.push(id);
                    }
                }
                Ok(retired)
            })
            .await
        else {
            return owner;
        };
        let mut observers = self.balance_observers.lock().expect("balance observers");
        for id in retired {
            let removable = observers.get(&id).is_some_and(|owner| {
                Arc::strong_count(owner) == 1
                    && owner
                        .try_lock()
                        .is_ok_and(|state| state.due.is_some_and(|due| due <= Instant::now()))
            });
            if removable {
                observers.remove(&id);
            }
        }
        owner
    }
    fn balance_owner(&self, wallet: &str) -> Owner {
        self.balance_observers
            .lock()
            .expect("balance observers")
            .entry(wallet.to_owned())
            .or_default()
            .clone()
    }
    /// An active acquisition retains the wallet mutex; callers can wait for its
    /// completion without starting another request. Scheduling checks never probe.
    pub(crate) async fn balance_due(&self, wallet: &str) -> Instant {
        self.balance_owner(wallet)
            .try_lock()
            .ok()
            .and_then(|state| state.due)
            .unwrap_or_else(Instant::now)
    }
    /// Cancellation drops only the waiter. The accepted unsigned acquisition and
    /// its durable result finish under the same wallet owner. Calls arriving in
    /// the cooldown reuse its outcome; pending refresh requests remain pending.
    pub(crate) async fn observe_balance(
        &self,
        pool: String,
        wallet: String,
        base: super::super::base::BaseRpc,
    ) -> Result<U256> {
        self.observe_balance_scheduled(pool, wallet, base)
            .await
            .result
    }
    /// Capture result and its authoritative retry schedule under the same owner.
    pub(crate) async fn observe_balance_scheduled(
        &self,
        pool: String,
        wallet: String,
        base: super::super::base::BaseRpc,
    ) -> BalanceObservation {
        self.run_balance_observation(pool, wallet, base, CancellationToken::new(), None)
            .await
            .expect("the balance owner was not cancelled")
    }

    pub(crate) async fn observe_managed_balance(
        &self,
        pool: String,
        wallet: String,
        base: super::super::base::BaseRpc,
        stop: &CancellationToken,
    ) -> Option<BalanceObservation> {
        let stop = stop.child_token();
        let _cancel_waiter = stop.clone().drop_guard();
        self.run_balance_observation(pool, wallet, base, stop, None)
            .await
    }

    pub(crate) async fn observe_reserve_balance(
        &self,
        pool: String,
        wallet: String,
        base: super::super::base::BaseRpc,
        probe_ready: bool,
    ) -> BalanceObservation {
        let stop = CancellationToken::new();
        let _cancel_waiter = stop.clone().drop_guard();
        self.run_balance_observation(pool, wallet, base, stop, Some(probe_ready))
            .await
            .expect("the balance owner was not cancelled")
    }

    async fn run_balance_observation(
        &self,
        pool: String,
        wallet: String,
        base: super::super::base::BaseRpc,
        stop: CancellationToken,
        reserve_probe: Option<bool>,
    ) -> Option<BalanceObservation> {
        let store = self.clone();
        let task = tokio::spawn(async move {
            store
                .observe_balance_until(pool, wallet, base, &stop, reserve_probe)
                .await
        });
        match task.await {
            Ok(observation) => observation,
            Err(error) => Some(BalanceObservation {
                result: Err(anyhow::Error::new(error).context(BalanceStoreUnavailable)),
                next_due: None,
            }),
        }
    }

    /// Stop waiting for another wallet owner or cancel our own unsigned RPC.
    /// Keep the Store and wallet owner through every admitted write.
    async fn observe_balance_until(
        &self,
        pool: String,
        wallet: String,
        base: super::super::base::BaseRpc,
        stop: &CancellationToken,
        reserve_probe: Option<bool>,
    ) -> Option<BalanceObservation> {
        let mut observation = tokio::select! {
            biased;
            _ = stop.cancelled() => return None,
            owner = async { self.balance_acquisition_owner(&wallet).await.lock_owned().await } => owner,
        };
        if observation.due.is_some_and(|due| Instant::now() < due) {
            let result = match &observation.outcome {
                Outcome::Value(value) => Ok(*value),
                Outcome::Unavailable => {
                    Err(anyhow::anyhow!("advisory balance observation unavailable"))
                }
                Outcome::StoreUnavailable => Err(anyhow::Error::new(BalanceStoreUnavailable)),
                Outcome::RpcFailure(error) => Err(anyhow::Error::new(error.clone())),
            };
            return Some(BalanceObservation {
                result,
                next_due: observation.due,
            });
        }
        let (group, id) = (pool.clone(), wallet.clone());
        let result = match self
            .call_retrying(move |s| {
                let query = if let Some(probe_ready) = reserve_probe {
                    s.reserve_probe_query(&group, &id, probe_ready)?
                } else {
                    None
                };
                Ok((s.begin_balance(&group, &id)?, query))
            })
            .await
        {
            Ok((address, query)) => tokio::select! {
                biased;
                _ = stop.cancelled() => return None,
                result = self.acquire_balance(&base, &pool, &wallet, &address, query) => result,
            },
            Err(error) if error.is::<super::balances::AdvisoryIdentityUnavailable>() => Err(error),
            Err(error) if super::database_busy(&error) => {
                return Some(BalanceObservation {
                    result: Err(error.context(BalanceStoreUnavailable)),
                    next_due: None,
                });
            }
            Err(error) => Err(error.context(BalanceStoreUnavailable)),
        };
        if result
            .as_ref()
            .is_err_and(|error| error.is::<super::super::base::LocalCapacityUnavailable>())
        {
            return Some(BalanceObservation {
                result,
                next_due: None,
            });
        }
        let value = result.as_ref().ok().copied();
        let published = if result
            .as_ref()
            .is_err_and(|error| error.is::<BalanceStoreUnavailable>())
        {
            Ok(())
        } else {
            self.call_retrying(move |s| s.finish_balance(&pool, &wallet, value))
                .await
        };
        observation.failures = if result.is_ok() && published.is_ok() {
            0
        } else {
            observation.failures.saturating_add(1)
        };
        observation.due = Some(Instant::now() + retry_delay(observation.failures));
        observation.outcome = if published.is_err()
            || result
                .as_ref()
                .err()
                .is_some_and(|error| error.is::<BalanceStoreUnavailable>())
        {
            Outcome::StoreUnavailable
        } else if let Some(failure) = result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<super::super::base::RpcFailure>())
        {
            // Retain only the existing content-free labels/numeric codes,
            // never arbitrary upstream error prose or credential-bearing causes.
            Outcome::RpcFailure(failure.clone())
        } else {
            value.map_or(Outcome::Unavailable, Outcome::Value)
        };
        Some(BalanceObservation {
            result: published
                .map_err(|error| error.context(BalanceStoreUnavailable))
                .and(result),
            next_due: observation.due,
        })
    }
    async fn acquire_balance(
        &self,
        base: &super::super::base::BaseRpc,
        pool: &str,
        wallet: &str,
        address: &str,
        query: Option<super::super::base::ChainQuery>,
    ) -> Result<U256> {
        let Some(query) = query else {
            return base.current_balance(address).await;
        };
        let view = match base.view(query).await {
            Err(error) if error.is::<super::super::base::LocalCapacityUnavailable>() => {
                return Err(error);
            }
            other => other,
        };
        let gate = self.group_gate(pool).context(BalanceStoreUnavailable)?;
        let (pool, wallet) = (pool.to_owned(), wallet.to_owned());
        let guard = Arc::new(gate.lock_owned().await);
        self.call_with_guard(guard, move |s| match view {
            Ok(view) => {
                let value = s
                    .publish_reserve_probe(&pool, &wallet, view)
                    .context(BalanceStoreUnavailable)?;
                s.funding_changes.notify_one();
                Ok(value)
            }
            Err(error) => {
                s.record_base_failure(&error)
                    .context(BalanceStoreUnavailable)?;
                Err(error)
            }
        })
        .await
    }
}
