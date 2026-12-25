//! Structural lifecycle checks over case-correlated durable observations.
//! These helpers grant no execution, allocation or payment authority.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[path = "lifecycle_restart.rs"]
pub mod restart;

use super::state::{LifecycleJob, LifecycleSnapshot};
use crate::rotation::store::{AddressStatus, PoolStatus, ReserveClaimStatus};

fn index<T>(items: &[T], id: impl Fn(&T) -> &str) -> Result<BTreeMap<&str, &T>> {
    let mut map = BTreeMap::new();
    for item in items {
        let key = id(item);
        ensure!(!key.is_empty(), "lifecycle identity missing");
        ensure!(
            map.insert(key, item).is_none(),
            "duplicate lifecycle identity"
        );
    }
    Ok(map)
}

pub fn snapshot(raw: &Value) -> Result<LifecycleSnapshot> {
    decode_snapshot(raw)
}

fn decode_snapshot<Job: serde::de::DeserializeOwned>(
    raw: &Value,
) -> Result<LifecycleSnapshot<Job>> {
    let state: LifecycleSnapshot<Job> =
        super::records::decode(raw).context("invalid lifecycle snapshot")?;
    ensure!(
        state.schema_version == 2 && !state.treasury_id.is_empty(),
        "unsupported lifecycle evidence version"
    );
    for pool in &state.pools {
        ensure!(pool.generation >= 0, "invalid pool generation");
        ensure!(
            pool.reserve_claims.iter().all(|c| c.generation >= 0),
            "replacement claim generation mismatch"
        );
    }
    Ok(state)
}

type Wallets<'a> = BTreeMap<&'a str, &'a AddressStatus>;
/// Prove readiness from the current claim, destination and confirmed submission.
pub fn refill_ready(raw: &Value, pool: &str, job: &str, generation: u64) -> Result<bool> {
    let state = snapshot(raw)?;
    let pools = index(&state.pools, |p| &p.id)?;
    let selected = pools.get(pool).context("rotation pool missing")?;
    ensure!(
        u64::try_from(selected.generation)? == generation,
        "unexpected promotion while awaiting refill"
    );
    let jobs = index(&state.funding_jobs, |j| &j.id)?;
    let job = jobs.get(job).context("replacement job disappeared")?;
    ensure!(job.pool_id == pool, "refill job changed pool");
    if !job.status()?.is_ready_for_refill() {
        return Ok(false);
    }
    let wallets = index(&selected.addresses, |w| &w.id)?;
    let wallet = wallets
        .get(job.wallet_id.as_str())
        .context("replacement wallet missing")?;
    ensure!(
        wallet.role == "READY" && wallet.address == job.recipient && wallet.target == job.target,
        "completed refill wallet binding/role mismatch"
    );
    let claims = claims(selected)?;
    let mut matching = claims
        .values()
        .filter(|claim| claim.wallet_id.as_ref() == Some(&wallet.id));
    let claim = matching.next().context("refill current claim missing")?;
    ensure!(
        matching.next().is_none()
            && wallet.destination_recorded
            && wallet.destination_disputed.is_none()
            && claim.enabled
            && claim.destination_ready,
        "completed refill lacks undisputed destination support"
    );
    let operations = index(&state.source_operations, |o| &o.operation_id)?;
    let source = operations
        .get(job.operation_id.as_str())
        .context("completed refill source operation missing")?;
    ensure!(
        source.submission == "CONFIRMED" && source.attempts == 1,
        "refill requires one confirmed source submission"
    );
    Ok(true)
}

// Allocation establishes identity only. Status observations never prove
// service until the full LifecycleJob decoder accepts both endpoints.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Allocation {
    id: String,
    pool_id: String,
    wallet_id: String,
    recipient: String,
    target: String,
    #[serde(rename = "pool_name")]
    _name: String,
    #[serde(rename = "operation_id")]
    _operation: Option<String>,
    #[serde(rename = "quoted")]
    _quoted: Option<serde::de::IgnoredAny>,
    #[serde(rename = "source_status")]
    _source: Option<serde::de::IgnoredAny>,
    #[serde(rename = "provider_outcome")]
    _provider: Option<serde::de::IgnoredAny>,
    #[serde(rename = "credit_recorded")]
    _credit: Option<serde::de::IgnoredAny>,
    #[serde(rename = "complete")]
    _complete: Option<serde::de::IgnoredAny>,
    #[serde(rename = "timed_out")]
    _timeout: Option<serde::de::IgnoredAny>,
}

