//! Per-round lifecycle assertions. Missing timing or fast refill is incomplete, never success.
use crate::{
    manifest::{Manifest, Phase, RotationRound, Scenario},
    registry::Registry,
};
use alloy_primitives::Address;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

fn selected<'a>(state: &'a Value, pool: &str) -> Result<&'a Value> {
    ensure!(
        state["schema_version"] == 2,
        "unsupported rotation lifecycle version"
    );
    state["pools"]
        .as_array()
        .context("rotation pools missing")?
        .iter()
        .find(|p| p["id"] == pool)
        .context("rotation pool missing")
}
pub(crate) fn refill_ready(state: &Value, pool: &str, job: &str, generation: u64) -> Result<bool> {
    let selected = selected(state, pool)?;
    ensure!(
        selected["generation"].as_u64() == Some(generation),
        "unexpected promotion while awaiting refill"
    );
    let job = state["funding_jobs"]
        .as_array()
        .context("refill jobs missing")?
        .iter()
        .find(|j| j["id"] == job)
        .context("replacement job disappeared")?;
    ensure!(job["pool_id"] == pool, "refill job changed pool");
    let status = x402_treazury::qualification::lifecycle::parse_job(job)?;
    if !status.is_ready_for_refill() {
        return Ok(false);
    }
    let wallet = selected["addresses"]
        .as_array()
        .context("refill wallets missing")?
        .iter()
        .find(|w| w["id"] == job["wallet_id"])
        .context("replacement wallet missing")?;
    ensure!(
        wallet["role"] == "READY"
            && wallet["address"] == job["recipient"]
            && wallet["target"] == job["target"],
        "completed refill wallet binding/role mismatch"
    );
    let claim = selected["reserve_claims"]
        .as_array()
        .context("refill reserve claims missing")?
        .iter()
        .find(|claim| claim["wallet_id"] == wallet["id"])
        .context("refill current claim missing")?;
    ensure!(
        wallet["destination_recorded"] == true
            && wallet.get("destination_disputed").is_some_and(Value::is_null)
            && claim["enabled"] == true
            && claim["destination_ready"] == true,
        "completed refill lacks undisputed destination support"
    );
    let source = state["source_operations"]
        .as_array()
        .context("refill source evidence missing")?
        .iter()
        .find(|o| o["operation_id"] == job["operation_id"])
        .context("completed refill source operation missing")?;
    ensure!(
        source["submission"] == "CONFIRMED" && source["attempts"].as_u64() == Some(1),
        "refill requires one confirmed source submission"
    );
    Ok(true)
}
fn event<'a>(events: &'a [Value], kind: &str, field: &str, id: &str) -> Result<Option<&'a Value>> {
    let mut found = events
        .iter()
        .filter(|e| e["kind"] == kind && e["detail"][field] == id);
    let value = found.next().map(|e| &e["detail"]);
    ensure!(
        found.next().is_none(),
        "duplicate rotation evidence: {kind}"
    );
    Ok(value)
}
fn round_index(detail: &Value) -> Result<usize> {
    Ok(usize::try_from(
        detail["round"]
            .as_u64()
            .context("rotation round index missing")?,
    )?)
}
fn round_event<'a>(
    events: &'a [Value],
    kind: &str,
    phase: &str,
    index: usize,
    count: usize,
) -> Result<Option<&'a Value>> {
    ensure!(index < count, "requested rotation round is not declared");
    let mut found = None;
    for event in events
        .iter()
        .filter(|e| e["kind"] == kind && e["detail"]["phase"] == phase)
    {
        let detail = &event["detail"];
        let recorded = round_index(detail)?;
        ensure!(
            recorded < count,
            "evidence names an undeclared rotation round"
        );
        if recorded == index {
            ensure!(
                found.replace(detail).is_none(),
                "duplicate rotation evidence for round {index}: {kind}"
            );
        }
    }
    Ok(found)
}
pub(crate) fn report(registry: &Registry, m: &Manifest, report: &Value) -> Result<Value> {
    let events = report["runtime_events"]
        .as_array()
        .context("runtime events missing")?;
    let cases = report["cases"]
        .as_array()
        .context("rotation cases missing")?;
    let proofs = registry.verified_debits(&m.run_id)?;
    let config = registry.pins(&m.run_id)?.resolved_config;
    let mut results = Vec::new();
    for phase in &m.phases {
        let (rounds, lifecycle) = match &phase.scenario {
            Scenario::Rotation { rounds, .. } | Scenario::RefillService { rounds, .. } => {
                (rounds, false)
            }
            Scenario::Lifecycle { rounds, .. } => (rounds, true),
            _ => continue,
        };
        let mut round_results = Vec::new();
        for index in 0..rounds.len() {
            let mut result =
                match round_event(events, "rotation_started", &phase.id, index, rounds.len())? {
                    Some(start) => {
                        let observation = registry
                            .pool_observation(
                                &m.run_id,
                                start["request"]
                                    .as_str()
                                    .context("rotation start request missing")?,
                            )?
                            .context("rotation baseline observation missing")?;
                        phase_result(phase, events, cases, start, &observation, &config, &proofs)?
                    }
                    None => json!({"status":"incomplete","reason":"rotation not started"}),
                };
            result["round"] = json!(index);
            round_results.push(result);
        }
        let mut result = if lifecycle {
            let restart = crate::restart_report::report(events, m, phase)?;
            json!({"status":if round_results.iter().any(|r| r["rotation_status"] != "passed") || restart["status"] != "passed" {"incomplete"}
                else if round_results.iter().any(|r| r["status"] == "failed") {"failed"} else {"passed"},
                "rounds":round_results,"restart":restart})
        } else {
            round_results
                .into_iter()
                .next()
                .context("rotation round missing")?
        };
        result["phase"] = json!(phase.id);
        results.push(result);
    }
    Ok(json!(results))
}
fn phase_result(
    phase: &Phase,
    events: &[Value],
    cases: &[Value],
    start: &Value,
    observation: &Value,
    config: &Value,
    proofs: &std::collections::BTreeMap<String, Value>,
) -> Result<Value> {
    let rounds = match &phase.scenario {
        Scenario::Rotation { rounds, .. }
        | Scenario::RefillService { rounds, .. }
        | Scenario::Lifecycle { rounds, .. } => rounds,
        _ => anyhow::bail!("unsupported rotation report"),
    };
    let index = round_index(start)?;
    let round = rounds.get(index).context("rotation round missing")?;
    let estimate = x402_treazury::qualification::depletion_estimate(
        observation,
        &crate::manifest::usdc(&round.expected_price_usdc)?.to_string(),
        round.depletion_cases.len(),
    )?;
    ensure!(
        start["estimate"] == estimate,
        "recorded depletion estimate changed"
    );
    let Some(boundary) = round_event(events, "rotation_promotion", &phase.id, index, rounds.len())?
    else {
        return Ok(json!({"status":"incomplete","reason":"promotion not observed"}));
    };
    ensure!(
        boundary["before"] == observation["state"]
            && boundary["round"].as_u64() == Some(index as u64),
        "promotion baseline differs from fresh observation"
    );
    let pool = observation["pool"]
        .as_str()
        .context("rotation pool ID missing")?;
    let Some(job) = replacement_job(boundary, pool, events, &phase.id, index, rounds.len())? else {
        return Ok(
            json!({"status":"incomplete","reason":"reserve consumption recorded; replacement readiness not yet observed"}),
        );
    };
    let promoted = selected(&boundary["after"], pool)?;
    let generation = promoted["generation"]
        .as_u64()
        .context("promoted generation missing")?;
    let active = promoted["addresses"]
        .as_array()
        .context("promoted wallets missing")?
        .iter()
        .find(|w| w["role"] == "ACTIVE")
        .context("promoted active missing")?;
    let promotion = Promotion {
        pool,
        generation,
        active,
        job: &job,
    };
    let CaseOutcomes {
        overlap,
        failures,
        unresolved,
        service_wallets,
        overlap_wallets,
    } = case_outcomes(
        round,
        events,
        cases,
        observation,
        config,
        proofs,
        &promotion,
    )?;
    let Some(ready) = round_event(
        events,
        "rotation_refill_ready",
        &phase.id,
        index,
        rounds.len(),
    )?
    else {
        return Ok(
            json!({"status":"incomplete","reason":"confirmed refill readiness not observed","pending_service":overlap,"failed_cases":failures,"unresolved_cases":unresolved}),
        );
    };
    verify_refill_readiness(ready, boundary, observation, &promotion)?;
    let unobserved: Vec<_> = service_wallets.difference(&overlap_wallets).collect();
    Ok(
        json!({"status":if !unobserved.is_empty() || !unresolved.is_empty(){"incomplete"}else if !failures.is_empty(){"failed"}else{"passed"},"failed_cases":failures,"unresolved_cases":unresolved,"rotation_status":if !unobserved.is_empty() || !unresolved.is_empty(){"incomplete"}else{"passed"},"pending_service_status":if !unobserved.is_empty(){"not_observed"}else{"observed"},"pending_service":overlap,"unobserved_service_wallets":unobserved,"replacement_job":job,"generation":generation,"promotion":true,"refill_ready":true,"source_submissions":1}),
    )
}

