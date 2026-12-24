//! Structural lifecycle checks over case-correlated durable observations.
//! These helpers grant no execution, allocation or payment authority.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[path = "lifecycle_restart.rs"]
pub mod restart;

fn indexed<'a>(state: &'a Value, field: &str) -> Result<BTreeMap<&'a str, &'a Value>> {
    let mut result = BTreeMap::new();
    for value in state[field]
        .as_array()
        .context("lifecycle collection missing")?
    {
        let id = value["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("lifecycle identity missing")?;
        ensure!(
            result.insert(id, value).is_none(),
            "duplicate lifecycle identity"
        );
    }
    Ok(result)
}
fn role<'a>(wallets: &BTreeMap<&str, &'a Value>, role: &str) -> Result<&'a Value> {
    let mut matching = wallets.values().filter(|w| w["role"] == role);
    let found = *matching
        .next()
        .context("required lifecycle wallet role missing")?;
    ensure!(matching.next().is_none(), "duplicate lifecycle wallet role");
    Ok(found)
}
/// Verify current reserve consumption; None retains a proven vacant replacement.
pub fn consumed_reserve(before: &Value, after: &Value, pool: &str) -> Result<Option<String>> {
    ensure!(
        before["schema_version"] == 2
            && after["schema_version"] == 2
            && before["treasury_id"].is_string()
            && before["treasury_id"] == after["treasury_id"],
        "capacity lifecycle schema/treasury mismatch"
    );
    let old_pools = indexed(before, "pools")?;
    let new_pools = indexed(after, "pools")?;
    let old = old_pools.get(pool).context("previous pool missing")?;
    let new = new_pools.get(pool).context("current pool missing")?;
    ensure!(
        old["name"] == new["name"] && old["generation"] == new["generation"],
        "capacity group identity changed"
    );
    let old_wallets = indexed(old, "addresses")?;
    let new_wallets = indexed(new, "addresses")?;
    let payer = role(&new_wallets, "ACTIVE")?;
    let previous = old_wallets
        .get(payer["id"].as_str().context("payer identity missing")?)
        .context("new payer was not existing inventory")?;
    ensure!(
        previous["role"] == "READY" && previous["destination_recorded"] == true,
        "new payer did not consume funded reserve inventory"
    );
    let replacement_claim = consumed_claim(old, new, payer)?;
    preserve_consumption_wallets(&old_wallets, &new_wallets, payer)?;
    if replacement_claim["wallet_id"].is_null() {
        validate_vacant_consumption(before, after, pool, &old_wallets, &new_wallets)?;
        return Ok(None);
    }
    validate_allocated_consumption(
        before,
        after,
        pool,
        &old_pools,
        &old_wallets,
        &new_wallets,
        &replacement_claim,
    )
}

fn reserve_claims(value: &Value) -> Result<BTreeMap<String, Value>> {
    let mut result = BTreeMap::new();
    for claim in value["reserve_claims"]
        .as_array()
        .context("reserve claims missing")?
    {
        let slot = claim["slot"]
            .as_str()
            .filter(|s| matches!(*s, "small" | "large"))
            .context("invalid reserve slot")?;
        ensure!(
            result.insert(slot.to_owned(), claim.clone()).is_none(),
            "duplicate reserve slot"
        );
    }
    Ok(result)
}

fn consumed_claim(old: &Value, new: &Value, payer: &Value) -> Result<Value> {
    let old_claims = reserve_claims(old)?;
    let new_claims = reserve_claims(new)?;
    let (slot, claim) = old_claims
        .iter()
        .find(|(_, c)| c["wallet_id"] == payer["id"])
        .context("consumed payer has no original claim")?;
    ensure!(
        claim["enabled"] == true && claim["destination_ready"] == true,
        "consumed reserve was not ready"
    );
    let replacement_claim = new_claims
        .get(slot)
        .context("consumed reserve slot disappeared")?;
    let next = claim["generation"]
        .as_i64()
        .filter(|g| *g >= 0)
        .and_then(|g| g.checked_add(1))
        .context("replacement claim generation mismatch")?;
    ensure!(
        replacement_claim["generation"].as_i64() == Some(next)
            && replacement_claim["enabled"] == true,
        "replacement claim generation mismatch"
    );
    for (other, saved) in &old_claims {
        if other != slot {
            ensure!(
                new_claims.get(other) == Some(saved),
                "unrelated reserve changed during measured consumption"
            );
        }
    }
    Ok(replacement_claim.clone())
}

