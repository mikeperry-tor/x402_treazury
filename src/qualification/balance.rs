//! Admission-time accounting; never infer free balance from seller receipts.
use alloy_primitives::{B256, U256};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

/// Version two distinguishes exact block balances from the conservative amount
/// used by admission. Both block anchors retain their original observations.
pub(crate) fn observed_balance(
    observation: &crate::rotation::base::evidence::BalanceObservation,
) -> Value {
    json!({
        "schema_version": 2,
        "confirmed_balance_atomic": observation.confirmed.amount.to_string(),
        "latest_balance_atomic": observation.latest.amount.to_string(),
        "conservative_balance_atomic": observation.available().to_string(),
        "block_height": observation.confirmed.anchor.height,
        "block_hash": observation.confirmed.anchor.hash,
        "latest_block_height": observation.latest.anchor.height,
        "latest_block_hash": observation.latest.anchor.hash,
    })
}

pub(crate) fn parse_atomic(text: &str) -> Result<U256> {
    ensure!(
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()),
        "atomic amount must be base-10 ASCII digits"
    );
    Ok(U256::from_str_radix(text, 10)?)
}

pub fn conservative_balance(evidence: &Value) -> Result<U256> {
    let amount = |field: &str| -> Result<U256> {
        parse_atomic(evidence[field].as_str().context("balance amount missing")?)
    };
    ensure!(
        evidence["schema_version"] == 2,
        "unknown balance evidence version"
    );
    let confirmed = amount("confirmed_balance_atomic")?;
    let latest = amount("latest_balance_atomic")?;
    let conservative = amount("conservative_balance_atomic")?;
    ensure!(
        conservative == confirmed.min(latest),
        "conservative balance disagrees with exact observations"
    );
    let height = evidence["block_height"]
        .as_u64()
        .context("confirmed balance height missing")?;
    let latest_height = evidence["latest_block_height"]
        .as_u64()
        .context("latest balance height missing")?;
    ensure!(
        latest_height > height,
        "invalid balance observation heights"
    );
    for field in ["block_hash", "latest_block_hash"] {
        evidence[field]
            .as_str()
            .context("balance hash missing")?
            .parse::<B256>()?;
    }
    Ok(conservative)
}

#[cfg(test)]
fn validate_admission_balance(payment: &Value) -> Result<()> {
    let slot = payment
        .get("reserve_slot")
        .context("admission reserve slot missing")?;
    let generation = payment
        .get("claim_generation")
        .context("admission claim generation missing")?;
    validate(
        payment["ownership_evidence_version"].as_u64(),
        payment["payer_role"].as_str(),
        (!slot.is_null())
            .then(|| slot.as_str().context("invalid reserve slot"))
            .transpose()?,
        (!generation.is_null())
            .then(|| generation.as_u64().context("invalid claim generation"))
            .transpose()?,
        payment["amount"]
            .as_str()
            .context("admitted amount missing")?,
        &payment["balance_evidence"],
    )
}

impl super::events::AdmissionEvidence {
    pub fn validate_admission_balance(&self) -> Result<()> {
        validate(
            Some(self.ownership_evidence_version.into()),
            Some(&self.payer_role),
            self.reserve_slot.as_deref(),
            self.claim_generation,
            &self.amount,
            &self.balance_evidence,
        )
    }
}