// Keep the original promotion snapshot even when allocation is only seen later.
fn replacement_job(
    boundary: &Value,
    pool: &str,
    events: &[Value],
    phase: &str,
    index: usize,
    count: usize,
) -> Result<Option<String>> {
    let initial_job = x402_treazury::qualification::lifecycle::consumed_reserve(
        &boundary["before"],
        &boundary["after"],
        pool,
    )?;
    ensure!(
        boundary["replacement_job"] == json!(initial_job),
        "replacement job mismatch"
    );
    let job = if let Some(job) = initial_job {
        job
    } else {
        let Some(ready) = round_event(events, "rotation_refill_ready", phase, index, count)? else {
            return Ok(None);
        };
        let job = x402_treazury::qualification::lifecycle::consumed_reserve(
            &boundary["before"],
            &ready["state"],
            pool,
        )?
        .context("replacement allocation missing from readiness observation")?;
        ensure!(
            ready["job"] == job,
            "later replacement correlation mismatch"
        );
        job
    };
    Ok(Some(job))
}

struct Promotion<'a> {
    pool: &'a str,
    generation: u64,
    active: &'a Value,
    job: &'a str,
}

struct CaseOutcomes {
    overlap: Vec<Value>,
    failures: Vec<String>,
    unresolved: Vec<String>,
    service_wallets: std::collections::BTreeSet<String>,
    overlap_wallets: std::collections::BTreeSet<String>,
}