fn preserve_consumption_wallets(
    old_wallets: &BTreeMap<&str, &Value>,
    new_wallets: &BTreeMap<&str, &Value>,
    payer: &Value,
) -> Result<()> {
    for (id, wallet) in old_wallets {
        let saved = new_wallets.get(id).context("consumption lost wallet")?;
        ensure!(
            saved["address"] == wallet["address"] && saved["target"] == wallet["target"],
            "consumption changed immutable wallet identity"
        );
        let expected = if wallet["id"] == payer["id"] {
            "ACTIVE"
        } else if wallet["role"] == "ACTIVE" {
            "RETAINED"
        } else {
            wallet["role"].as_str().context("wallet role missing")?
        };
        let later_retirement = if expected == "RETAINED" && saved["role"] == "RETIRED" {
            let record = &saved["retirement"];
            let amount = |field: &str| -> Result<alloy_primitives::U256> {
                Ok(record[field]
                    .as_str()
                    .context("retirement support missing")?
                    .parse()?)
            };
            let remainder = amount("confirmed_amount")?.max(amount("latest_amount")?);
            ensure!(
                remainder == amount("observed_bound")? && remainder <= amount("accepted_maximum")?,
                "retirement remainder support mismatch"
            );
            true
        } else {
            false
        };
        ensure!(
            saved["role"] == expected || later_retirement,
            "unexpected consumption role transition"
        );
    }
    Ok(())
}

fn validate_vacant_consumption(
    before: &Value,
    after: &Value,
    pool: &str,
    old_wallets: &BTreeMap<&str, &Value>,
    new_wallets: &BTreeMap<&str, &Value>,
) -> Result<()> {
    ensure!(
        new_wallets.len() == old_wallets.len(),
        "vacant consumption changed inventory"
    );
    let old_jobs = indexed(before, "funding_jobs")?;
    let new_jobs = indexed(after, "funding_jobs")?;
    ensure!(
        !new_jobs
            .iter()
            .any(|(id, job)| !old_jobs.contains_key(*id) && job["pool_id"] == pool),
        "vacant consumption unexpectedly allocated selected inventory"
    );
    for (id, job) in &old_jobs {
        let saved = new_jobs
            .get(id)
            .context("vacant consumption lost funding history")?;
        for field in ["pool_id", "wallet_id", "recipient", "target"] {
            ensure!(
                job[field] == saved[field],
                "vacant consumption changed funding identity"
            );
        }
    }
    Ok(())
}