/// Verify current reserve consumption. None retains a proven vacant replacement.
pub fn consumed_reserve(before: &Value, after: &Value, pool: &str) -> Result<Option<String>> {
    Ok(consumption(before, after, pool)?.0)
}

/// Return the original claim alongside its replacement job, if allocated.
pub fn consumption(
    before: &Value,
    after: &Value,
    pool: &str,
) -> Result<(Option<String>, ReserveClaimStatus)> {
    let before = decode_snapshot::<Allocation>(before)?;
    let after = decode_snapshot::<Allocation>(after)?;
    ensure!(
        before.treasury_id == after.treasury_id,
        "capacity lifecycle schema/treasury mismatch"
    );
    let old_pools = index(&before.pools, |p| &p.id)?;
    let new_pools = index(&after.pools, |p| &p.id)?;
    let old = old_pools.get(pool).context("previous pool missing")?;
    let new = new_pools.get(pool).context("current pool missing")?;
    ensure!(
        old.name == new.name && old.generation == new.generation,
        "capacity group identity changed"
    );
    let original = index(&old.addresses, |w| &w.id)?;
    let current = index(&new.addresses, |w| &w.id)?;
    let mut active = current.values().filter(|w| w.role == "ACTIVE");
    let payer = active
        .next()
        .context("required lifecycle wallet role missing")?;
    ensure!(active.next().is_none(), "duplicate lifecycle wallet role");
    let previous = original
        .get(payer.id.as_str())
        .context("new payer was not existing inventory")?;
    ensure!(
        previous.role == "READY" && previous.destination_recorded,
        "new payer did not consume funded reserve inventory"
    );
    let (consumed, claim) = consumed_claim(old, new, payer)?;
    preserve_wallets(&original, &current, payer)?;
    let Some(id) = claim.wallet_id.as_deref() else {
        ensure!(
            original.len() == current.len(),
            "vacant consumption changed inventory"
        );
        verify_jobs(&before, &after, pool, None)?;
        return Ok((None, consumed.clone()));
    };
    let wallet = current.get(id).context("replacement wallet missing")?;
    ensure!(
        !original.contains_key(id) && current.len() == original.len() + 1,
        "consumption did not retain inventory and allocate exactly its replacement"
    );
    let address: alloy_primitives::Address = wallet.address.parse()?;
    for p in &before.pools {
        for prior in index(&p.addresses, |w| &w.id)?.values() {
            ensure!(
                prior.address.parse::<alloy_primitives::Address>()? != address,
                "replacement reused an address"
            );
        }
    }
    let job = verify_jobs(&before, &after, pool, Some(wallet))?;
    ensure!(
        matches!(wallet.role.as_str(), "ALLOCATED" | "READY"),
        "invalid replacement role"
    );
    ensure!(
        (wallet.role == "READY") == wallet.destination_recorded
            && (!wallet.destination_recorded || claim.destination_ready),
        "replacement readiness lacks exact destination support"
    );
    Ok((job, consumed.clone()))
}