fn case_outcomes(
    round: &RotationRound,
    events: &[Value],
    cases: &[Value],
    observation: &Value,
    config: &Value,
    proofs: &std::collections::BTreeMap<String, Value>,
    promotion: &Promotion<'_>,
) -> Result<CaseOutcomes> {
    let job = promotion.job;
    let mut overlap = Vec::new();
    let mut failures = Vec::new();
    let mut unresolved = Vec::new();
    let mut service_wallets = std::collections::BTreeSet::new();
    let mut overlap_wallets = std::collections::BTreeSet::new();
    for id in round.depletion_cases.iter().chain(&round.service_cases) {
        let case = cases
            .iter()
            .find(|c| c["case"] == *id)
            .context("phase case missing")?;
        if case["execution"] == "SKIPPED_TARGET_REACHED" {
            continue;
        } // registry independently validates skipped suffixes
        if case["semantic"] == "FAILED" {
            failures.push(id.clone());
        }
        if case["execution"] != "COMPLETED" {
            unresolved.push(id.clone());
            continue;
        }
        let claim =
            event(events, "application_claim", "case", id)?.context("rotation claim missing")?;
        let wallet = &config["wallet_bindings"]
            [claim["server"].as_str().context("claim listener missing")?]
            [claim["source"].as_str().context("claim source missing")?]["wallet"];
        ensure!(wallet.is_string(), "rotation wallet binding missing");
        if round.service_cases.contains(id) {
            service_wallets.insert(wallet.as_str().unwrap().to_owned());
        }
        if case["semantic"] == "FAILED" {
            if !matches!(
                case["settlement"].as_str(),
                Some("NOT_SIGNED" | "EXPIRED_UNUSED")
            ) && !(case["settlement"] == "USED" && proofs.contains_key(id))
            {
                unresolved.push(id.clone());
            }
            continue;
        }
        if case["semantic"] != "PASSED" || case["settlement"] != "USED" || !proofs.contains_key(id)
        {
            unresolved.push(id.clone());
            continue;
        }
        let payments: Vec<_> = events
            .iter()
            .filter(|e| e["kind"] == "application_payment" && e["detail"]["case"] == *id)
            .map(|e| &e["detail"])
            .collect();
        ensure!(!payments.is_empty(), "rotation admission missing");
        let mut attempted = std::collections::BTreeSet::new();
        for payment in payments {
            ensure!(
                attempted.insert(
                    payment["attempt_id"]
                        .as_str()
                        .context("rotation attempt ID missing")?
                ),
                "duplicate rotation evidence: application_payment"
            );
            let find = |kind: &str| -> Result<&Value> {
                let mut rows = events.iter().filter(|e| {
                    e["kind"] == kind
                        && e["detail"]["case"] == *id
                        && e["detail"]["attempt_id"] == payment["attempt_id"]
                });
                let found = rows
                    .next()
                    .context("rotation attempt observation missing")?;
                ensure!(
                    rows.next().is_none(),
                    "duplicate rotation attempt observation"
                );
                Ok(&found["detail"])
            };
            if !verify_case_admission(payment, wallet, observation, round, id, promotion)? {
                failures.push(id.clone());
                continue;
            }
            if crate::registry::attempt_outcome(events, id, &payment["attempt_id"])?
                == Some("EXPIRED_UNUSED")
            {
                continue;
            }
            if round.service_cases.contains(id) {
                let wallet_name = wallet
                    .as_str()
                    .context("service wallet missing")?
                    .to_owned();
                service_wallets.insert(wallet_name.clone());
                let receipt = find("application_receipt")?;
                let debit = find("application_debit_verified")?;
                if let Some(evidence) = x402_treazury::qualification::lifecycle::refill_service(
                    payment, receipt, debit, job,
                )? {
                    overlap_wallets.insert(wallet_name);
                    overlap.push(evidence);
                }
            }
        }
    }
    Ok(CaseOutcomes {
        overlap,
        failures,
        unresolved,
        service_wallets,
        overlap_wallets,
    })
}