fn validate_allocated_consumption(
    before: &Value,
    after: &Value,
    pool: &str,
    old_pools: &BTreeMap<&str, &Value>,
    old_wallets: &BTreeMap<&str, &Value>,
    new_wallets: &BTreeMap<&str, &Value>,
    replacement_claim: &Value,
) -> Result<Option<String>> {
    let replacement_id = replacement_claim["wallet_id"]
        .as_str()
        .context("replacement not yet allocated")?;
    let replacement = new_wallets
        .get(replacement_id)
        .context("replacement wallet missing")?;
    ensure!(
        !old_wallets.contains_key(replacement_id) && new_wallets.len() == old_wallets.len() + 1,
        "consumption did not retain inventory and allocate exactly its replacement"
    );
    let address: alloy_primitives::Address = replacement["address"]
        .as_str()
        .context("replacement address missing")?
        .parse()?;
    for previous_pool in old_pools.values() {
        for wallet in indexed(previous_pool, "addresses")?.values() {
            ensure!(
                wallet["address"]
                    .as_str()
                    .context("previous address missing")?
                    .parse::<alloy_primitives::Address>()?
                    != address,
                "replacement reused an address"
            );
        }
    }
    let old_jobs = indexed(before, "funding_jobs")?;
    let new_jobs = indexed(after, "funding_jobs")?;
    for (id, job) in &old_jobs {
        let saved = new_jobs.get(id).context("consumption lost funding job")?;
        for field in ["pool_id", "wallet_id", "recipient", "target"] {
            ensure!(job[field] == saved[field], "funding identity changed");
        }
    }
    let mut additions = new_jobs
        .iter()
        .filter(|(id, j)| !old_jobs.contains_key(*id) && j["pool_id"] == pool);
    let (id, job) = additions
        .next()
        .context("replacement funding job missing")?;
    ensure!(
        additions.next().is_none()
            && job["wallet_id"] == replacement_id
            && job["recipient"] == replacement["address"]
            && job["target"] == replacement["target"],
        "replacement funding correlation differs"
    );
    ensure!(
        matches!(replacement["role"].as_str(), Some("ALLOCATED" | "READY")),
        "invalid replacement role"
    );
    ensure!(
        (replacement["role"] == "READY") == (replacement["destination_recorded"] == true)
            && (replacement["role"] != "READY" || replacement_claim["destination_ready"] == true),
        "replacement readiness lacks exact destination support"
    );
    Ok(Some((*id).to_owned()))
}

fn required_nullable_string<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

/// Factual fields emitted by current Store lifecycle and status projections.
/// Every field is required on the wire; nullable fields must appear explicitly as `null`.
#[derive(Clone, Debug, Deserialize)]
pub struct CurrentJob {
    pub complete: bool,
    pub timed_out: bool,
    pub quoted: bool,
    pub credit_recorded: bool,
    #[serde(deserialize_with = "required_nullable_string")]
    pub source_status: Option<String>,
    #[serde(deserialize_with = "required_nullable_string")]
    pub provider_outcome: Option<String>,
}

impl CurrentJob {
    pub fn is_pending(&self) -> bool {
        !self.complete
            && !self.timed_out
            && !matches!(
                self.provider_outcome.as_deref(),
                Some("FAILED" | "REFUNDED" | "INCOMPLETE_DEPOSIT")
            )
            && self.source_status.as_deref() != Some("EXPIRED")
    }

    pub fn is_pre_preparation(&self) -> bool {
        !self.complete
            && !self.timed_out
            && !self.credit_recorded
            && self.source_status.is_none()
            && self.provider_outcome.is_none()
    }

    pub fn is_ready_for_refill(&self) -> bool {
        self.complete
            && self.credit_recorded
            && self.source_status.as_deref() == Some("CONFIRMED")
            && !self.timed_out
    }

    pub fn stage(&self) -> &str {
        self.source_status
            .as_deref()
            .unwrap_or(if self.quoted { "QUOTED" } else { "ALLOCATED" })
    }
}