impl super::events::ApplicationPayment {
    pub fn validate_admission_balance(&self) -> Result<()> {
        validate(
            Some(self.ownership_evidence_version.into()),
            Some(&self.payer_role),
            self.reserve_slot.as_deref(),
            self.claim_generation,
            &self.amount,
            &self.balance_evidence,
        )
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AdvisoryBalanceEvidence {
    #[allow(dead_code)]
    schema_version: u64,
    #[serde(deserialize_with = "super::state::required_nullable")]
    estimate_atomic: Option<String>,
}

fn validate(
    version: Option<u64>,
    role: Option<&str>,
    slot: Option<&str>,
    generation: Option<u64>,
    amount: &str,
    evidence: &Value,
) -> Result<()> {
    ensure!(
        version == Some(1),
        "unknown admission ownership evidence version"
    );
    match role {
        Some("READY") => ensure!(
            matches!(slot, Some("small" | "large")) && generation.is_some(),
            "READY admission lacks exact reserve claim"
        ),
        Some("ACTIVE" | "RETAINED") => ensure!(
            slot.is_none() && generation.is_none(),
            "non-reserve admission carries a reserve claim"
        ),
        _ => anyhow::bail!("admission payer role is not payment eligible"),
    }
    let cost = parse_atomic(amount)?;
    if evidence.get("schema_version") == Some(&Value::from(3)) {
        let advisory: AdvisoryBalanceEvidence = crate::config_io::decode_json(evidence)?;
        if let Some(estimate) = advisory.estimate_atomic.as_deref() {
            parse_atomic(estimate)?;
        }
        ensure!(cost > U256::ZERO, "zero payment amount");
        return Ok(());
    }
    let amount = |value: &Value| -> Result<U256> {
        parse_atomic(
            value
                .as_str()
                .context("admission accounting amount missing")?,
        )
    };
    let balance = conservative_balance(evidence)?;
    let before = amount(&evidence["reserved_before_atomic"])?;
    let after = amount(&evidence["reserved_after_atomic"])?;
    let available = amount(&evidence["available_after_atomic"])?;
    ensure!(
        cost > U256::ZERO && before.checked_add(cost) == Some(after),
        "admission exposure does not include exactly this payment"
    );
    ensure!(
        balance.checked_sub(after) == Some(available),
        "admission exposure exceeds conservative balance or remaining balance disagrees"
    );
    let _: B256 = evidence["block_hash"]
        .as_str()
        .context("admission balance block hash missing")?
        .parse()?;
    ensure!(
        evidence["block_height"].as_u64().is_some(),
        "admission balance block height missing"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_balances_do_not_replace_conservative_admission_arithmetic() {
        let evidence = json!({"schema_version":2,"confirmed_balance_atomic":"80","latest_balance_atomic":"30","conservative_balance_atomic":"30","reserved_before_atomic":"5","reserved_after_atomic":"12","available_after_atomic":"18","block_height":12,"block_hash":format!("0x{:064x}",1),"latest_block_height":24,"latest_block_hash":format!("0x{:064x}",2)});
        let payment = json!({"amount":"7","ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":evidence});
        validate_admission_balance(&payment).unwrap();
        for (field, value) in [
            ("schema_version", json!(4)),
            ("schema_version", Value::Null),
            ("latest_balance_atomic", Value::Null),
            ("conservative_balance_atomic", json!("80")),
            ("confirmed_balance_atomic", json!("0x50")),
            ("latest_balance_atomic", json!("3_0")),
            ("reserved_before_atomic", json!("0x5")),
            ("reserved_after_atomic", json!("0xc")),
            ("available_after_atomic", json!("0x12")),
            ("available_after_atomic", json!("68")),
            ("latest_block_height", json!(12)),
            ("latest_block_hash", Value::Null),
        ] {
            let mut wrong = payment.clone();
            wrong["balance_evidence"][field] = value;
            assert!(validate_admission_balance(&wrong).is_err(), "{field}");
        }
        let mut incoming = payment;
        incoming["balance_evidence"]["confirmed_balance_atomic"] = json!("30");
        incoming["balance_evidence"]["latest_balance_atomic"] = json!("80");
        validate_admission_balance(&incoming).unwrap();
    }

    #[test]
    fn versioned_ownership_requires_exact_original_role_and_claim() {
        let mut payment = json!({"amount":"7","ownership_evidence_version":1,"payer_role":"READY","reserve_slot":"small","claim_generation":2,"balance_evidence":{"schema_version":2,"latest_balance_atomic":"20","conservative_balance_atomic":"20","latest_block_height":24,"latest_block_hash":format!("0x{:064x}",2),"confirmed_balance_atomic":"20","reserved_before_atomic":"5","reserved_after_atomic":"12","available_after_atomic":"8","block_height":12,"block_hash":format!("0x{:064x}",1)}});
        validate_admission_balance(&payment).unwrap();
        for (field, value) in [
            ("ownership_evidence_version", json!(2)),
            ("payer_role", json!("RETIRED")),
            ("reserve_slot", Value::Null),
            ("claim_generation", json!(-1)),
        ] {
            let mut wrong = payment.clone();
            wrong[field] = value;
            assert!(validate_admission_balance(&wrong).is_err(), "{field}");
        }
        payment["payer_role"] = json!("RETAINED");
        assert!(validate_admission_balance(&payment).is_err());
        payment["reserve_slot"] = Value::Null;
        payment["claim_generation"] = Value::Null;
        validate_admission_balance(&payment).unwrap();
        payment["claim_generation"] = json!(2);
        assert!(validate_admission_balance(&payment).is_err());
        payment["claim_generation"] = Value::Null;
        payment.as_object_mut().unwrap().remove("reserve_slot");
        assert!(validate_admission_balance(&payment).is_err());
    }
    #[test]
    fn advisory_admission_requires_authority_but_not_balance_or_solvency() {
        let mut payment = json!({"amount":"7","ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":3,"estimate_atomic":null}});
        validate_admission_balance(&payment).unwrap();
        payment["balance_evidence"]["estimate_atomic"] = json!("0");
        validate_admission_balance(&payment).unwrap();
        for invalid in [
            json!([3, null]),
            json!({"schema_version":3}),
            json!({"schema_version":3,"estimate_atomic":0}),
            json!({"schema_version":3,"estimate_atomic":"-1"}),
            json!({"schema_version":3,"estimate_atomic":"0x10"}),
            json!({"schema_version":3,"estimate_atomic":"1_000"}),
            json!({"schema_version":3,"estimate_atomic":null,"extra":1}),
        ] {
            let mut wrong = payment.clone();
            wrong["balance_evidence"] = invalid;
            assert!(validate_admission_balance(&wrong).is_err());
        }
        for bad_amount in ["0x7", "1_000", "+7"] {
            let mut wrong = payment.clone();
            wrong["amount"] = json!(bad_amount);
            assert!(validate_admission_balance(&wrong).is_err(), "{bad_amount}");
        }
        payment["ownership_evidence_version"] = Value::Null;
        assert!(validate_admission_balance(&payment).is_err());
        payment["ownership_evidence_version"] = json!(1);
        payment["amount"] = json!("0");
        assert!(validate_admission_balance(&payment).is_err());
    }
    #[test]
    fn accounting_rejects_overspending_missing_exposure_and_arithmetic_overflow() {
        let payment = json!({"amount":"7","ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":2,"latest_balance_atomic":"20","conservative_balance_atomic":"20","latest_block_height":24,"latest_block_hash":format!("0x{:064x}",2),"confirmed_balance_atomic":"20","reserved_before_atomic":"5","reserved_after_atomic":"12","available_after_atomic":"8","block_height":12,"block_hash":format!("0x{:064x}",1)}});
        validate_admission_balance(&payment).unwrap();
        for (field, value) in [
            ("confirmed_balance_atomic", json!("11")),
            ("reserved_before_atomic", json!("0")),
            ("reserved_after_atomic", json!("7")),
            ("available_after_atomic", json!("9")),
            ("block_hash", Value::Null),
            ("block_height", json!(-1)),
            ("reserved_before_atomic", json!(U256::MAX.to_string())),
        ] {
            let mut wrong = payment.clone();
            wrong["balance_evidence"][field] = value;
            assert!(validate_admission_balance(&wrong).is_err(), "{field}");
        }
        let mut overspent = payment.clone();
        for field in [
            "confirmed_balance_atomic",
            "latest_balance_atomic",
            "conservative_balance_atomic",
        ] {
            overspent["balance_evidence"][field] = json!("11");
        }
        assert!(
            validate_admission_balance(&overspent)
                .unwrap_err()
                .to_string()
                .contains("admission exposure exceeds")
        );
        assert!(validate_admission_balance(&json!({"amount":"7"})).is_err());
        let mut zero = payment;
        zero["amount"] = json!("0");
        assert!(validate_admission_balance(&zero).is_err());
    }
}