fn verify_case_admission(
    payment: &Value,
    wallet: &Value,
    observation: &Value,
    round: &RotationRound,
    id: &str,
    promotion: &Promotion<'_>,
) -> Result<bool> {
    let Promotion {
        pool,
        generation,
        active,
        ..
    } = *promotion;
    ensure!(
        payment["session"] == observation["session"]
            && payment["admitted_micros"]
                .as_u64()
                .zip(observation["observed_micros"].as_u64())
                .is_some_and(|(p, b)| p >= b),
        "rotation payment predates baseline or uses another application session"
    );
    ensure!(
        wallet.is_string() && payment["pool_name"] == *wallet,
        "rotation payment wallet scope mismatch"
    );
    if round.service_cases.iter().any(|case| case == id) && *wallet == round.pool {
        return Ok(payment["pool"] == pool
            && payment["generation"].as_u64() == Some(generation)
            && payment["address"]
                .as_str()
                .context("service payer missing")?
                .parse::<Address>()?
                == active["address"]
                    .as_str()
                    .context("promoted address missing")?
                    .parse::<Address>()?);
    }
    Ok(true)
}

fn verify_refill_readiness(
    ready: &Value,
    boundary: &Value,
    observation: &Value,
    promotion: &Promotion<'_>,
) -> Result<()> {
    let Promotion {
        pool,
        generation,
        job,
        ..
    } = *promotion;
    ensure!(
        ready["job"] == job && ready["state"]["treasury_id"] == observation["state"]["treasury_id"],
        "refill readiness identity mismatch"
    );
    let original_job = boundary["after"]["funding_jobs"]
        .as_array()
        .context("promotion jobs missing")?
        .iter()
        .find(|j| j["id"] == job)
        .context("promoted job missing")?;
    let completed_job = ready["state"]["funding_jobs"]
        .as_array()
        .context("ready jobs missing")?
        .iter()
        .find(|j| j["id"] == job)
        .context("completed job missing")?;
    for field in ["pool_id", "wallet_id", "recipient", "operation_id"] {
        ensure!(
            !original_job[field].is_null() && original_job[field] == completed_job[field],
            "refill changed its original funding operation/binding"
        );
    }
    ensure!(
        refill_ready(&ready["state"], pool, job, generation)?,
        "recorded refill is not ready"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wallet(id: &str, n: u64, role: &str, balance: &str) -> Value {
        json!({"id":id,"address":format!("0x{n:040x}"),"role":role,"target":"100","balance_estimate_atomic":balance,"destination_recorded":role!="ALLOCATED","destination_disputed":null})
    }
    fn balance(amount: &str) -> Value {
        json!({"schema_version":2,"confirmed_balance_atomic":amount,"latest_balance_atomic":amount,"conservative_balance_atomic":amount,"block_height":12,"block_hash":format!("0x{:064x}",1),"latest_block_height":24,"latest_block_hash":format!("0x{:064x}",2)})
    }
    type Fixture = (
        Phase,
        Vec<Value>,
        Vec<Value>,
        Value,
        Value,
        Value,
        std::collections::BTreeMap<String, Value>,
    );
    fn fixture() -> Fixture {
        let phase:Phase=serde_json::from_value(json!({"id":"rotation","window":"w","cases":["d","s"],"pools":["pool"],"required":true,"scenario":{"kind":"rotation","refill_slots":1,"rounds":[{"pool":"pool","expected_price_usdc":"0.000010","depletion_cases":["d"],"service_cases":["s"]}]}})).unwrap();
        let before = json!({"schema_version":2,"treasury_id":"t","pools":[{"id":"p","name":"pool","generation":0,"addresses":[wallet("a",1,"ACTIVE","0"),wallet("b",2,"READY","100")],"reserve_claims":[{"slot":"small","enabled":true,"generation":4,"wallet_id":"b","destination_ready":true}]}],"funding_jobs":[],"source_operations":[]});
        let after = json!({"schema_version":2,"treasury_id":"t","pools":[{"id":"p","name":"pool","generation":0,"addresses":[wallet("a",1,"RETAINED","0"),wallet("b",2,"ACTIVE","90"),wallet("c",3,"ALLOCATED","0")],"reserve_claims":[{"slot":"small","enabled":true,"generation":5,"wallet_id":"c","destination_ready":false}]}],"funding_jobs":[{"id":"j","pool_id":"p","wallet_id":"c","recipient":format!("0x{:040x}",3),"target":"100","operation_id":"op","complete":false,"quoted":false,"source_status":null,"credit_recorded":false,"provider_outcome":null,"timed_out":false}],"source_operations":[]});
        let observation = json!({"session":"session","pool":"p","pool_name":"pool","observed_micros":10,"state":before,"balances":{"schema_version":2,"block_height":12,"block_hash":format!("0x{:064x}",1),"wallets":{"a":balance("0"),"b":balance("100")},"unresolved":{}}});
        let start = json!({"phase":"rotation","round":0,"request":"request","estimate":x402_treazury::qualification::depletion_estimate(&observation,"10",1).unwrap()});
        let mut ready = after.clone();
        ready["pools"][0]["addresses"][2] = wallet("c", 3, "READY", "100");
        ready["pools"][0]["reserve_claims"][0]["destination_ready"] = json!(true);
        ready["funding_jobs"][0]["complete"] = json!(true);
        ready["funding_jobs"][0]["credit_recorded"] = json!(true);
        ready["funding_jobs"][0]["source_status"] = json!("CONFIRMED");
        ready["funding_jobs"][0]["quoted"] = json!(true);
        ready["source_operations"] =
            json!([{"operation_id":"op","submission":"CONFIRMED","attempts":1}]);
        let mut events = vec![
            json!({"kind":"rotation_promotion","detail":{"phase":"rotation","round":0,"before":before,"after":after,"replacement_job":"j","skipped":[]}}),
            json!({"kind":"rotation_refill_ready","detail":{"phase":"rotation","round":0,"job":"j","state":ready}}),
        ];
        let mut cases = Vec::new();
        let mut proofs = std::collections::BTreeMap::new();
        for id in ["d", "s"] {
            cases.push(
                json!({"case":id,"execution":"COMPLETED","semantic":"PASSED","settlement":"USED"}),
            );
            events.push(json!({"kind":"application_claim","detail":{"case":id,"server":"main","source":"api","session":"session"}}));
            let payment = json!({"case":id,"session":"session","attempt_id":id,"pool":"p","pool_name":"pool","generation":0,"address":format!("0x{:040x}",2),"amount":"10","admitted_micros":20,"lifecycle":after});
            let receipt = json!({"case":id,"session":"session","attempt_id":id,"receipt":{"classification":"seller_success","transaction":id,"signed_request_started_micros":30,"response_observed_micros":40,"lifecycle":{"observed_micros":50,"state":after}}});
            let debit = json!({"case":id,"session":"session","attempt_id":id,"status":"verified","proof":{"payer":payment["address"],"amount_atomic":"10","transaction":id}});
            proofs.insert(id.into(), debit["proof"].clone());
            for (kind, detail) in [
                ("application_payment", payment),
                ("application_receipt", receipt),
                ("application_debit_verified", debit),
            ] {
                events.push(json!({"kind":kind,"detail":detail}));
            }
        }
        (
            phase,
            events,
            cases,
            start,
            observation,
            json!({"wallet_bindings":{"main":{"api":{"wallet":"pool"}}}}),
            proofs,
        )
    }
    #[test]
    fn promotion_service_and_confirmed_refill_are_all_required() {
        let (phase, events, cases, start, observation, config, mut proofs) = fixture();
        let result = phase_result(
            &phase,
            &events,
            &cases,
            &start,
            &observation,
            &config,
            &proofs,
        )
        .unwrap();
        assert_eq!(result["status"], "passed");
        assert_eq!(result["pending_service"].as_array().unwrap().len(), 1);
        proofs.remove("s");
        assert_eq!(
            phase_result(
                &phase,
                &events,
                &cases,
                &start,
                &observation,
                &config,
                &proofs
            )
            .unwrap()["status"],
            "incomplete"
        );
    }
    #[test]
    fn fast_refill_is_not_observed_and_wrong_payer_or_clock_cannot_pass() {
        let (phase, events, cases, start, observation, config, proofs) = fixture();
        let mut fast = events.clone();
        let receipt = fast
            .iter_mut()
            .find(|e| e["kind"] == "application_receipt" && e["detail"]["case"] == "s")
            .unwrap();
        receipt["detail"]["receipt"]["lifecycle"]["state"]["funding_jobs"][0]["complete"] =
            json!(true);
        let result = phase_result(
            &phase,
            &fast,
            &cases,
            &start,
            &observation,
            &config,
            &proofs,
        )
        .unwrap();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["pending_service_status"], "not_observed");
        for (field, value) in [
            ("admitted_micros", json!(9)),
            ("session", json!("another")),
            ("pool_name", json!("another")),
        ] {
            let mut wrong = events.clone();
            let payment = wrong
                .iter_mut()
                .find(|e| e["kind"] == "application_payment" && e["detail"]["case"] == "s")
                .unwrap();
            payment["detail"][field] = value;
            assert!(
                phase_result(
                    &phase,
                    &wrong,
                    &cases,
                    &start,
                    &observation,
                    &config,
                    &proofs
                )
                .is_err(),
                "{field}"
            );
        }
        let mut wrong = events.clone();
        wrong
            .iter_mut()
            .find(|e| e["kind"] == "application_payment" && e["detail"]["case"] == "s")
            .unwrap()["detail"]["generation"] = json!(1);
        let result = phase_result(
            &phase,
            &wrong,
            &cases,
            &start,
            &observation,
            &config,
            &proofs,
        )
        .unwrap();
        assert_ne!(result["status"], "passed");
        assert_eq!(result["failed_cases"], json!(["s"]));
    }
    #[test]
    fn each_service_wallet_must_be_observed_during_the_pending_refill() {
        let (mut phase, mut events, mut cases, start, observation, mut config, mut proofs) =
            fixture();
        phase.cases.push("peer".into());
        phase.pools.push("other".into());
        if let Scenario::Rotation { rounds, .. } = &mut phase.scenario {
            rounds[0].service_cases.push("peer".into());
        }
        config["wallet_bindings"]["main"]["peer"] = json!({"wallet":"other"});
        cases.push(
            json!({"case":"peer","execution":"COMPLETED","semantic":"PASSED","settlement":"USED"}),
        );
        let originals: Vec<_> = events
            .iter()
            .filter(|e| e["detail"]["case"] == "s")
            .cloned()
            .collect();
        for mut event in originals {
            let kind = event["kind"].as_str().unwrap().to_owned();
            let detail = &mut event["detail"];
            detail["case"] = json!("peer");
            match kind.as_str() {
                "application_claim" => detail["source"] = json!("peer"),
                "application_payment" => {
                    detail["attempt_id"] = json!("peer");
                    detail["pool"] = json!("q");
                    detail["pool_name"] = json!("other");
                    detail["generation"] = json!(0);
                    detail["address"] = json!(format!("0x{:040x}", 9));
                }
                "application_receipt" => {
                    detail["attempt_id"] = json!("peer");
                    detail["receipt"]["transaction"] = json!("peer");
                }
                "application_debit_verified" => {
                    detail["attempt_id"] = json!("peer");
                    detail["proof"]["transaction"] = json!("peer");
                    detail["proof"]["payer"] = json!(format!("0x{:040x}", 9));
                    proofs.insert("peer".into(), detail["proof"].clone());
                }
                _ => unreachable!(),
            }
            events.push(event);
        }
        assert_eq!(
            phase_result(
                &phase,
                &events,
                &cases,
                &start,
                &observation,
                &config,
                &proofs
            )
            .unwrap()["status"],
            "passed"
        );
        let receipt = events
            .iter_mut()
            .find(|e| e["kind"] == "application_receipt" && e["detail"]["case"] == "peer")
            .unwrap();
        receipt["detail"]["receipt"]["lifecycle"]["state"]["funding_jobs"][0]["complete"] =
            json!(true);
        let result = phase_result(
            &phase,
            &events,
            &cases,
            &start,
            &observation,
            &config,
            &proofs,
        )
        .unwrap();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["unobserved_service_wallets"], json!(["other"]));
    }
    #[test]
    fn readiness_requires_current_destination_and_one_confirmed_source_submission() {
        let (_, events, _, _, _, _, _) = fixture();
        let state = &events[1]["detail"]["state"];
        assert!(refill_ready(state, "p", "j", 0).unwrap());
        for (pointer, value) in [
            ("/pools/0/addresses/2/destination_recorded", json!(false)),
            ("/pools/0/reserve_claims/0/destination_ready", json!(false)),
            ("/pools/0/reserve_claims/0/enabled", json!(false)),
            ("/source_operations/0/attempts", json!(2)),
            (
                "/source_operations/0/submission",
                json!("BROADCAST_REQUESTED"),
            ),
            ("/pools/0/generation", json!(2)),
        ] {
            let mut wrong = state.clone();
            *wrong.pointer_mut(pointer).unwrap() = value;
            assert!(refill_ready(&wrong, "p", "j", 0).is_err(), "{pointer}");
        }
        for (pointer, value, error) in [
            (
                "/pools/0/addresses/2/destination_disputed",
                json!("conflicting destination evidence"),
                "completed refill lacks undisputed destination support",
            ),
            (
                "/pools/0/reserve_claims",
                json!([]),
                "refill current claim missing",
            ),
        ] {
            let mut wrong = state.clone();
            *wrong.pointer_mut(pointer).unwrap() = value;
            assert_eq!(
                refill_ready(&wrong, "p", "j", 0).unwrap_err().to_string(),
                error,
                "{pointer}"
            );
        }
        let mut omitted_dispute = state.clone();
        omitted_dispute["pools"][0]["addresses"][2]
            .as_object_mut()
            .unwrap()
            .remove("destination_disputed");
        assert_eq!(
            refill_ready(&omitted_dispute, "p", "j", 0)
                .unwrap_err()
                .to_string(),
            "completed refill lacks undisputed destination support"
        );
        for field in [
            "complete",
            "timed_out",
            "quoted",
            "credit_recorded",
            "source_status",
            "provider_outcome",
        ] {
            let mut malformed = state.clone();
            malformed["funding_jobs"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(
                refill_ready(&malformed, "p", "j", 0).is_err(),
                "{field} omission must fail fast"
            );
        }
        let mut estimate = state.clone();
        estimate["pools"][0]["addresses"][2]["balance_estimate_atomic"] = json!("0");
        assert!(refill_ready(&estimate, "p", "j", 0).unwrap());
        let mut pending = state.clone();
        pending["funding_jobs"][0]["complete"] = json!(false);
        assert!(!refill_ready(&pending, "p", "j", 0).unwrap());
    }
    #[test]
    fn each_lifecycle_round_uses_only_its_own_cases_and_boundary() {
        let (mut phase, events, cases, start, observation, config, proofs) = fixture();
        let Scenario::Rotation { rounds, .. } = &phase.scenario else {
            unreachable!()
        };
        let first = rounds[0].clone();
        let mut second = first.clone();
        second.depletion_cases = vec!["d2".into()];
        second.service_cases = vec!["s2".into()];
        phase.cases.extend(["d2".into(), "s2".into()]);
        phase.scenario = Scenario::Lifecycle {
            refill_slots: 2,
            restart: crate::manifest::Restart::SubmittedDeposit,
            rounds: vec![first, second],
        };
        assert_eq!(
            phase_result(
                &phase,
                &events,
                &cases,
                &start,
                &observation,
                &config,
                &proofs
            )
            .unwrap()["status"],
            "passed"
        );
        let mut next = start.clone();
        next["round"] = json!(1);
        assert_eq!(
            phase_result(
                &phase,
                &events,
                &cases,
                &next,
                &observation,
                &config,
                &proofs
            )
            .unwrap()["reason"],
            "promotion not observed"
        );
        assert!(
            round_event(&events, "rotation_refill_ready", "rotation", 1, 2)
                .unwrap()
                .is_none()
        );
        let mut invalid = events.clone();
        invalid.push(events[0].clone());
        assert!(round_event(&invalid, "rotation_promotion", "rotation", 0, 2).is_err());
        invalid.last_mut().unwrap()["detail"]["round"] = json!(2);
        assert!(round_event(&invalid, "rotation_promotion", "rotation", 0, 2).is_err());
        invalid.last_mut().unwrap()["detail"]["round"] = json!("1");
        assert!(round_event(&invalid, "rotation_promotion", "rotation", 0, 2).is_err());
    }
    #[test]
    fn provider_failure_does_not_discard_later_verified_rotation_and_refill() {
        let (phase, events, mut cases, start, observation, config, mut proofs) = fixture();
        cases[0]["semantic"] = json!("FAILED");
        cases[0]["settlement"] = json!("NOT_SIGNED");
        proofs.remove("d");
        let result = phase_result(
            &phase,
            &events,
            &cases,
            &start,
            &observation,
            &config,
            &proofs,
        )
        .unwrap();
        assert_eq!(result["status"], "failed");
        assert_eq!(result["failed_cases"], json!(["d"]));
        assert_eq!(result["promotion"], true);
        assert_eq!(result["refill_ready"], true);
        assert_eq!(result["pending_service_status"], "observed");
        // A failed service cannot be counted as a successful overlap sample.
        cases[1]["semantic"] = json!("FAILED");
        let result = phase_result(
            &phase,
            &events,
            &cases,
            &start,
            &observation,
            &config,
            &proofs,
        )
        .unwrap();
        assert_eq!(result["pending_service_status"], "not_observed");
    }
    fn assess(f: &Fixture) -> Result<Value> {
        phase_result(&f.0, &f.1, &f.2, &f.3, &f.4, &f.5, &f.6)
    }

    #[test]
    fn complete_shape_and_early_incomplete_results_preserve_precedence() {
        let f = fixture();
        let overlap = json!([{"case":"s","job":"j","pool":"p","payment_pool":"p",
            "pending_before":"ALLOCATED","pending_after":"ALLOCATED",
            "scope":"verified paid signed-request future through final headers bracketed by same-job pending observations in one application session"}]);
        assert_eq!(
            assess(&f).unwrap(),
            json!({"status":"passed","failed_cases":[],
            "unresolved_cases":[],"rotation_status":"passed","pending_service_status":"observed",
            "pending_service":overlap,"unobserved_service_wallets":[],"replacement_job":"j",
            "generation":0,"promotion":true,"refill_ready":true,"source_submissions":1})
        );
        let mut missing = f.clone();
        missing.1.retain(|e| e["kind"] != "rotation_promotion");
        missing.2.clear(); // Missing promotion wins over missing cases.
        assert_eq!(
            assess(&missing).unwrap(),
            json!({"status":"incomplete","reason":"promotion not observed"})
        );
        missing = f.clone();
        missing.1.retain(|e| e["kind"] != "rotation_refill_ready");
        assert_eq!(
            assess(&missing).unwrap(),
            json!({"status":"incomplete",
            "reason":"confirmed refill readiness not observed","pending_service":overlap,
            "failed_cases":[],"unresolved_cases":[]})
        );
        missing.3["estimate"] = Value::Null;
        assert_eq!(
            assess(&missing).unwrap_err().to_string(),
            "recorded depletion estimate changed"
        );
    }

    #[test]
    fn failed_settlement_matrix_and_skipped_cases_preserve_outcome_order() {
        for settlement in ["NOT_SIGNED", "EXPIRED_UNUSED", "USED", "UNKNOWN"] {
            for proof in [true, false] {
                let mut f = fixture();
                f.2[0]["semantic"] = json!("FAILED");
                f.2[0]["settlement"] = json!(settlement);
                if !proof {
                    f.6.remove("d");
                }
                let unresolved = settlement == "UNKNOWN" || (settlement == "USED" && !proof);
                let mut expected = assess(&fixture()).unwrap();
                expected["failed_cases"] = json!(["d"]);
                expected["status"] = json!(if unresolved { "incomplete" } else { "failed" });
                if unresolved {
                    expected["unresolved_cases"] = json!(["d"]);
                    expected["rotation_status"] = json!("incomplete");
                }
                assert_eq!(assess(&f).unwrap(), expected, "{settlement}, proof={proof}");
            }
        }
        let mut f = fixture();
        f.2[0] = json!({"case":"d","execution":"SKIPPED_TARGET_REACHED","semantic":"FAILED"});
        f.1.retain(|e| e["detail"]["case"] != "d");
        f.6.remove("d");
        assert_eq!(assess(&f).unwrap(), assess(&fixture()).unwrap());
        f.2.remove(0);
        assert_eq!(assess(&f).unwrap_err().to_string(), "phase case missing");
    }

    #[test]
    fn readiness_identity_and_duplicate_evidence_remain_strict() {
        for (pointer, value, error) in [
            (
                "/0/detail/before/treasury_id",
                json!("changed"),
                "promotion baseline differs from fresh observation",
            ),
            (
                "/0/detail/replacement_job",
                json!("other"),
                "replacement job mismatch",
            ),
            (
                "/1/detail/job",
                json!("other"),
                "refill readiness identity mismatch",
            ),
            (
                "/1/detail/state/treasury_id",
                json!("other"),
                "refill readiness identity mismatch",
            ),
            (
                "/1/detail/state/funding_jobs/0/pool_id",
                json!("other"),
                "refill changed its original funding operation/binding",
            ),
            (
                "/1/detail/state/funding_jobs/0/wallet_id",
                json!("other"),
                "refill changed its original funding operation/binding",
            ),
            (
                "/1/detail/state/funding_jobs/0/recipient",
                json!("other"),
                "refill changed its original funding operation/binding",
            ),
            (
                "/1/detail/state/funding_jobs/0/operation_id",
                json!("other"),
                "refill changed its original funding operation/binding",
            ),
        ] {
            let mut f = fixture();
            let mut events = json!(f.1);
            *events.pointer_mut(pointer).unwrap() = value;
            f.1 = events.as_array().unwrap().clone();
            assert_eq!(assess(&f).unwrap_err().to_string(), error, "{pointer}");
        }
        for kind in [
            "application_claim",
            "application_payment",
            "application_receipt",
            "application_debit_verified",
        ] {
            let mut f = fixture();
            let duplicate =
                f.1.iter()
                    .find(|e| e["kind"] == kind && e["detail"]["case"] == "s")
                    .unwrap()
                    .clone();
            f.1.push(duplicate);
            assert_eq!(
                assess(&f).unwrap_err().to_string(),
                if matches!(kind, "application_receipt" | "application_debit_verified") {
                    "duplicate rotation attempt observation".to_owned()
                } else {
                    format!("duplicate rotation evidence: {kind}")
                }
            );
        }
        // Case lookup deliberately retains the first match.
        let mut f = fixture();
        f.2.push(json!({"case":"s","execution":"FAILED"}));
        assert_eq!(assess(&f).unwrap(), assess(&fixture()).unwrap());
    }

    #[test]
    fn delayed_replacement_allocation_does_not_rewrite_the_promotion_snapshot() {
        let mut f = fixture();
        let before = f.4["state"].clone();
        let after = f.1[0]["detail"]["after"].clone();
        let mut vacant = after.clone();
        vacant["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .pop();
        vacant["pools"][0]["reserve_claims"][0]["wallet_id"] = Value::Null;
        vacant["funding_jobs"] = json!([]);
        f.4["state"] = before.clone();
        f.3["estimate"] = x402_treazury::qualification::depletion_estimate(&f.4, "10", 1).unwrap();
        f.1[0]["detail"]["before"] = before;
        f.1[0]["detail"]["after"] = vacant;
        f.1[0]["detail"]["replacement_job"] = Value::Null;
        f.1[1]["detail"]["state"] = after;
        // Skip cases to isolate the correlation between promotion and later allocation.
        for case in &mut f.2 {
            case["execution"] = json!("SKIPPED_TARGET_REACHED");
        }
        let ready = f.1.remove(1);
        assert_eq!(
            assess(&f).unwrap(),
            json!({"status":"incomplete",
            "reason":"reserve consumption recorded; replacement readiness not yet observed"})
        );
        f.1.insert(1, ready);
        assert_eq!(assess(&f).unwrap_err().to_string(), "promoted job missing");
    }
}
