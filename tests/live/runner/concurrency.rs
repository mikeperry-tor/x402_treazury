//! Distinguish concurrent MCP/application/payment intervals without claiming wire timing.
use crate::events::{
    ApplicationClaim, ApplicationDebitCheck, ApplicationFinished, ApplicationPayment,
    ApplicationReceipt, McpFinished, QualificationEvent as Event,
};
use crate::manifest::{Case, Manifest, Scenario};
use crate::registry::{
    decisions::{Assessment, Section, Status},
    projection::CurrentEvent,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

type Interval = (u64, u64);
fn checked_interval(begin: u64, finish: u64) -> Result<Interval> {
    ensure!(finish >= begin, "concurrency interval runs backwards");
    Ok((begin, finish))
}
fn overlap(intervals: &[Interval]) -> bool {
    intervals.len() > 1 && intervals.iter().map(|i| i.0).max() < intervals.iter().map(|i| i.1).min()
}
fn unique_match<'a, T>(
    mut iter: impl Iterator<Item = &'a T>,
    kind: &str,
) -> Result<Option<&'a T>> {
    let found = iter.next();
    ensure!(iter.next().is_none(), "duplicate concurrency evidence: {kind}");
    Ok(found)
}
fn mcp_finished<'a>(events: &'a [CurrentEvent], case: &str) -> Result<Option<&'a McpFinished>> {
    unique_match(
        events.iter().filter_map(|e| match &e.detail {
            Event::McpFinished(v) if v.case == case => Some(v.as_ref()),
            _ => None,
        }),
        "mcp_finished",
    )
}
fn claim_event<'a>(events: &'a [CurrentEvent], case: &str) -> Result<Option<&'a ApplicationClaim>> {
    unique_match(
        events.iter().filter_map(|e| match &e.detail {
            Event::ApplicationClaim(v) if v.case == case => Some(v.as_ref()),
            _ => None,
        }),
        "application_claim",
    )
}
fn finished_event<'a>(
    events: &'a [CurrentEvent],
    case: &str,
) -> Result<Option<&'a ApplicationFinished>> {
    unique_match(
        events.iter().filter_map(|e| match &e.detail {
            Event::ApplicationFinished(v) if v.case == case => Some(v.as_ref()),
            _ => None,
        }),
        "application_finished",
    )
}
fn attempt_receipt<'a>(
    events: &'a [CurrentEvent],
    id: &str,
    attempt: &str,
) -> Result<Option<&'a ApplicationReceipt>> {
    unique_match(
        events.iter().filter_map(|e| match &e.detail {
            Event::ApplicationReceipt(v) if v.case == id && v.attempt_id == attempt => {
                Some(v.as_ref())
            }
            _ => None,
        }),
        "application_receipt",
    )
}
fn attempt_debit<'a>(
    events: &'a [CurrentEvent],
    id: &str,
    attempt: &str,
) -> Result<Option<&'a ApplicationDebitCheck>> {
    unique_match(
        events.iter().filter_map(|e| match &e.detail {
            Event::ApplicationDebitVerified(v) if v.case == id && v.attempt_id == attempt => {
                Some(v.as_ref())
            }
            _ => None,
        }),
        "application_debit_verified",
    )
}
fn add_debit(
    nonces: &mut BTreeSet<(alloy_primitives::Address, alloy_primitives::B256)>,
    totals: &mut BTreeMap<String, alloy_primitives::U256>,
    wallet: &str,
    proof: &x402_treazury::rotation::base::TransferProof,
) -> Result<()> {
    let payer = proof.payer.parse::<alloy_primitives::Address>()?;
    let nonce = proof.nonce.parse::<alloy_primitives::B256>()?;
    ensure!(
        nonces.insert((payer, nonce)),
        "concurrent calls reused an authorization nonce"
    );
    let amount = proof.amount_atomic.parse::<alloy_primitives::U256>()?;
    let total = totals.entry(wallet.to_owned()).or_default();
    *total = total
        .checked_add(amount)
        .context("concurrent debit total overflow")?;
    Ok(())
}
fn payment_intervals(
    payment: &ApplicationPayment,
    receipt: &Value,
    app: Interval,
) -> Result<Option<(Interval, Interval)>> {
    let (Some(started), Some(observed)) = (
        receipt["signed_request_started_micros"].as_u64(),
        receipt["response_observed_micros"].as_u64(),
    ) else {
        return Ok(None);
    };
    let paid = checked_interval(payment.admitted_micros, observed)?;
    let signed = checked_interval(started, observed)?;
    ensure!(
        app.0 <= paid.0 && paid.0 <= signed.0 && signed.1 <= app.1,
        "payment timing lies outside application interval"
    );
    Ok(Some((paid, signed)))
}
struct BatchState<'a> {
    sessions: BTreeSet<&'a str>,
    wallets: BTreeSet<String>,
    servers: BTreeSet<String>,
    sources: BTreeSet<String>,
    mcp: Vec<Interval>,
    application: Vec<Interval>,
    payment_work: Vec<Interval>,
    signed_requests: Vec<Interval>,
    nonces: BTreeSet<(alloy_primitives::Address, alloy_primitives::B256)>,
    totals: BTreeMap<String, alloy_primitives::U256>,
}
fn evaluate_paid_case(
    case: &Case,
    session: &str,
    app: Interval,
    config: &Value,
    events: &[CurrentEvent],
    outcomes: &BTreeMap<String, String>,
    state: &mut BatchState<'_>,
) -> Result<Option<Assessment>> {
    let payments: Vec<&ApplicationPayment> = events
        .iter()
        .filter_map(|e| match &e.detail {
            Event::ApplicationPayment(p) if p.case == case.id => Some(p.as_ref()),
            _ => None,
        })
        .collect();
    if payments.is_empty() {
        return Ok(Some(Assessment::new(
            Status::Incomplete,
            json!({"reason":"missing payment admission"}),
        )));
    }
    let wallet = config["wallet_bindings"][&case.server][&case.source]["wallet"]
        .as_str()
        .context("reviewed wallet binding missing")?;
    for payment in payments {
        let Some(receipt) = attempt_receipt(events, &case.id, &payment.attempt_id)? else {
            return Ok(Some(Assessment::new(
                Status::Incomplete,
                json!({"reason":"missing seller observation for an attempted authorization"}),
            )));
        };
        let debit = attempt_debit(events, &case.id, &payment.attempt_id)?;
        let unused = outcomes.get(&payment.attempt_id).map(String::as_str)
            == Some("EXPIRED_UNUSED");
        if unused {
            ensure!(debit.is_none(), "unused authorization has a debit proof");
        } else if debit.is_none() {
            return Ok(Some(Assessment::new(
                Status::Incomplete,
                json!({"reason":"attempt lacks canonical debit or proven non-use"}),
            )));
        }
        ensure!(
            payment.session == session
                && receipt.session == session
                && debit.is_none_or(|d| d.session == session),
            "concurrent payment correlation mismatch"
        );
        ensure!(
            payment.pool_name == wallet,
            "concurrent payment used a different wallet binding"
        );
        state.wallets.insert(wallet.to_owned());
        payment.validate_admission_balance()?;
        if let Some(debit) = debit {
            let proof = debit.proof.as_ref().context("missing debit proof")?;
            add_debit(&mut state.nonces, &mut state.totals, wallet, proof)?;
        }
        let Some((paid, signed)) = payment_intervals(payment, &receipt.receipt, app)? else {
            return Ok(Some(Assessment::new(
                Status::Incomplete,
                json!({"reason":"payment timing not recorded by this application build"}),
            )));
        };
        state.payment_work.push(paid);
        state.signed_requests.push(signed);
    }
    Ok(None)
}
fn batch(
    m: &Manifest,
    config: &Value,
    events: &[CurrentEvent],
    ids: &[String],
    outcomes: &BTreeMap<String, String>,
) -> Result<Assessment> {
    let mut state = BatchState {
        sessions: BTreeSet::new(),
        wallets: BTreeSet::new(),
        servers: BTreeSet::new(),
        sources: BTreeSet::new(),
        mcp: Vec::new(),
        application: Vec::new(),
        payment_work: Vec::new(),
        signed_requests: Vec::new(),
        nonces: BTreeSet::new(),
        totals: BTreeMap::new(),
    };
    for id in ids {
        let case = m
            .cases
            .iter()
            .find(|c| &c.id == id)
            .context("concurrency case missing")?;
        let Some(driver) = mcp_finished(events, id)? else {
            return Ok(Assessment::new(
                Status::Incomplete,
                json!({"reason":"missing MCP interval"}),
            ));
        };
        let Some(claim) = claim_event(events, id)? else {
            return Ok(Assessment::new(
                Status::Incomplete,
                json!({"reason":"missing application acceptance"}),
            ));
        };
        let Some(done) = finished_event(events, id)? else {
            return Ok(Assessment::new(
                Status::Incomplete,
                json!({"reason":"missing application completion"}),
            ));
        };
        ensure!(
            done.session == claim.session,
            "application interval session mismatch"
        );
        state.sessions.insert(claim.session.as_str());
        let mcp_start = driver
            .mcp_started_ms
            .context("concurrency start timestamp missing")?;
        state
            .mcp
            .push(checked_interval(mcp_start, driver.mcp_finished_ms)?);
        let app = checked_interval(claim.started_micros, done.finished_micros)?;
        state.application.push(app);
        state.servers.insert(case.server.clone());
        state.sources.insert(case.source.clone());
        if !case.unsigned
            && let Some(incomplete) =
                evaluate_paid_case(case, &claim.session, app, config, events, outcomes, &mut state)?
        {
            return Ok(incomplete);
        }
    }
    ensure!(
        state.sessions.len() == 1,
        "cannot compare concurrency clocks across application sessions"
    );
    let mcp_overlap = overlap(&state.mcp);
    let app_overlap = overlap(&state.application);
    Ok(Assessment::new(
        if mcp_overlap && app_overlap {
            Status::Passed
        } else {
            Status::Failed
        },
        json!({
        "mcp_overlap":mcp_overlap,"application_overlap":app_overlap,
        "payment_work_overlap":overlap(&state.payment_work),"signed_request_future_overlap":overlap(&state.signed_requests),
        "paid_calls":state.signed_requests.len(),"wallets":state.wallets,"servers":state.servers,"sources":state.sources,
        "balance_accounting":"saved balances are advisory; every attempted authorization retains its own charge and canonical proof requirement",
        "verified_debits_atomic":state.totals.into_iter().map(|(k,v)|(k,v.to_string())).collect::<BTreeMap<_,_>>(),
        "scope":"Interval overlap within one session; signed-request future timing includes connection and final headers, not socket-byte or signature-computation timing"}),
    ))
}
pub(crate) fn assess(
    m: &Manifest,
    config: &Value,
    events: &[CurrentEvent],
    outcomes: Option<&BTreeMap<String, String>>,
) -> Result<Section> {
    let mut results = Section::default();
    for phase in &m.phases {
        if let Scenario::Concurrency { batches } = &phase.scenario {
            let outcomes = outcomes.context("application/payment evidence failed validation; concurrency cannot qualify")?;
            for ids in batches {
                let mut result = batch(m, config, events, ids, outcomes)?;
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
    let raw = r["runtime_events"]
        .as_array()
        .context("runtime events missing")?;
    let events = CurrentEvent::from_values(raw)?;
    let outcomes = crate::registry::outcomes(raw)?;
    Ok(serde_json::to_value(
        assess(
            m,
            config,
            &events,
            (r["application_evidence"]["status"] != "invalid_or_incomplete").then_some(&outcomes),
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
            let server = if index == 0 { "main" } else { "other" };
            for (kind, detail) in [
                (
                    "mcp_finished",
                    json!({"case":case,"mcp_started_ms":index,"mcp_finished_ms":10,"scope":"mcp"}),
                ),
                (
                    "application_claim",
                    json!({"case":case,"session":"one","server":server,"source":"api","tool":"api_read","mode":"managed","started_micros":index}),
                ),
                (
                    "application_finished",
                    json!({"case":case,"session":"one","is_error":false,"failure_category":null,"elapsed_ms":1,"finished_micros":100}),
                ),
                (
                    "application_payment",
                    json!({"case":case,"session":"one","attempt_id":case,"pool":"pool_id","pool_name":"pool","wallet":"w","generation":0,"requirements_hash":"h","address":format!("0x{:040x}",1),"stage":"signed_admission_pending","admission_evidence_version":2,"admitted_micros":10,"amount":"7","ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":2,"latest_balance_atomic":"20","conservative_balance_atomic":"20","latest_block_height":22,"latest_block_hash":format!("0x{:064x}",2),"confirmed_balance_atomic":"20","reserved_before_atomic":if index==0 {"0"} else {"7"},"reserved_after_atomic":if index==0 {"7"} else {"14"},"available_after_atomic":if index==0 {"13"} else {"6"},"block_height":10,"block_hash":format!("0x{:064x}",1)},"lifecycle":{"available":false}}),
                ),
                (
                    "application_receipt",
                    json!({"case":case,"session":"one","attempt_id":case,"receipt":{"signed_request_started_micros":20+index,"response_observed_micros":90}}),
                ),
                (
                    "application_debit_verified",
                    json!({"case":case,"session":"one","attempt_id":case,"status":"verified","proof":{"transaction":format!("0x{:064x}",index+10),"block_height":11,"block_hash":format!("0x{:064x}",index+20),"payer":format!("0x{:040x}",1),"payee":format!("0x{:040x}",2),"nonce":format!("0x{:064x}",index+1),"amount_atomic":"7"}}),
                ),
            ] {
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
        assert!(report(&m, &config, &missing_balance).is_err());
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
        old["runtime_events"][4]["detail"]["receipt"]
            .as_object_mut()
            .unwrap()
            .remove("signed_request_started_micros");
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
            if event["detail"].get("session").is_some() {
                event["detail"]["session"] = json!("another");
            }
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
        evidence["runtime_events"].as_array_mut().unwrap().push(json!({"kind":"payment_observed","detail":{"case":"a","outcome":"EXPIRED_UNUSED","owner_closed":true,"attempts":[{"attempt_id":"a","resolution":{"attempt_id":"a","outcome":"EXPIRED_UNUSED","height":10,"hash":format!("0x{:064x}",1),"block_time":100}}]}}));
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
        assert!(checked_interval(2, 1).is_err());
    }
}