/// Parse required current-schema funding-job fields without defaulting omitted keys.
pub fn parse_job(job: &Value) -> Result<CurrentJob> {
    let status =
        CurrentJob::deserialize(job).context("lifecycle job evidence missing or malformed")?;
    ensure!(
        matches!(
            status.source_status.as_deref(),
            None | Some(
                "PREPARING"
                    | "PREPARED"
                    | "BROADCAST_REQUESTED"
                    | "BROADCAST"
                    | "UNKNOWN"
                    | "CONFIRMED"
                    | "EXPIRED"
            )
        ),
        "unrecognized lifecycle source status"
    );
    ensure!(
        matches!(
            status.provider_outcome.as_deref(),
            None | Some("SUCCESS" | "FAILED" | "REFUNDED" | "INCOMPLETE_DEPOSIT")
        ),
        "unrecognized lifecycle provider outcome"
    );
    Ok(status)
}
/// A conservative full signed-request interval inside an observed pending job.
/// A fast completion or missing observation returns None, never manufactured success.
/// The caller must authenticate the canonical debit record against the run journal;
/// this structural check cannot establish chain provenance from JSON alone.
pub fn refill_service(
    payment: &Value,
    receipt: &Value,
    debit: &Value,
    job: &str,
) -> Result<Option<Value>> {
    for field in ["case", "session", "attempt_id"] {
        ensure!(
            payment[field].as_str().is_some_and(|s| !s.is_empty())
                && payment[field] == receipt[field]
                && payment[field] == debit[field],
            "refill service payment correlation mismatch"
        );
    }
    let response = &receipt["receipt"];
    ensure!(
        response["classification"] == "seller_success"
            && debit["status"] == "verified"
            && debit["proof"].is_object(),
        "refill service requires a verified paid success"
    );
    let proof = &debit["proof"];
    let payer: alloy_primitives::Address = proof["payer"]
        .as_str()
        .context("refill proof payer missing")?
        .parse()?;
    ensure!(
        payer
            == payment["address"]
                .as_str()
                .context("refill admission payer missing")?
                .parse::<alloy_primitives::Address>()?
            && proof["amount_atomic"] == payment["amount"]
            && proof["transaction"] == response["transaction"],
        "refill debit differs from payment or receipt"
    );
    let before = &payment["lifecycle"];
    let observation = &response["lifecycle"];
    if before.is_null() || observation.get("state").is_none() {
        return Ok(None);
    }
    let after = &observation["state"];
    ensure!(
        before["schema_version"] == 2
            && after["schema_version"] == 2
            && before["treasury_id"].is_string()
            && before["treasury_id"] == after["treasury_id"],
        "refill observation treasury mismatch"
    );
    let old_jobs = indexed(before, "funding_jobs")?;
    let new_jobs = indexed(after, "funding_jobs")?;
    let Some(old) = old_jobs.get(job) else {
        return Ok(None);
    };
    let new = new_jobs
        .get(job)
        .context("observed refill job disappeared")?;
    for field in ["pool_id", "wallet_id", "recipient", "operation_id"] {
        ensure!(
            !old[field].is_null() && old[field] == new[field],
            "refill job binding or operation changed during call"
        );
    }
    let (Ok(old_status), Ok(new_status)) = (parse_job(old), parse_job(new)) else {
        return Ok(None);
    };
    if !old_status.is_pending() || !new_status.is_pending() {
        return Ok(None);
    }
    let times = [
        payment["admitted_micros"].as_u64(),
        response["signed_request_started_micros"].as_u64(),
        response["response_observed_micros"].as_u64(),
        observation["observed_micros"].as_u64(),
    ];
    let Some(times) = times.into_iter().collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    ensure!(
        times.windows(2).all(|w| w[0] <= w[1]),
        "refill observation clocks disagree"
    );
    ensure!(
        times[1] < times[2],
        "refill signed-request interval has no duration"
    );
    Ok(Some(
        json!({"case":payment["case"],"job":job,"pool":old["pool_id"],"payment_pool":payment["pool"],"pending_before":old_status.stage(),"pending_after":new_status.stage(),"scope":"verified paid signed-request future through final headers bracketed by same-job pending observations in one application session"}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("lifecycle_capacity_tests.rs");
    #[test]
    fn capacity_consumption_uses_exact_slot_and_destination_not_source_completion() {
        let (before, mut after) = capacity_fixture();
        let mut vacant = after.clone();
        vacant["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .pop();
        vacant["pools"][0]["reserve_claims"][0]["wallet_id"] = Value::Null;
        vacant["funding_jobs"] = json!([]);
        assert_eq!(consumed_reserve(&before, &vacant, "p").unwrap(), None);

        assert_eq!(
            consumed_reserve(&before, &after, "p").unwrap().as_deref(),
            Some("replacement")
        );
        after["pools"][0]["addresses"][2]["role"] = json!("READY");
        after["pools"][0]["addresses"][2]["destination_recorded"] = json!(true);
        after["pools"][0]["reserve_claims"][0]["destination_ready"] = json!(true);
        after["funding_jobs"][0]["source_status"] = json!("CONFIRMED");
        assert_eq!(
            consumed_reserve(&before, &after, "p").unwrap().as_deref(),
            Some("replacement")
        );
        // A fresh reserve-only pool has no previous ACTIVE payer to retain.
        let mut fresh_before = before.clone();
        let mut fresh_after = after.clone();
        fresh_before["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        fresh_after["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        assert_eq!(
            consumed_reserve(&fresh_before, &fresh_after, "p")
                .unwrap()
                .as_deref(),
            Some("replacement")
        );
        after["pools"][0]["reserve_claims"][0]["generation"] = json!(4);
        assert!(consumed_reserve(&before, &after, "p").is_err());
    }
    #[test]
    fn paid_service_requires_both_pending_observations_and_ordered_correlated_times() {
        let (_, state) = capacity_fixture();
        let payment = json!({"case":"call","session":"s","attempt_id":"a","pool":"other_pool","admitted_micros":10,"amount":"7","address":format!("0x{:040x}",4),"lifecycle":state});
        let receipt = json!({"case":"call","session":"s","attempt_id":"a","receipt":{"classification":"seller_success","transaction":"tx","signed_request_started_micros":20,"response_observed_micros":30,"lifecycle":{"observed_micros":40,"state":state}}});
        let debit = json!({"case":"call","session":"s","attempt_id":"a","status":"verified","proof":{"payer":payment["address"],"amount_atomic":"7","transaction":"tx"}});
        let result = refill_service(&payment, &receipt, &debit, "replacement")
            .unwrap()
            .unwrap();
        assert_eq!(result["payment_pool"], "other_pool");
        for field in ["source_status", "provider_outcome"] {
            let mut invalid = payment.clone();
            invalid["lifecycle"]["funding_jobs"][0][field] = json!("UNRECOGNIZED");
            assert!(
                refill_service(&invalid, &receipt, &debit, "replacement")
                    .unwrap()
                    .is_none(),
                "{field}"
            );
        }
        for timeout in [
            None,
            Some(json!(true)),
            Some(Value::Null),
            Some(json!("false")),
            Some(json!(0)),
        ] {
            for at_start in [true, false] {
                let (mut start, mut end) = (payment.clone(), receipt.clone());
                let job = if at_start {
                    &mut start["lifecycle"]["funding_jobs"][0]
                } else {
                    &mut end["receipt"]["lifecycle"]["state"]["funding_jobs"][0]
                };
                if let Some(value) = &timeout {
                    job["timed_out"] = value.clone();
                } else {
                    job.as_object_mut().unwrap().remove("timed_out");
                }
                assert!(
                    refill_service(&start, &end, &debit, "replacement")
                        .unwrap()
                        .is_none()
                );
            }
        }
        let mut fast = receipt.clone();
        fast["receipt"]["lifecycle"]["state"]["funding_jobs"][0]["complete"] = json!(true);
        assert!(
            refill_service(&payment, &fast, &debit, "replacement")
                .unwrap()
                .is_none()
        );
        let mut missing = receipt.clone();
        missing["receipt"]["lifecycle"] = json!({"status":"unavailable"});
        assert!(
            refill_service(&payment, &missing, &debit, "replacement")
                .unwrap()
                .is_none()
        );
        for pointer in [
            "/session",
            "/receipt/lifecycle/state/funding_jobs/0/operation_id",
            "/receipt/lifecycle/state/funding_jobs/0/recipient",
        ] {
            let mut wrong = receipt.clone();
            *wrong.pointer_mut(pointer).unwrap() = json!("changed");
            assert!(
                refill_service(&payment, &wrong, &debit, "replacement").is_err(),
                "{pointer}"
            );
        }
        let mut wrong = receipt.clone();
        wrong["receipt"]["lifecycle"]["observed_micros"] = json!(25);
        assert!(refill_service(&payment, &wrong, &debit, "replacement").is_err());
        let mut wrong = debit.clone();
        wrong["proof"]["amount_atomic"] = json!("8");
        assert!(refill_service(&payment, &receipt, &wrong, "replacement").is_err());
    }
}
