//! Distinguish concurrent MCP/application/payment intervals without claiming wire timing.
use crate::manifest::{Manifest, Scenario};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

type Interval = (u64, u64);
fn interval(value: &Value, start: &str, end: &str) -> Result<Interval> {
    let begin = value[start]
        .as_u64()
        .context("concurrency start timestamp missing")?;
    let finish = value[end]
        .as_u64()
        .context("concurrency end timestamp missing")?;
    ensure!(finish >= begin, "concurrency interval runs backwards");
    Ok((begin, finish))
}
fn overlap(intervals: &[Interval]) -> bool {
    intervals.len() > 1 && intervals.iter().map(|i| i.0).max() < intervals.iter().map(|i| i.1).min()
}
fn event<'a>(events: &'a [Value], kind: &str, case: &str) -> Result<Option<&'a Value>> {
    let mut matches = events
        .iter()
        .filter(|e| e["kind"] == kind && e["detail"]["case"] == case);
    let found = matches.next().map(|e| &e["detail"]);
    ensure!(
        matches.next().is_none(),
        "duplicate concurrency evidence: {kind}"
    );
    Ok(found)
}
fn add_debit(
    nonces: &mut BTreeSet<(alloy_primitives::Address, alloy_primitives::B256)>,
    totals: &mut BTreeMap<String, alloy_primitives::U256>,
    wallet: &str,
    proof: &Value,
) -> Result<()> {
    let payer = proof["payer"]
        .as_str()
        .context("proof payer missing")?
        .parse::<alloy_primitives::Address>()?;
    let nonce = proof["nonce"]
        .as_str()
        .context("proof nonce missing")?
        .parse::<alloy_primitives::B256>()?;
    ensure!(
        nonces.insert((payer, nonce)),
        "concurrent calls reused an authorization nonce"
    );
    let amount = proof["amount_atomic"]
        .as_str()
        .context("proof amount missing")?
        .parse::<alloy_primitives::U256>()?;
    let total = totals.entry(wallet.to_owned()).or_default();
    *total = total
        .checked_add(amount)
        .context("concurrent debit total overflow")?;
    Ok(())
}
use crate::registry::decisions::{Assessment, Section, Status};
fn attempt_event<'a>(
    events: &'a [Value],
    id: &str,
    attempt: &Value,
    kind: &str,
) -> Result<Option<&'a Value>> {
    let mut rows = events.iter().filter(|e| {
        e["kind"] == kind && e["detail"]["case"] == id && e["detail"]["attempt_id"] == *attempt
    });
    let found = rows.next().map(|e| &e["detail"]);
    ensure!(rows.next().is_none(), "duplicate attempt evidence: {kind}");
    Ok(found)
}
fn payment_intervals(
    payment: &Value,
    receipt: &Value,
    app: Interval,
) -> Result<Option<(Interval, Interval)>> {
    // Older evidence is still useful, but cannot prove these interval assertions.
    if payment.get("admitted_micros").is_none()
        || receipt.get("signed_request_started_micros").is_none()
        || receipt.get("response_observed_micros").is_none()
    {
        return Ok(None);
    }
    let paid = interval(
        &json!({"start":payment["admitted_micros"],"end":receipt["response_observed_micros"]}),
        "start",
        "end",
    )?;
    let signed = interval(
        receipt,
        "signed_request_started_micros",
        "response_observed_micros",
    )?;
    ensure!(
        app.0 <= paid.0 && paid.0 <= signed.0 && signed.1 <= app.1,
        "payment timing lies outside application interval"
    );
    Ok(Some((paid, signed)))
}
fn batch(m: &Manifest, config: &Value, events: &[Value], ids: &[String]) -> Result<Assessment> {
    let outcomes = crate::registry::outcomes(events)?;
    let mut mcp = Vec::new();
    let mut application = Vec::new();
    let mut payment_work = Vec::new();
    let mut signed_requests = Vec::new();
    let mut sessions = BTreeSet::new();
    let mut wallets = BTreeSet::new();
    let mut servers = BTreeSet::new();
    let mut sources = BTreeSet::new();
    let mut nonces = BTreeSet::new();
    let mut totals: BTreeMap<String, alloy_primitives::U256> = BTreeMap::new();
    for id in ids {
        let case = m
            .cases
            .iter()
            .find(|c| &c.id == id)
            .context("concurrency case missing")?;
        let Some(driver) = event(events, "mcp_finished", id)? else {
            return Ok(Assessment::new(
                Status::Incomplete,
                json!({"reason":"missing MCP interval"}),
            ));
        };
        let Some(claim) = event(events, "application_claim", id)? else {
            return Ok(Assessment::new(
                Status::Incomplete,
                json!({"reason":"missing application acceptance"}),
            ));
        };
        let Some(done) = event(events, "application_finished", id)? else {
            return Ok(Assessment::new(
                Status::Incomplete,
                json!({"reason":"missing application completion"}),
            ));
        };
        let session = claim["session"]
            .as_str()
            .context("application session missing")?;
        ensure!(
            done["session"] == session,
            "application interval session mismatch"
        );
        sessions.insert(session);
        mcp.push(interval(driver, "mcp_started_ms", "mcp_finished_ms")?);
        let app = interval(
            &json!({"start":claim["started_micros"],"end":done["finished_micros"]}),
            "start",
            "end",
        )?;
        application.push(app);
        servers.insert(case.server.clone());
        sources.insert(case.source.clone());
        if case.unsigned {
            continue;
        }
        let payments: Vec<_> = events
            .iter()
            .filter(|e| e["kind"] == "application_payment" && e["detail"]["case"] == *id)
            .map(|e| &e["detail"])
            .collect();
        if payments.is_empty() {
            return Ok(Assessment::new(
                Status::Incomplete,
                json!({"reason":"missing payment admission"}),
            ));
        }
        for payment in payments {
            let Some(receipt) =
                attempt_event(events, id, &payment["attempt_id"], "application_receipt")?
            else {
                return Ok(Assessment::new(
                    Status::Incomplete,
                    json!({"reason":"missing seller observation for an attempted authorization"}),
                ));
            };
            let debit = attempt_event(
                events,
                id,
                &payment["attempt_id"],
                "application_debit_verified",
            )?;
            let unused = outcomes
                .get(payment["attempt_id"].as_str().context("attempt missing")?)
                .map(String::as_str)
                == Some("EXPIRED_UNUSED");
            if unused {
                ensure!(debit.is_none(), "unused authorization has a debit proof");
            } else if debit.is_none() {
                return Ok(Assessment::new(
                    Status::Incomplete,
                    json!({"reason":"attempt lacks canonical debit or proven non-use"}),
                ));
            }
            for correlated in [Some(payment), Some(receipt), debit].into_iter().flatten() {
                ensure!(
                    correlated["session"] == session
                        && correlated["attempt_id"] == payment["attempt_id"],
                    "concurrent payment correlation mismatch"
                );
            }
            let wallet = config["wallet_bindings"][&case.server][&case.source]["wallet"]
                .as_str()
                .context("reviewed wallet binding missing")?;
            ensure!(
                payment["pool_name"] == wallet,
                "concurrent payment used a different wallet binding"
            );
            wallets.insert(wallet.to_owned());
            if payment.get("balance_evidence").is_none() {
                return Ok(Assessment::new(
                    Status::Incomplete,
                    json!({"reason":"admission balance accounting not recorded by this application build"}),
                ));
            }
            x402_treazury::qualification::validate_admission_balance(payment)?;
            if let Some(debit) = debit {
                add_debit(&mut nonces, &mut totals, wallet, &debit["proof"])?;
            }
            let receipt = &receipt["receipt"];
            let Some((paid, signed)) = payment_intervals(payment, receipt, app)? else {
                return Ok(Assessment::new(
                    Status::Incomplete,
                    json!({"reason":"payment timing not recorded by this application build"}),
                ));
            };
            payment_work.push(paid);
            signed_requests.push(signed);
        }
    }
    ensure!(
        sessions.len() == 1,
        "cannot compare concurrency clocks across application sessions"
    );
    let mcp_overlap = overlap(&mcp);
    let app_overlap = overlap(&application);
    Ok(Assessment::new(
        if mcp_overlap && app_overlap {
            Status::Passed
        } else {
            Status::Failed
        },
        json!({
        "mcp_overlap":mcp_overlap,"application_overlap":app_overlap,
        "payment_work_overlap":overlap(&payment_work),"signed_request_future_overlap":overlap(&signed_requests),
        "paid_calls":signed_requests.len(),"wallets":wallets,"servers":servers,"sources":sources,
        "balance_accounting":"saved balances are advisory; every attempted authorization retains its own charge and canonical proof requirement",
        "verified_debits_atomic":totals.into_iter().map(|(k,v)|(k,v.to_string())).collect::<BTreeMap<_,_>>(),
        "scope":"Interval overlap within one session; signed-request future timing includes connection and final headers, not socket-byte or signature-computation timing"}),
    ))
}
pub(crate) fn assess(
    m: &Manifest,
    config: &Value,
    events: &[Value],
    valid: bool,
) -> Result<Section> {
    if m.phases
        .iter()
        .any(|p| matches!(p.scenario, Scenario::Concurrency { .. }))
    {
        ensure!(
            valid,
            "application/payment evidence failed validation; concurrency cannot qualify"
        );
    }
    let mut results = Section::default();
    for phase in &m.phases {
        if let Scenario::Concurrency { batches } = &phase.scenario {
            for ids in batches {
                let mut result = batch(m, config, events, ids)?;
                result.detail["phase"] = json!(phase.id);
                result.detail["cases"] = json!(ids);
                results.record(&phase.id, result.status);
                results.rows.push(result);
            }
        }
    }
    Ok(results)
}
#[cfg(test)]
fn report(m: &Manifest, config: &Value, r: &Value) -> Result<Value> {
    Ok(serde_json::to_value(
        assess(
            m,
            config,
            r["runtime_events"]
                .as_array()
                .context("runtime events missing")?,
            r["application_evidence"]["status"] != "invalid_or_incomplete",
        )?
        .rows,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Manifest, Value, Value) {
        let mut m = crate::tests::manifest();
        let mut first = m.cases[0].clone();
        first.id = "a".into();
        let mut second = first.clone();
        second.id = "b".into();
        second.server = "other".into();
        m.cases = vec![first, second];
        m.phases[0].cases = vec!["a".into(), "b".into()];
        m.phases[0].scenario = Scenario::Concurrency {
            batches: vec![m.phases[0].cases.clone()],
        };
        let config = json!({"wallet_bindings":{"main":{"api":{"wallet":"pool"}},"other":{"api":{"wallet":"pool"}}}});
        let mut events = Vec::new();
        for (index, case) in ["a", "b"].iter().enumerate() {
            let common = json!({"case":case,"session":"one","attempt_id":case});
            for (kind, extra) in [
                (
                    "mcp_finished",
                    json!({"mcp_started_ms":index,"mcp_finished_ms":10}),
                ),
                ("application_claim", json!({"started_micros":index})),
                ("application_finished", json!({"finished_micros":100})),
                (
                    "application_payment",
                    json!({"pool_name":"pool","admitted_micros":10,"amount":"7","ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":2,"latest_balance_atomic":"20","conservative_balance_atomic":"20","latest_block_height":22,"latest_block_hash":format!("0x{:064x}",2),"confirmed_balance_atomic":"20","reserved_before_atomic":if index==0 {"0"} else {"7"},"reserved_after_atomic":if index==0 {"7"} else {"14"},"available_after_atomic":if index==0 {"13"} else {"6"},"block_height":10,"block_hash":format!("0x{:064x}",1)}}),
                ),
                (
                    "application_receipt",
                    json!({"receipt":{"signed_request_started_micros":20+index,"response_observed_micros":90}}),
                ),
                (
                    "application_debit_verified",
                    json!({"proof":{"payer":format!("0x{:040x}",1),"nonce":format!("0x{:064x}",index+1),"amount_atomic":"7"}}),
                ),
            ] {
                let mut detail = common.clone();
                detail
                    .as_object_mut()
                    .unwrap()
                    .extend(extra.as_object().unwrap().clone());
                events.push(json!({"kind":kind,"detail":detail}));
            }
        }
        (m, config, json!({"runtime_events":events}))
    }
    #[test]
    fn concurrent_payments_report_distinct_evidence_levels_and_exact_bindings() {
        let (m, config, evidence) = fixture();
        let result = report(&m, &config, &evidence).unwrap();
        assert_eq!(result[0]["status"], "passed");
        assert_eq!(result[0]["signed_request_future_overlap"], true);
        assert_eq!(result[0]["verified_debits_atomic"]["pool"], "14");
        assert_eq!(result[0]["servers"].as_array().unwrap().len(), 2);
        let mut wrong = config.clone();
        wrong["wallet_bindings"]["other"]["api"]["wallet"] = json!("other_pool");
        assert!(report(&m, &wrong, &evidence).is_err());
        let mut separate = evidence.clone();
        separate["runtime_events"][9]["detail"]["pool_name"] = json!("other_pool");
        assert_eq!(
            report(&m, &wrong, &separate).unwrap()[0]["wallets"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
    #[test]
    fn missing_mixed_duplicate_or_nonoverlapping_evidence_cannot_pass() {
        let (m, config, evidence) = fixture();
        let mut invalid = evidence.clone();
        invalid["application_evidence"] = json!({"status":"invalid_or_incomplete"});
        assert!(report(&m, &config, &invalid).is_err());
        let mut missing_balance = evidence.clone();
        missing_balance["runtime_events"][3]["detail"]
            .as_object_mut()
            .unwrap()
            .remove("balance_evidence");
        assert_eq!(
            report(&m, &config, &missing_balance).unwrap()[0]["status"],
            "incomplete"
        );
        let mut overspent = evidence.clone();
        for field in [
            "confirmed_balance_atomic",
            "latest_balance_atomic",
            "conservative_balance_atomic",
        ] {
            overspent["runtime_events"][9]["detail"]["balance_evidence"][field] = json!("13");
        }
        assert!(
            report(&m, &config, &overspent)
                .unwrap_err()
                .to_string()
                .contains("admission exposure exceeds")
        );
        let mut missing = evidence.clone();
        missing["runtime_events"].as_array_mut().unwrap().pop();
        assert_eq!(
            report(&m, &config, &missing).unwrap()[0]["status"],
            "incomplete"
        );
        let mut old = evidence.clone();
        old["runtime_events"][3]["detail"]
            .as_object_mut()
            .unwrap()
            .remove("admitted_micros");
        assert_eq!(
            report(&m, &config, &old).unwrap()[0]["status"],
            "incomplete"
        );
        let mut sequential = evidence.clone();
        sequential["runtime_events"][6]["detail"]["mcp_started_ms"] = json!(10);
        assert_eq!(
            report(&m, &config, &sequential).unwrap()[0]["status"],
            "failed"
        );
        let mut mixed = evidence.clone();
        for event in mixed["runtime_events"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .skip(6)
        {
            event["detail"]["session"] = json!("another");
        }
        assert!(report(&m, &config, &mixed).is_err());
        let mut reused = evidence.clone();
        reused["runtime_events"][11]["detail"]["proof"]["nonce"] =
            reused["runtime_events"][5]["detail"]["proof"]["nonce"].clone();
        assert!(report(&m, &config, &reused).is_err());
        let mut duplicate = evidence.clone();
        duplicate["runtime_events"]
            .as_array_mut()
            .unwrap()
            .push(evidence["runtime_events"][0].clone());
        assert!(report(&m, &config, &duplicate).is_err());
    }
    #[test]
    fn canonical_non_use_preserves_timing_without_inventing_a_debit() {
        let (m, config, mut evidence) = fixture();
        let events = evidence["runtime_events"].as_array_mut().unwrap();
        events
            .retain(|e| !(e["kind"] == "application_debit_verified" && e["detail"]["case"] == "a"));
        assert_eq!(
            report(&m, &config, &evidence).unwrap()[0]["status"],
            "incomplete"
        );
        evidence["runtime_events"].as_array_mut().unwrap().push(json!({"kind":"payment_observed","detail":{"case":"a","outcome":"EXPIRED_UNUSED","owner_closed":true,"attempts":[{"attempt_id":"a","resolution":{"attempt_id":"a","outcome":"EXPIRED_UNUSED","height":10,"hash":"canonical","block_time":100}}]}}));
        let result = report(&m, &config, &evidence).unwrap();
        assert_eq!(result[0]["status"], "passed");
        assert_eq!(result[0]["paid_calls"], 2);
        assert_eq!(result[0]["verified_debits_atomic"]["pool"], "7");
    }
    #[test]
    fn overlap_requires_positive_shared_interval() {
        assert!(overlap(&[(0, 10), (2, 8)]));
        assert!(!overlap(&[(0, 2), (2, 8)]));
        assert!(!overlap(&[(0, 3), (2, 5), (4, 6)]));
        assert!(!overlap(&[(0, 3)]));
        assert!(!overlap(&[]));
        assert!(interval(&json!({"s":2,"e":1}), "s", "e").is_err());
    }
}