fn claims(pool: &PoolStatus) -> Result<BTreeMap<&str, &ReserveClaimStatus>> {
    let mut map = BTreeMap::new();
    for c in &pool.reserve_claims {
        ensure!(
            matches!(c.slot.as_str(), "small" | "large"),
            "invalid reserve slot"
        );
        ensure!(
            map.insert(c.slot.as_str(), c).is_none(),
            "duplicate reserve slot"
        );
    }
    Ok(map)
}
fn consumed_claim<'a>(
    old: &'a PoolStatus,
    new: &'a PoolStatus,
    payer: &AddressStatus,
) -> Result<(&'a ReserveClaimStatus, &'a ReserveClaimStatus)> {
    let before = claims(old)?;
    let after = claims(new)?;
    let (slot, claim) = before
        .iter()
        .find(|(_, c)| c.wallet_id.as_deref() == Some(&payer.id))
        .context("consumed payer has no original claim")?;
    ensure!(
        claim.enabled && claim.destination_ready,
        "consumed reserve was not ready"
    );
    let replacement = after
        .get(slot)
        .context("consumed reserve slot disappeared")?;
    ensure!(
        claim.generation.checked_add(1) == Some(replacement.generation) && replacement.enabled,
        "replacement claim generation mismatch"
    );
    for (other, saved) in &before {
        ensure!(
            other == slot || after.get(other) == Some(saved),
            "unrelated reserve changed during measured consumption"
        );
    }
    Ok((*claim, replacement))
}
fn preserve_wallets(
    before: &Wallets<'_>,
    after: &Wallets<'_>,
    payer: &AddressStatus,
) -> Result<()> {
    for (id, w) in before {
        let saved = after.get(id).context("consumption lost wallet")?;
        ensure!(
            w.address == saved.address && w.target == saved.target,
            "consumption changed immutable wallet identity"
        );
        let expected = if w.id == payer.id {
            "ACTIVE"
        } else if w.role == "ACTIVE" {
            "RETAINED"
        } else {
            &w.role
        };
        if expected == "RETAINED" && saved.role == "RETIRED" {
            let record = saved
                .retirement
                .as_ref()
                .context("retirement support missing")?;
            let amount = |s: &str| s.parse::<alloy_primitives::U256>();
            let remainder = amount(&record.confirmed_amount)?.max(amount(&record.latest_amount)?);
            ensure!(
                remainder == amount(&record.observed_bound)?
                    && remainder <= amount(&record.accepted_maximum)?,
                "retirement remainder support mismatch"
            );
        } else {
            ensure!(
                saved.role == expected,
                "unexpected consumption role transition"
            );
        }
    }
    Ok(())
}
fn verify_jobs(
    before: &LifecycleSnapshot<Allocation>,
    after: &LifecycleSnapshot<Allocation>,
    pool: &str,
    wallet: Option<&AddressStatus>,
) -> Result<Option<String>> {
    let old = index(&before.funding_jobs, |j| &j.id)?;
    let new = index(&after.funding_jobs, |j| &j.id)?;
    let mut additions = new
        .values()
        .filter(|j| !old.contains_key(j.id.as_str()) && j.pool_id == pool);
    let vacant = wallet.is_none();
    ensure!(
        !vacant || additions.next().is_none(),
        "vacant consumption unexpectedly allocated selected inventory"
    );
    for (id, j) in old.iter() {
        let saved = new.get(id).context(if vacant {
            "vacant consumption lost funding history"
        } else {
            "consumption lost funding job"
        })?;
        ensure!(
            j.pool_id == saved.pool_id
                && j.wallet_id == saved.wallet_id
                && j.recipient == saved.recipient
                && j.target == saved.target,
            if vacant {
                "vacant consumption changed funding identity"
            } else {
                "funding identity changed"
            }
        );
    }
    let Some(wallet) = wallet else {
        return Ok(None);
    };
    let job = additions
        .next()
        .context("replacement funding job missing")?;
    ensure!(
        additions.next().is_none()
            && job.wallet_id == wallet.id
            && job.recipient == wallet.address
            && job.target == wallet.target,
        "replacement funding correlation differs"
    );
    Ok(Some(job.id.clone()))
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
        super::records::decode(job).context("lifecycle job evidence missing or malformed")?;
    validate_status(status)
}
pub(crate) fn job_status(job: &crate::rotation::store::funding::FundingJob) -> Result<CurrentJob> {
    validate_status(CurrentJob {
        complete: job.complete,
        quoted: job.quoted,
        timed_out: job.timed_out,
        credit_recorded: job.credit_recorded,
        provider_outcome: job.provider_outcome.clone(),
        source_status: job.source_status.clone(),
    })
}
impl LifecycleJob {
    fn status(&self) -> Result<CurrentJob> {
        validate_status(CurrentJob {
            complete: self.complete,
            quoted: self.quoted,
            timed_out: self.timed_out,
            credit_recorded: self.credit_recorded,
            provider_outcome: self.provider_outcome.clone(),
            source_status: self.source_status.clone(),
        })
    }
}
fn validate_status(status: CurrentJob) -> Result<CurrentJob> {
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
#[derive(Deserialize)]
struct Admission {
    case: String,
    session: String,
    attempt_id: String,
    pool: String,
    address: String,
    amount: String,
    admitted_micros: Option<u64>,
    lifecycle: Option<Value>,
}
impl Admission {
    fn key(&self) -> (&str, &str, &str) {
        (&self.case, &self.session, &self.attempt_id)
    }
}
#[derive(Deserialize)]
struct Receipt {
    case: String,
    session: String,
    attempt_id: String,
    receipt: Response,
}
impl Receipt {
    fn key(&self) -> (&str, &str, &str) {
        (&self.case, &self.session, &self.attempt_id)
    }
}
#[derive(Deserialize)]
struct Response {
    classification: String,
    transaction: String,
    lifecycle: Option<Observation>,
    signed_request_started_micros: Option<u64>,
    response_observed_micros: Option<u64>,
}
#[derive(Deserialize)]
struct Observation {
    state: Option<Value>,
    observed_micros: Option<u64>,
}
#[derive(Deserialize)]
struct Debit {
    case: String,
    session: String,
    attempt_id: String,
    status: String,
    proof: Proof,
}
impl Debit {
    fn key(&self) -> (&str, &str, &str) {
        (&self.case, &self.session, &self.attempt_id)
    }
}
#[derive(Deserialize)]
struct Proof {
    payer: String,
    amount_atomic: String,
    transaction: String,
}
/// Require one paid request bracketed by two pending observations.
/// The caller authenticates the debit against the canonical journal.
pub fn refill_service(
    payment: &Value,
    receipt: &Value,
    debit: &Value,
    job: &str,
) -> Result<Option<Value>> {
    let payment: Admission = super::records::decode(payment)?;
    let receipt: Receipt = super::records::decode(receipt)?;
    let debit: Debit = super::records::decode(debit)?;
    ensure!(
        !payment.case.is_empty()
            && !payment.session.is_empty()
            && !payment.attempt_id.is_empty()
            && payment.key() == receipt.key()
            && payment.key() == debit.key(),
        "refill service payment correlation mismatch"
    );
    let response = receipt.receipt;
    ensure!(
        response.classification == "seller_success" && debit.status == "verified",
        "refill service requires a verified paid success"
    );
    let proof = debit.proof;
    ensure!(
        proof.payer.parse::<alloy_primitives::Address>()?
            == payment.address.parse::<alloy_primitives::Address>()?
            && proof.amount_atomic == payment.amount
            && proof.transaction == response.transaction,
        "refill debit differs from payment or receipt"
    );
    let (Some(before), Some(observation)) = (payment.lifecycle, response.lifecycle) else {
        return Ok(None);
    };
    let Some(after) = observation.state else {
        return Ok(None);
    };
    let (Ok(before), Ok(after)) = (snapshot(&before), snapshot(&after)) else {
        return Ok(None);
    };
    ensure!(
        before.treasury_id == after.treasury_id,
        "refill observation treasury mismatch"
    );
    let old_jobs = index(&before.funding_jobs, |j| &j.id)?;
    let new_jobs = index(&after.funding_jobs, |j| &j.id)?;
    let Some(old) = old_jobs.get(job) else {
        return Ok(None);
    };
    let new = new_jobs
        .get(job)
        .context("observed refill job disappeared")?;
    ensure!(
        old.pool_id == new.pool_id
            && old.wallet_id == new.wallet_id
            && old.recipient == new.recipient
            && old.operation_id == new.operation_id,
        "refill job binding or operation changed during call"
    );
    let (Ok(old_status), Ok(new_status)) = (old.status(), new.status()) else {
        return Ok(None);
    };
    if !old_status.is_pending() || !new_status.is_pending() {
        return Ok(None);
    }
    let times = [
        payment.admitted_micros,
        response.signed_request_started_micros,
        response.response_observed_micros,
        observation.observed_micros,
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
        json!({"case":payment.case,"job":job,"pool":old.pool_id,"payment_pool":payment.pool,"pending_before":old_status.stage(),"pending_after":new_status.stage(),"scope":"verified paid signed-request future through final headers bracketed by same-job pending observations in one application session"}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("lifecycle_capacity_tests.rs");
    #[test]
    fn positional_status_and_allocations_do_not_establish_consumption() {
        assert!(parse_job(&json!([false, false, true, false, "BROADCAST", null])).is_err());
        let (before, mut after) = capacity_fixture();
        let job = &after["funding_jobs"][0];
        let positional = json!([
            job["id"],
            job["pool_id"],
            job["wallet_id"],
            job["recipient"],
            job["target"],
            job["pool_name"],
            job["operation_id"],
            job["quoted"],
            job["source_status"],
            job["provider_outcome"],
            job["credit_recorded"],
            job["complete"],
            job["timed_out"]
        ]);
        after["funding_jobs"][0] = positional;
        assert!(consumed_reserve(&before, &after, "p").is_err());
    }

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
        let mut positional_receipt = receipt.clone();
        positional_receipt["receipt"] = json!([
            "seller_success",
            "0xtx",
            [receipt["receipt"]["lifecycle"]["state"], 40],
            20,
            30
        ]);
        assert!(refill_service(&payment, &positional_receipt, &debit, "replacement").is_err());
        let mut positional_debit = debit.clone();
        positional_debit["proof"] = json!([format!("0x{:040x}", 2), "7", "0xtx"]);
        assert!(refill_service(&payment, &receipt, &positional_debit, "replacement").is_err());
    }
}
