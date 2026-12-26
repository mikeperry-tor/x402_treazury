//! Checked estimates only. Canonical observations and actual challenges remain authoritative.
use crate::events::ApplicationPoolObservation;
use alloy_primitives::{B256, U256};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use x402_treazury::{
    config_io,
    qualification::{conservative_balance, state::LifecycleSnapshot},
    rotation::store::AddressStatus,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Balances {
    schema_version: u32,
    block_height: u64,
    block_hash: String,
    wallets: BTreeMap<String, Value>,
    unresolved: BTreeMap<String, String>,
}
#[derive(Deserialize)]
struct Anchor {
    block_height: u64,
    block_hash: String,
}

use serde_json::{Value, json};

/// Estimate calls through the first promotion-triggering payment at a reviewed fixed price.
/// Caller authenticates the observation and checks freshness before dispatch; this
/// calculation alone grants no spending or assertion of future provider pricing.
pub fn depletion_estimate(
    observation: &ApplicationPoolObservation,
    expected_price_atomic: &str,
    planned_calls: usize,
) -> Result<Value> {
    let price = number(expected_price_atomic)?;
    ensure!(price > U256::ZERO, "depletion price must be positive");
    ensure!(
        !observation.pool.is_empty() && !observation.pool_name.is_empty(),
        "depletion observation pool binding missing"
    );
    let state: LifecycleSnapshot = config_io::decode_json(&observation.state)?;
    let balances: Balances = config_io::decode_json(&observation.balances)?;
    ensure!(
        state.schema_version == 2,
        "unsupported lifecycle evidence version"
    );
    let mut matching = state.pools.iter().filter(|p| p.id == observation.pool);
    let pool = matching.next().context("observed rotation pool missing")?;
    ensure!(
        pool.generation >= 0 && pool.name == observation.pool_name && matching.next().is_none(),
        "observed pool identity mismatch"
    );
    let wallets = &pool.addresses;
    let mut payers = wallets.iter().filter(|w| w.role == "ACTIVE");
    let active = payers.next();
    ensure!(
        payers.next().is_none(),
        "duplicate wallet role in observation"
    );
    let claims = &pool.reserve_claims;
    let mut candidates = wallets
        .iter()
        .filter(|wallet| {
            wallet.role == "READY"
                && claims.iter().any(|claim| {
                    claim.enabled
                        && claim.destination_ready
                        && claim.wallet_id.as_ref() == Some(&wallet.id)
                })
        })
        .map(|wallet| Ok((available_balance(&balances, wallet)?, wallet)))
        .collect::<Result<Vec<_>>>()?;
    candidates.retain(|(amount, _)| *amount >= price);
    candidates.sort_by_key(|(amount, wallet)| (*amount, wallet.id.as_str()));
    let ready = candidates
        .first()
        .context("no current funded reserve covers reviewed price")?
        .1;
    ensure!(
        active.is_none_or(|active| active.id != ready.id),
        "active and standby identities coincide"
    );
    ensure!(balances.block_height > 0, "fresh balance block missing");
    balances.block_hash.parse::<B256>()?;
    let available = active
        .map(|active| available_balance(&balances, active))
        .transpose()?
        .unwrap_or(U256::ZERO);
    let standby = available_balance(&balances, ready)?;
    ensure!(
        standby >= price,
        "funded standby cannot cover the reviewed depletion price"
    );
    let retained_calls = wallets
        .iter()
        .filter(|wallet| wallet.role == "RETAINED")
        .try_fold(U256::ZERO, |sum, wallet| -> Result<U256> {
            ensure!(
                wallet.destination_recorded,
                "retained readiness support missing"
            );
            sum.checked_add(available_balance(&balances, wallet)? / price)
                .context("retained call estimate overflow")
        })?;
    let needed = available
        .checked_div(price)
        .context("invalid depletion price")?
        .checked_add(retained_calls)
        .context("depletion call count overflow")?
        .checked_add(U256::from(1))
        .context("depletion call count overflow")?;
    ensure!(
        needed <= U256::from(planned_calls),
        "infeasible depletion schedule: requires an estimated {needed} calls including the promotion trigger, but only {planned_calls} reviewed calls exist; expand the manifest and reservations explicitly"
    );
    let fees = needed
        .checked_mul(price)
        .context("depletion fee estimate overflow")?;
    Ok(
        json!({"pool":observation.pool,"pool_name":observation.pool_name,
        "active":active.map(|active| &active.id),"standby":ready.id,"generation":pool.generation,
        "active_available_atomic":available.to_string(),"standby_available_atomic":standby.to_string(),
        "expected_price_atomic":price.to_string(),"estimated_calls":needed.to::<u64>(),
        "estimated_depletion_fees_atomic":fees.to_string(),"planned_calls":planned_calls,
        "scope":"estimate at reviewed price, including promotion-triggering call; no payment authority or guarantee against price drift"}),
    )
}
fn number(s: &str) -> Result<U256> {
    ensure!(
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
        "depletion amount must be base-10 ASCII digits"
    );
    Ok(U256::from_str_radix(s, 10)?)
}
fn available_balance(balances: &Balances, wallet: &AddressStatus) -> Result<U256> {
    ensure!(
        balances.schema_version == 2,
        "unknown pool balance evidence version"
    );
    let evidence = balances
        .wallets
        .get(&wallet.id)
        .context("balance missing")?;
    let anchor: Anchor = config_io::decode_json(evidence)?;
    ensure!(
        anchor.block_height == balances.block_height && anchor.block_hash == balances.block_hash,
        "wallet balance lacks the observed pool anchor"
    );
    let conservative = conservative_balance(evidence)?;
    let unresolved = balances
        .unresolved
        .get(&wallet.id)
        .map(|v| number(v))
        .transpose()?
        .unwrap_or(U256::ZERO);
    let available = conservative
        .checked_sub(unresolved)
        .context("unresolved exposure exceeds conservative balance")?;
    ensure!(
        unresolved == U256::ZERO,
        "depletion baseline has unresolved authorizations; await canonical reconciliation before estimating rotation"
    );
    Ok(available)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn eval(value: &Value, expected_price_atomic: &str, planned_calls: usize) -> Result<Value> {
        let obs: ApplicationPoolObservation = config_io::decode_json(value)?;
        depletion_estimate(&obs, expected_price_atomic, planned_calls)
    }
    fn balance(confirmed: u64, latest: u64) -> Value {
        json!({"schema_version":2,"confirmed_balance_atomic":confirmed.to_string(),
            "latest_balance_atomic":latest.to_string(),"conservative_balance_atomic":confirmed.min(latest).to_string(),
            "block_height":12,"block_hash":format!("0x{:064x}",1),
            "latest_block_height":24,"latest_block_hash":format!("0x{:064x}",2)})
    }
    fn observation() -> Value {
        json!({"request":"req","session":"sess","query_started_micros":1,"observed_micros":2,"pool":"p","pool_name":"pool","state":{"schema_version":2,"state_schema_version":23,"treasury_id":"t","funding_jobs":[],"source_operations":[],"pools":[{"enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"id":"p","name":"pool","generation":3,
            "addresses":[{"id":"a","address":"addr","balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"target":"1","role":"ACTIVE","destination_recorded":true},{"id":"b","address":"addr","balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"target":"1","role":"READY","destination_recorded":true}],
            "reserve_claims":[{"slot":"small","generation":3,"enabled":true,"target_atomic":"1","maximum_output_atomic":"2","destination_ready":true,"wallet_id":"b"}]}]},
            "balances":{"schema_version":2,"block_height":12,"block_hash":format!("0x{:064x}",1),
                "wallets":{"a":balance(80,80),"b":balance(200,200)},"unresolved":{}}})
    }
    #[test]
    fn ready_only_start_estimates_the_first_payment_as_the_promotion() {
        let mut value = observation();
        value["state"]["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        value["state"]["pools"][0]["reserve_claims"] = json!([{"slot":"small","generation":1,"enabled":true,"target_atomic":"1","maximum_output_atomic":"2","destination_ready":true,"wallet_id":"b"}]);
        let estimate = eval(&value, "20", 1).unwrap();
        assert!(estimate["active"].is_null());
        assert_eq!(estimate["active_available_atomic"], "0");
        assert_eq!(estimate["standby"], "b");
        assert_eq!(estimate["estimated_calls"], 1);
        assert_eq!(estimate["estimated_depletion_fees_atomic"], "20");
        assert!(eval(&value, "20", 0).is_err());
        assert!(eval(&value, "201", 1).is_err());
        value["state"]["pools"][0]["reserve_claims"][0]["destination_ready"] = json!(false);
        assert!(eval(&value, "20", 1).is_err());
    }

    #[test]
    fn versioned_pool_observations_estimate_from_conservative_balances() {
        let mut value = observation();
        value["balances"]["wallets"]["a"] = balance(80, 30);
        value["balances"]["wallets"]["b"] = balance(200, 250);
        let estimate = eval(&value, "20", 2).unwrap();
        assert_eq!(estimate["estimated_calls"], 2);
        assert_eq!(estimate["active_available_atomic"], "30");
        assert_eq!(estimate["standby_available_atomic"], "200");
        for (pointer, replacement) in [
            ("/balances/schema_version", json!(3)),
            (
                "/balances/wallets/a/conservative_balance_atomic",
                json!("80"),
            ),
            ("/balances/wallets/a/block_height", json!(11)),
            ("/balances/wallets/a/latest_block_hash", Value::Null),
            ("/balances/wallets/a/schema_version", Value::Null),
        ] {
            let mut invalid = value.clone();
            *invalid.pointer_mut(pointer).unwrap() = replacement;
            assert!(eval(&invalid, "20", 10).is_err(), "{pointer}");
        }
    }
    #[test]
    fn current_inventory_estimate_includes_retained_capacity_and_multiple_reserves() {
        let mut value = observation();
        value["state"]["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .extend([
                json!({"id":"r","address":"addr","balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"target":"1","role":"RETAINED","destination_recorded":true}),
                json!({"id":"large","address":"addr","balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"target":"1","role":"READY","destination_recorded":true}),
            ]);
        value["balances"]["wallets"]["r"] = balance(40, 40);
        value["balances"]["wallets"]["large"] = balance(500, 500);
        value["state"]["pools"][0]["reserve_claims"] = json!([
            {"slot":"small","generation":1,"enabled":true,"target_atomic":"1","maximum_output_atomic":"2","destination_ready":true,"wallet_id":"b"},
            {"slot":"large","generation":1,"enabled":true,"target_atomic":"1","maximum_output_atomic":"2","destination_ready":true,"wallet_id":"large"}]);
        let estimate = eval(&value, "20", 7).unwrap();
        assert_eq!(estimate["estimated_calls"], 7);
        assert_eq!(estimate["standby"], "b");
        assert!(eval(&value, "20", 6).is_err());
    }
    #[test]
    fn estimate_includes_trigger_reservations_and_exact_division_boundary() {
        let value = observation();
        assert_eq!(eval(&value, "20", 5).unwrap()["estimated_calls"], 5);
        assert!(eval(&value, "20", 4).is_err());
        assert_eq!(eval(&value, "21", 4).unwrap()["estimated_calls"], 4);
        let mut empty = value;
        empty["balances"]["wallets"]["a"] = balance(0, 0);
        assert_eq!(eval(&empty, "20", 1).unwrap()["estimated_calls"], 1);
    }
    #[test]
    fn missing_or_inconsistent_balances_cannot_estimate_depletion() {
        for (pointer, value) in [
            ("/balances/wallets/a", Value::Null),
            ("/balances/wallets/b", Value::Null),
            (
                "/balances/wallets/a/confirmed_balance_atomic",
                json!("not-a-number"),
            ),
            ("/balances/wallets/b", balance(1, 1)),
            ("/balances/block_hash", json!("invalid")),
            ("/state/pools/0/addresses/1/role", json!("ALLOCATED")),
        ] {
            let mut o = observation();
            *o.pointer_mut(pointer).unwrap() = value;
            assert!(eval(&o, "20", 10).is_err(), "{pointer}");
        }
        let mut pending = observation();
        pending["balances"]["unresolved"]["a"] = json!("20");
        assert!(
            eval(&pending, "20", 10)
                .unwrap_err()
                .to_string()
                .contains("unresolved authorizations")
        );
        pending["balances"]["unresolved"]["a"] = json!("101");
        assert!(eval(&pending, "20", 10).is_err());
        assert!(eval(&observation(), "0", 10).is_err());
        let mut unsupported = observation();
        unsupported["state"]["schema_version"] = Value::Null;
        assert!(eval(&unsupported, "20", 10).is_err());
        let mut huge = observation();
        for field in [
            "confirmed_balance_atomic",
            "latest_balance_atomic",
            "conservative_balance_atomic",
        ] {
            huge["balances"]["wallets"]["a"][field] = json!(U256::MAX.to_string());
        }
        huge["balances"]["unresolved"] = json!({});
        assert!(eval(&huge, "1", usize::MAX).is_err());
    }
}
