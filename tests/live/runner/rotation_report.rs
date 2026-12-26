//! Per-round lifecycle assertions. Missing timing or fast refill is incomplete, never success.
use crate::{
    events::{
        ApplicationClaim, ApplicationDebitCheck, ApplicationPayment, ApplicationPoolObservation,
        ApplicationReceipt, PoolObservationRequested, QualificationEvent as Event,
        RotationPromotion, RotationRefillReady, RotationStarted,
    },
    manifest::{Manifest, Phase, RotationRound, Scenario},
    registry::{
        Registry,
        decisions::{Assessment, Section, Status},
        projection::{CaseRow, CurrentEvent},
    },
};
use alloy_primitives::Address;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use x402_treazury::rotation::store::ReserveClaimStatus;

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
pub(crate) use crate::lifecycle::refill_ready;

fn unique_event<'a, T>(
    mut found: impl Iterator<Item = (usize, &'a T)>,
    kind: &str,
) -> Result<Option<(usize, &'a T)>> {
    let result = found.next();
    ensure!(
        found.next().is_none(),
        "duplicate rotation evidence: {kind}"
    );
    Ok(result)
}

fn round_match<'a, T>(
    events: &'a [CurrentEvent],
    kind: &str,
    phase: &str,
    index: usize,
    count: usize,
    extract: impl Fn(&'a Event) -> Option<(&'a str, usize, &'a T)>,
) -> Result<Option<(usize, &'a T)>> {
    ensure!(index < count, "requested rotation round is not declared");
    let mut found = None;
    for (at, event) in events.iter().enumerate() {
        let Some((ev_phase, recorded, detail)) = extract(&event.detail) else {
            continue;
        };
        if ev_phase != phase {
            continue;
        }
        ensure!(
            recorded < count,
            "evidence names an undeclared rotation round"
        );
        if recorded == index {
            ensure!(
                found.replace((at, detail)).is_none(),
                "duplicate rotation evidence for round {index}: {kind}"
            );
        }
    }
    Ok(found)
}

pub(crate) fn round_started<'a>(
    events: &'a [CurrentEvent],
    phase: &str,
    index: usize,
    count: usize,
) -> Result<Option<(usize, &'a RotationStarted)>> {
    round_match(events, "rotation_started", phase, index, count, |e| match e {
        Event::RotationStarted(v) => Some((&v.phase, v.round, v.as_ref())),
        _ => None,
    })
}

pub(crate) fn round_promotion<'a>(
    events: &'a [CurrentEvent],
    phase: &str,
    index: usize,
    count: usize,
) -> Result<Option<(usize, &'a RotationPromotion)>> {
    round_match(events, "rotation_promotion", phase, index, count, |e| match e {
        Event::RotationPromotion(v) => Some((&v.phase, v.round, v.as_ref())),
        _ => None,
    })
}

pub(crate) fn round_refill_ready<'a>(
    events: &'a [CurrentEvent],
    phase: &str,
    index: usize,
    count: usize,
) -> Result<Option<(usize, &'a RotationRefillReady)>> {
    round_match(events, "rotation_refill_ready", phase, index, count, |e| match e {
        Event::RotationRefillReady(v) => Some((&v.phase, v.round, v.as_ref())),
        _ => None,
    })
}

// Read from the ordered transcript. Callers validating full rotation reports
// also authenticate the observation against its pool_observation_requested row.
pub(crate) fn round_baseline<'a>(
    events: &'a [CurrentEvent],
    phase: &str,
    index: usize,
    count: usize,
    run: &str,
    treasury_id: &str,
) -> Result<Option<(&'a RotationStarted, usize, &'a ApplicationPoolObservation)>> {
    let Some((at, start)) = round_started(events, phase, index, count)? else {
        return Ok(None);
    };
    let (observed_at, observation) = unique_event(
        events.iter().enumerate().filter_map(|(i, e)| match &e.detail {
            Event::ApplicationPoolObservation(o) if o.request == start.request => {
                Some((i, o.as_ref()))
            }
            _ => None,
        }),
        "application_pool_observation",
    )?
    .context("rotation baseline observation missing")?;
    let (registered_at, session) = unique_event(
        events.iter().enumerate().filter_map(|(i, e)| match &e.detail {
            Event::ApplicationSession(b) if b.session == observation.session => {
                Some((i, b.as_ref()))
            }
            _ => None,
        }),
        "application_session",
    )?
    .context("rotation session not registered")?;
    ensure!(
        session.run == run,
        "pool observation lacks application session"
    );
    ensure!(
        observation.query_started_micros <= observation.observed_micros,
        "pool observation timing invalid"
    );
    if !treasury_id.is_empty() && observation.state.get("treasury_id").is_some() {
        ensure!(
            observation.state["treasury_id"] == treasury_id,
            "pool observation treasury mismatch"
        );
    }
    let promotion = round_promotion(events, phase, index, count)?;
    ensure!(
        registered_at < observed_at && observed_at < at && promotion.is_none_or(|(p, _)| at < p),
        "rotation baseline events are out of order"
    );
    Ok(Some((start, observed_at, observation)))
}

fn verify_pool_request(
    events: &[CurrentEvent],
    observation: &ApplicationPoolObservation,
    treasury_id: &str,
) -> Result<()> {
    let (_, asked): (usize, &PoolObservationRequested) = unique_event(
        events.iter().enumerate().filter_map(|(i, e)| match &e.detail {
            Event::PoolObservationRequested(r) if r.request == observation.request => {
                Some((i, r.as_ref()))
            }
            _ => None,
        }),
        "pool_observation_requested",
    )?
    .context("unknown pool observation request")?;
    ensure!(
        asked.session == observation.session
            && asked.pool == observation.pool
            && asked.pool_name == observation.pool_name,
        "pool observation correlation mismatch"
    );
    ensure!(
        observation.state["treasury_id"] == treasury_id,
        "pool observation treasury mismatch"
    );
    Ok(())
}

pub(crate) type PassedRounds = std::collections::BTreeMap<(String, usize), u64>;

pub(crate) fn assess(
    registry: &Registry,
    m: &Manifest,
    events: &[CurrentEvent],
    cases: &[CaseRow],
    payments: Option<&crate::registry::VerifiedPayments>,
) -> Result<(Section, PassedRounds)> {
    let mut passed = PassedRounds::new();
    let config = registry.pins(&m.run_id)?.resolved_config;
    let mut results = Section::default();
    for phase in &m.phases {
        let (rounds, lifecycle) = match &phase.scenario {
            Scenario::Rotation { rounds, .. } | Scenario::RefillService { rounds, .. } => {
                (rounds, false)
            }
            Scenario::Lifecycle { rounds, .. } => (rounds, true),
            _ => continue,
        };
        let payments = payments.context("invalid application evidence for rotation")?;
        let mut round_results = Vec::new();
        for index in 0..rounds.len() {
            let mut result = match round_baseline(
                events,
                &phase.id,
                index,
                rounds.len(),
                &m.run_id,
                &m.treasury_id,
            )? {
                Some((start, _, observation)) => {
                    verify_pool_request(events, observation, &m.treasury_id)?;
                    let (result, generation) = evaluate_round(
                        phase,
                        events,
                        cases,
                        start,
                        observation,
                        &config,
                        payments,
                    )?;
                    if let Some(generation) = generation {
                        passed.insert((phase.id.clone(), index), generation);
                    }
                    result
                }
                None => {
                    Assessment::new(Status::Incomplete, json!({"reason":"rotation not started"}))
                }
            };
            result.detail["round"] = json!(index);
            round_results.push(result);
        }
        let mut result = if lifecycle {
            let verified = crate::restart_report::assess(events, m, phase)?;
            apply_restart(&mut passed, phase, &verified);
            let restart = verified.evidence;
            let status = lifecycle_status(&restart, &round_results);
            Assessment::new(status, json!({"rounds":round_results,"restart":restart}))
        } else {
            round_results
                .into_iter()
                .next()
                .context("rotation round missing")?
        };
        result.detail["phase"] = json!(phase.id);
        results.record(&phase.id, result.status);
        results.rows.push(result);
    }
    Ok((results, passed))
}
pub(crate) fn apply_restart(
    generations: &mut PassedRounds,
    phase: &Phase,
    restart: &crate::restart_report::RestartOutcome,
) {
    if !restart.reopened {
        generations.retain(|(id, _), _| id != &phase.id);
    }
}
fn lifecycle_status(restart: &Assessment, round_results: &[Assessment]) -> Status {
    if restart.status != Status::Passed
        || round_results.iter().any(|r| r.status == Status::Incomplete)
    {
        Status::Incomplete
    } else if round_results.iter().any(|r| r.status == Status::Failed) {
        Status::Failed
    } else {
        Status::Passed
    }
}
fn evaluate_round(
    phase: &Phase,
    events: &[CurrentEvent],
    cases: &[CaseRow],
    start: &RotationStarted,
    observation: &ApplicationPoolObservation,
    config: &Value,
    payments: &crate::registry::VerifiedPayments,
) -> Result<(Assessment, Option<u64>)> {
    let rounds = match &phase.scenario {
        Scenario::Rotation { rounds, .. }
        | Scenario::RefillService { rounds, .. }
        | Scenario::Lifecycle { rounds, .. } => rounds,
        _ => anyhow::bail!("unsupported rotation report"),
    };
    let index = start.round;
    let round = rounds.get(index).context("rotation round missing")?;
    let estimate = crate::lifecycle::depletion_estimate(
        observation,
        &crate::manifest::usdc(&round.expected_price_usdc)?.to_string(),
        round.depletion_cases.len(),
    )?;
    ensure!(
        start.estimate == estimate,
        "recorded depletion estimate changed"
    );
    let Some((promoted_at, boundary)) = round_promotion(events, &phase.id, index, rounds.len())?
    else {
        return Ok((
            Assessment::new(
                Status::Incomplete,
                json!({"reason":"promotion not observed"}),
            ),
            None,
        ));
    };
    ensure!(
        boundary.before == observation.state && boundary.round == index,
        "promotion baseline differs from fresh observation"
    );
    let pool = observation.pool.as_str();
    let Some((original, claim)) = replacement_job(boundary, pool, events, round)? else {
        return Ok((
            Assessment::new(
                Status::Incomplete,
                json!({"reason":"replacement allocation continuity not observed"}),
            ),
            None,
        ));
    };
    let job = original["id"]
        .as_str()
        .context("replacement job ID missing")?;
    let promoted = selected(&boundary.after, pool)?;
    let generation = promoted["generation"]
        .as_u64()
        .context("promoted generation missing")?;
    let active = active_wallet(promoted)?;
    let (started_at, _) = round_started(events, &phase.id, index, rounds.len())?
        .context("rotation start missing")?;
    let promotion = Promotion {
        started_at,
        promoted_at,
        claim,
        pool,
        generation,
        active,
        job,
    };
    let CaseOutcomes {
        overlap,
        admission_failed,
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
        payments,
        &promotion,
    )?;
    let Some((_, ready)) = round_refill_ready(events, &phase.id, index, rounds.len())? else {
        return Ok((
            Assessment::new(
                Status::Incomplete,
                json!({"reason":"confirmed refill readiness not observed","pending_service":overlap,"failed_cases":failures,"unresolved_cases":unresolved}),
            ),
            None,
        ));
    };
    verify_refill_readiness(ready, boundary, original, &promotion)?;
    let unobserved: Vec<_> = service_wallets.difference(&overlap_wallets).collect();
    let passed = !admission_failed && unobserved.is_empty() && unresolved.is_empty();
    Ok((
        Assessment::new(
            if admission_failed {
                Status::Failed
            } else if !passed {
                Status::Incomplete
            } else if !failures.is_empty() {
                Status::Failed
            } else {
                Status::Passed
            },
            json!({"failed_cases":failures,"unresolved_cases":unresolved,"rotation_status":if admission_failed {"failed"} else if !unobserved.is_empty() || !unresolved.is_empty(){"incomplete"}else{"passed"},"pending_service_status":if !unobserved.is_empty(){"not_observed"}else{"observed"},"pending_service":overlap,"unobserved_service_wallets":unobserved,"replacement_job":job,"generation":generation,"promotion":true,"refill_ready":true,"source_submissions":1}),
        ),
        passed.then_some(generation),
    ))
}

#[cfg(test)]
fn phase_result(
    phase: &Phase,
    raw_events: &[Value],
    cases: &[Value],
    start: &Value,
    observation: &Value,
    config: &Value,
    proofs: &std::collections::BTreeMap<String, Value>,
) -> Result<Value> {
    let cases: Vec<_> = cases
        .iter()
        .map(|row| CaseRow {
            case: row["case"].as_str().unwrap().into(),
            execution: row["execution"].as_str().unwrap().into(),
            phase: phase.id.clone(),
            semantic: row["semantic"].as_str().unwrap_or_default().into(),
            settlement: row["settlement"].as_str().unwrap_or_default().into(),
        })
        .collect();
    let events = CurrentEvent::from_values(raw_events)?;
    let start: RotationStarted = x402_treazury::config_io::decode_json(start)?;
    let observation: ApplicationPoolObservation =
        x402_treazury::config_io::decode_json(observation)?;
    let (assessment, generation) = evaluate_round(
        phase,
        &events,
        &cases,
        &start,
        &observation,
        config,
        &crate::registry::VerifiedPayments {
            proofs: proofs.clone(),
            outcomes: crate::registry::outcomes(raw_events)?,
        },
    )?;
    let result = serde_json::to_value(assessment)?;
    assert_eq!(generation.is_some(), result["rotation_status"] == "passed");
    Ok(result)
}
fn active_wallet(pool: &Value) -> Result<&Value> {
    pool["addresses"]
        .as_array()
        .context("promoted wallets missing")?
        .iter()
        .find(|w| w["role"] == "ACTIVE")
        .context("promoted active missing")
}

// Recheck the consumed slot and its generation against the same baseline.
// Another READY payer could independently satisfy consumed_reserve.
fn allocation<'a>(
    boundary: &RotationPromotion,
    pool: &str,
    state: &'a Value,
) -> Result<(Option<&'a Value>, ReserveClaimStatus)> {
    let (job, claim) = crate::lifecycle::consumption(&boundary.before, state, pool)?;
    ensure!(
        active_wallet(selected(state, pool)?)?["id"]
            == active_wallet(selected(&boundary.after, pool)?)?["id"],
        "refill changed the promoted wallet"
    );
    let Some(id) = job else {
        return Ok((None, claim));
    };
    state["funding_jobs"]
        .as_array()
        .context("refill jobs missing")?
        .iter()
        .find(|job| job["id"] == id)
        .context("replacement job disappeared")
        .map(|job| (Some(job), claim))
}

fn same_job(original: &Value, observed: &Value) -> Result<()> {
    for field in ["id", "pool_id", "wallet_id", "recipient", "operation_id"] {
        ensure!(
            original[field] == observed[field],
            "refill changed its original funding operation/binding"
        );
    }
    Ok(())
}

fn replacement_snapshot<'a>(
    event: &'a CurrentEvent,
    boundary: &RotationPromotion,
    round: &RotationRound,
) -> Option<(&'static str, &'a Value)> {
    match &event.detail {
        Event::RotationPromotion(v)
            if v.phase == boundary.phase && v.round == boundary.round =>
        {
            Some(("rotation_promotion", &v.after))
        }
        Event::RestartRequested(v) if v.phase == boundary.phase && v.round == boundary.round => {
            Some(("restart_requested", &v.state))
        }
        Event::RotationRefillReady(v)
            if v.phase == boundary.phase && v.round == boundary.round =>
        {
            Some(("rotation_refill_ready", &v.state))
        }
        Event::ApplicationPayment(v) if round.service_cases.iter().any(|id| id == &v.case) => {
            let state = &v.lifecycle;
            (!state.is_null() && state["available"] != false)
                .then_some(("application_payment", state))
        }
        Event::ApplicationReceipt(v) if round.service_cases.iter().any(|id| id == &v.case) => {
            let state = &v.receipt["lifecycle"]["state"];
            (!state.is_null() && state["available"] != false)
                .then_some(("application_receipt", state))
        }
        _ => None,
    }
}

// The promotion can leave a vacancy. Keep the first observed allocation
// through service and the restart checkpoint, independently of readiness.
pub(crate) fn replacement_job<'a>(
    boundary: &RotationPromotion,
    pool: &str,
    events: &'a [CurrentEvent],
    round: &RotationRound,
) -> Result<Option<(&'a Value, ReserveClaimStatus)>> {
    let mut original: Option<(&Value, ReserveClaimStatus)> = None;
    let mut checkpoint = false;
    let mut snapshots = events
        .iter()
        .filter_map(|event| replacement_snapshot(event, boundary, round))
        .enumerate();
    while let Some((index, (kind, state))) = snapshots.next() {
        if kind == "rotation_refill_ready" {
            ensure!(
                snapshots.next().is_none(),
                "refill observation follows readiness"
            );
            break;
        }
        ensure!(
            !checkpoint,
            "service observation follows the restart request"
        );
        checkpoint = kind == "restart_requested";
        let (observed, claim) = allocation(boundary, pool, state)?;
        if index == 0 {
            ensure!(
                kind == "rotation_promotion",
                "refill observation predates promotion"
            );
            ensure!(
                boundary.replacement_job.as_deref()
                    == observed.and_then(|j| j["id"].as_str()),
                "replacement job mismatch"
            );
        }
        let Some(job) = observed else {
            ensure!(original.is_none(), "replacement allocation disappeared");
            continue;
        };
        if job["operation_id"].as_str().is_none_or(str::is_empty) {
            return Ok(None);
        }
        if let Some((first, _)) = &original {
            same_job(first, job)?;
        } else {
            original = Some((job, claim));
        }
    }
    Ok(original)
}

struct Promotion<'a> {
    started_at: usize,
    promoted_at: usize,
    claim: ReserveClaimStatus,
    pool: &'a str,
    generation: u64,
    active: &'a Value,
    job: &'a str,
}

#[derive(Default)]
struct CaseOutcomes {
    overlap: Vec<Value>,
    admission_failed: bool,
    failures: Vec<String>,
    unresolved: Vec<String>,
    service_wallets: std::collections::BTreeSet<String>,
    overlap_wallets: std::collections::BTreeSet<String>,
}

fn resolved_case(case: &CaseRow, has_proof: bool) -> bool {
    match (case.semantic.as_str(), case.settlement.as_str()) {
        ("PASSED" | "FAILED", "USED") => has_proof,
        ("FAILED", "NOT_SIGNED" | "EXPIRED_UNUSED") => !has_proof,
        _ => false,
    }
}

struct CasePaymentContext<'a> {
    events: &'a [CurrentEvent],
    observation: &'a ApplicationPoolObservation,
    round: &'a RotationRound,
    outcomes: &'a std::collections::BTreeMap<String, String>,
    promotion: &'a Promotion<'a>,
}

fn evaluate_case_payments(
    id: &str,
    failed: bool,
    is_service: bool,
    wallet: &str,
    payments: &[(usize, &ApplicationPayment)],
    context: &CasePaymentContext<'_>,
    state: &mut CaseOutcomes,
) -> Result<()> {
    let CasePaymentContext {
        events,
        observation,
        round,
        outcomes,
        promotion,
    } = *context;
    for &(at, payment) in payments {
        ensure!(
            at > promotion.started_at && (at > promotion.promoted_at) == is_service,
            "rotation admission outside its phase"
        );
        if !verify_case_admission(payment, wallet, observation, round, id, promotion)? {
            state.admission_failed = true;
            if !state.failures.iter().any(|f| f == id) {
                state.failures.push(id.to_owned());
            }
            continue;
        }
        let unused = outcomes
            .get(&payment.attempt_id)
            .is_some_and(|s| s == "EXPIRED_UNUSED");
        if failed || unused || !is_service {
            continue;
        }
        if let Some(evidence) = service_overlap(events, payment, id, promotion.job)? {
            state.overlap_wallets.insert(wallet.to_owned());
            state.overlap.push(evidence);
        }
    }
    Ok(())
}

fn case_outcomes(
    round: &RotationRound,
    events: &[CurrentEvent],
    cases: &[CaseRow],
    observation: &ApplicationPoolObservation,
    config: &Value,
    payments: &crate::registry::VerifiedPayments,
    promotion: &Promotion<'_>,
) -> Result<CaseOutcomes> {
    let crate::registry::VerifiedPayments { proofs, outcomes } = payments;
    let trigger = round.depletion_cases.iter().rev().find(|id| {
        cases
            .iter()
            .any(|case| case.case == **id && case.execution != "SKIPPED_TARGET_REACHED")
    });
    let mut state = CaseOutcomes::default();
    for id in round.depletion_cases.iter().chain(&round.service_cases) {
        let case = cases
            .iter()
            .find(|c| c.case == *id)
            .context("phase case missing")?;
        if case.execution == "SKIPPED_TARGET_REACHED" {
            continue;
        } // registry independently validates skipped suffixes
        let failed = case.semantic == "FAILED";
        if failed {
            state.failures.push(id.clone());
        }
        if case.execution != "COMPLETED" {
            state.unresolved.push(id.clone());
            continue;
        }
        let (_, claim): (usize, &ApplicationClaim) = unique_event(
            events.iter().enumerate().filter_map(|(i, e)| match &e.detail {
                Event::ApplicationClaim(c) if c.case == *id => Some((i, c.as_ref())),
                _ => None,
            }),
            "application_claim",
        )?
        .context("rotation claim missing")?;
        let wallet = config["wallet_bindings"][&claim.server][&claim.source]["wallet"]
            .as_str()
            .context("rotation wallet binding missing")?;
        let is_service = round.service_cases.contains(id);
        if is_service {
            state.service_wallets.insert(wallet.to_owned());
        }
        if !resolved_case(case, proofs.contains_key(id)) {
            state.unresolved.push(id.clone());
            continue;
        }
        let case_payments: Vec<_> = events
            .iter()
            .enumerate()
            .filter_map(|(at, e)| match &e.detail {
                Event::ApplicationPayment(p) if p.case == *id => Some((at, p.as_ref())),
                _ => None,
            })
            .collect();
        ensure!(
            failed || !case_payments.is_empty(),
            "rotation admission missing"
        );
        if trigger == Some(id)
            && !proven_consumption(&case_payments, promotion, round, id, proofs, outcomes)?
        {
            state.unresolved.push(id.clone());
        }
        evaluate_case_payments(
            id,
            failed,
            is_service,
            wallet,
            &case_payments,
            &CasePaymentContext {
                events,
                observation,
                round,
                outcomes,
                promotion,
            },
            &mut state,
        )?;
    }
    ensure!(trigger.is_some(), "promotion without depletion");
    Ok(state)
}

fn service_overlap(
    events: &[CurrentEvent],
    payment: &ApplicationPayment,
    id: &str,
    job: &str,
) -> Result<Option<Value>> {
    let (_, receipt): (usize, &ApplicationReceipt) = unique_event(
        events.iter().enumerate().filter_map(|(i, e)| match &e.detail {
            Event::ApplicationReceipt(r)
                if r.case == id && r.attempt_id == payment.attempt_id =>
            {
                Some((i, r.as_ref()))
            }
            _ => None,
        }),
        "application_receipt",
    )?
    .context("rotation attempt observation missing")?;
    let (_, debit): (usize, &ApplicationDebitCheck) = unique_event(
        events.iter().enumerate().filter_map(|(i, e)| match &e.detail {
            Event::ApplicationDebitVerified(d)
                if d.case == id && d.attempt_id == payment.attempt_id =>
            {
                Some((i, d.as_ref()))
            }
            _ => None,
        }),
        "application_debit_verified",
    )?
    .context("rotation attempt observation missing")?;
    if payment.lifecycle["available"] == false
        || receipt.receipt["lifecycle"]["state"].is_null()
    {
        return Ok(None);
    }
    crate::lifecycle::refill_service(payment, receipt, debit, job)
}

// An application intent alone can survive a failed journal commit.
// A complete case total covers every retry with proof or canonical non-use.
fn proven_consumption(
    admissions: &[(usize, &ApplicationPayment)],
    promotion: &Promotion<'_>,
    round: &RotationRound,
    id: &str,
    proofs: &std::collections::BTreeMap<String, Value>,
    outcomes: &std::collections::BTreeMap<String, String>,
) -> Result<bool> {
    for (_, payment) in admissions {
        if payment.payer_role == "READY"
            && payment.pool_name == round.pool
            && payment.reserve_slot.as_deref() == Some(promotion.claim.slot.as_str())
            && payment.claim_generation == u64::try_from(promotion.claim.generation).ok()
            && promoted_payer(payment, promotion)?
            && (proofs.contains_key(id)
                || outcomes
                    .get(&payment.attempt_id)
                    .is_some_and(|s| s == "EXPIRED_UNUSED"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn verify_case_admission(
    payment: &ApplicationPayment,
    wallet: &str,
    observation: &ApplicationPoolObservation,
    round: &RotationRound,
    id: &str,
    promotion: &Promotion<'_>,
) -> Result<bool> {
    ensure!(
        payment.session == observation.session
            && payment.admitted_micros >= observation.observed_micros,
        "rotation payment predates baseline or uses another application session"
    );
    ensure!(
        payment.pool_name == wallet,
        "rotation payment wallet scope mismatch"
    );
    if round.service_cases.iter().any(|case| case == id) && wallet == round.pool {
        return promoted_payer(payment, promotion);
    }
    Ok(true)
}

fn promoted_payer(payment: &ApplicationPayment, promotion: &Promotion<'_>) -> Result<bool> {
    let Promotion {
        pool,
        generation,
        active,
        ..
    } = *promotion;
    Ok(payment.pool == pool
        && Some(payment.wallet.as_str()) == active["id"].as_str()
        && payment.generation == generation
        && payment.address.parse::<Address>()?
            == active["address"]
                .as_str()
                .context("promoted address missing")?
                .parse::<Address>()?)
}

fn verify_refill_readiness(
    ready: &RotationRefillReady,
    boundary: &RotationPromotion,
    original: &Value,
    promotion: &Promotion<'_>,
) -> Result<()> {
    let Promotion {
        pool,
        generation,
        job,
        ..
    } = *promotion;
    ensure!(
        ready.job == job && ready.state["treasury_id"] == boundary.before["treasury_id"],
        "refill readiness identity mismatch"
    );
    let completed_job = allocation(boundary, pool, &ready.state)
        .context("refill changed its original funding operation/binding")?
        .0
        .context("ready reserve does not occupy the consumed slot")?;
    same_job(original, completed_job)?;
    ensure!(
        refill_ready(&ready.state, pool, job, generation)?,
        "recorded refill is not ready"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wallet(id: &str, n: u64, role: &str, balance: &str) -> Value {
        json!({"id":id,"address":format!("0x{n:040x}"),"low_balance":false,"role":role,"target":"100","balance_estimate_atomic":balance,"destination_recorded":role!="ALLOCATED","destination_disputed":null})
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
        let before = json!({"schema_version":2,"state_schema_version":23,"treasury_id":"t","pools":[{"id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":0,"addresses":[wallet("a",1,"ACTIVE","0"),wallet("b",2,"READY","100")],"reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":4,"wallet_id":"b","destination_ready":true}]}],"funding_jobs":[],"source_operations":[]});
        let after = json!({"schema_version":2,"state_schema_version":23,"treasury_id":"t","pools":[{"id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":0,"addresses":[wallet("a",1,"RETAINED","0"),wallet("b",2,"ACTIVE","90"),wallet("c",3,"ALLOCATED","0")],"reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":5,"wallet_id":"c","destination_ready":false}]}],"funding_jobs":[{"id":"j","pool_id":"p","pool_name":"pool","wallet_id":"c","recipient":format!("0x{:040x}",3),"target":"100","operation_id":"op","complete":false,"quoted":false,"source_status":null,"credit_recorded":false,"provider_outcome":null,"timed_out":false}],"source_operations":[]});
        let observation = json!({"request":"request","session":"session","pool":"p","pool_name":"pool","query_started_micros":5,"observed_micros":10,"state":before,"balances":{"schema_version":2,"block_height":12,"block_hash":format!("0x{:064x}",1),"wallets":{"a":balance("0"),"b":balance("100")},"unresolved":{}}});
        let parsed_obs: ApplicationPoolObservation =
            x402_treazury::config_io::decode_json(&observation).unwrap();
        let start = json!({"phase":"rotation","round":0,"request":"request","estimate":crate::lifecycle::depletion_estimate(&parsed_obs,"10",1).unwrap()});
        let mut ready = after.clone();
        ready["pools"][0]["addresses"][2] = wallet("c", 3, "READY", "100");
        ready["pools"][0]["reserve_claims"][0]["destination_ready"] = json!(true);
        ready["funding_jobs"][0]["complete"] = json!(true);
        ready["funding_jobs"][0]["credit_recorded"] = json!(true);
        ready["funding_jobs"][0]["source_status"] = json!("CONFIRMED");
        ready["funding_jobs"][0]["quoted"] = json!(true);
        ready["source_operations"] = json!([{"operation_id":"op","submission":"CONFIRMED","attempts":1,"facts":{"txid":"tx","expiry_height":200,"amount_zatoshis":100,"fee_zatoshis":10,"deadline":5000},"prepared_record_sha256":"ab".repeat(32)}]);
        let mut events = vec![
            json!({"kind":"rotation_started","detail":start}),
            json!({"kind":"rotation_promotion","detail":{"phase":"rotation","round":0,"before":before,"after":after,"replacement_job":"j","skipped":[]}}),
        ];
        let mut cases = Vec::new();
        let mut proofs = std::collections::BTreeMap::new();
        for id in ["d", "s"] {
            cases.push(
                json!({"case":id,"execution":"COMPLETED","semantic":"PASSED","settlement":"USED"}),
            );
            events.push(json!({"kind":"application_claim","detail":{"case":id,"server":"main","source":"api","tool":"api_read","mode":"managed","session":"session","started_micros":1}}));
            let payment = json!({"payer_role":if id=="d" {"READY"}else{"ACTIVE"},"reserve_slot":if id=="d" {json!("small")} else {Value::Null},"claim_generation":if id=="d" {json!(4)} else {Value::Null},"case":id,"session":"session","attempt_id":id,"pool":"p","pool_name":"pool","wallet":"b","generation":0,"requirements_hash":"h","stage":"signed_admission_pending","admission_evidence_version":2,"ownership_evidence_version":1,"balance_evidence":{"schema_version":3,"estimate_atomic":null},"address":format!("0x{:040x}",2),"amount":"10","admitted_micros":20,"lifecycle":after});
            let receipt = json!({"case":id,"session":"session","attempt_id":id,"receipt":{"classification":"seller_success","transaction":id,"signed_request_started_micros":30,"response_observed_micros":40,"lifecycle":{"observed_micros":50,"state":after}}});
            let debit = json!({"case":id,"session":"session","attempt_id":id,"status":"verified","proof":{"payer":payment["address"],"payee":format!("0x{:040x}",5),"amount_atomic":"10","transaction":id,"nonce":format!("0x{:064x}",1),"block_height":1,"block_hash":format!("0x{:064x}",2)}});
            proofs.insert(id.into(), debit["proof"].clone());
            for (kind, detail) in [
                ("application_payment", payment),
                ("application_receipt", receipt),
                ("application_debit_verified", debit),
            ] {
                events.push(json!({"kind":kind,"detail":detail}));
            }
        }
        let promotion = events.remove(1);
        events.insert(5, promotion);
        events.push(json!({"kind":"rotation_refill_ready","detail":{"phase":"rotation","round":0,"job":"j","state":ready}}));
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
    fn single_round_baseline_orders_the_registered_observation_start_and_promotion() {
        let raw_events = [
            json!({"kind":"application_session","detail":{"version":1,"run":"run","session":"s","registry":"db","pin_digest":"p","config_sha256":"c","expires_at":100}}),
            json!({"kind":"application_pool_observation","detail":{"request":"q","session":"s","pool":"p","pool_name":"pool","query_started_micros":1,"observed_micros":2,"state":{},"balances":{}}}),
            json!({"kind":"rotation_started","detail":{"phase":"rotation","round":0,"request":"q","estimate":{}}}),
            json!({"kind":"rotation_promotion","detail":{"phase":"rotation","round":0,"before":{},"after":{},"replacement_job":null,"skipped":[]}}),
        ];
        let events = CurrentEvent::from_values(&raw_events).unwrap();
        for len in 2..=4 {
            assert_eq!(
                round_baseline(&events[..len], "rotation", 0, 1, "run", "")
                    .unwrap()
                    .is_some(),
                len >= 3
            );
        }
        for at in 0..3 {
            let mut swapped = raw_events.clone();
            swapped.swap(at, at + 1);
            let swapped = CurrentEvent::from_values(&swapped).unwrap();
            assert!(round_baseline(&swapped, "rotation", 0, 1, "run", "").is_err());
        }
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
        assert_eq!(result["rotation_status"], "failed");
    }

    #[test]
    fn valid_overlap_cannot_mask_another_admission() {
        let mut f = fixture();
        assert_eq!(assess(&f).unwrap()["rotation_status"], "passed");
        let mut wrong =
            f.1.iter()
                .find(|e| e["kind"] == "application_payment" && e["detail"]["case"] == "s")
                .unwrap()
                .clone();
        wrong["detail"]["generation"] = json!(1);
        wrong["detail"]["attempt_id"] = json!("second");
        let ready =
            f.1.iter()
                .position(|e| e["kind"] == "rotation_refill_ready")
                .unwrap();
        f.1.insert(ready, wrong);
        for semantic in ["PASSED", "FAILED"] {
            f.2[1]["semantic"] = json!(semantic);
            assert_eq!(assess(&f).unwrap()["rotation_status"], "failed");
        }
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
            events.insert(events.len() - 1, event);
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
        let state = &events.last().unwrap()["detail"]["state"];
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
            "invalid lifecycle snapshot"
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
        let parsed = CurrentEvent::from_values(&events).unwrap();
        assert!(
            round_refill_ready(&parsed, "rotation", 1, 2)
                .unwrap()
                .is_none()
        );
        let mut invalid = events.clone();
        invalid.push(events[5].clone());
        let parsed_invalid = CurrentEvent::from_values(&invalid).unwrap();
        assert!(round_promotion(&parsed_invalid, "rotation", 0, 2).is_err());
        invalid.last_mut().unwrap()["detail"]["round"] = json!(2);
        let parsed_invalid = CurrentEvent::from_values(&invalid).unwrap();
        assert!(round_promotion(&parsed_invalid, "rotation", 0, 2).is_err());
        invalid.last_mut().unwrap()["detail"]["round"] = json!("1");
        assert!(CurrentEvent::from_values(&invalid).is_err());
    }
    #[test]
    fn provider_failure_does_not_discard_later_verified_rotation_and_refill() {
        let (phase, events, mut cases, start, observation, config, proofs) = fixture();
        cases[0]["semantic"] = json!("FAILED");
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
                let unresolved = settlement != "USED" || !proof;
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
        assert!(assess(&f).is_err());
        f.2.remove(0);
        assert_eq!(assess(&f).unwrap_err().to_string(), "phase case missing");
    }

    #[test]
    fn promotion_requires_the_consumed_ready_admission() {
        for (key, value) in [
            ("pool", json!("other")),
            ("wallet", json!("a")),
            ("address", json!(format!("0x{:040x}", 1))),
            ("payer_role", json!("ACTIVE")),
            ("generation", json!(1)),
            ("reserve_slot", json!("large")),
            ("claim_generation", json!(5)),
        ] {
            let mut f = fixture();
            f.1[2]["detail"][key] = value;
            assert_ne!(assess(&f).unwrap()["rotation_status"], "passed", "{key}");
        }
        for at in [0, 5] {
            let mut f = fixture();
            f.1.swap(2, at);
            assert!(assess(&f).is_err());
        }
        let mut f = fixture();
        f.1.push(json!({"kind":"payment_observed","detail":{"case":"d","owner_closed":true,"outcome":"EXPIRED_UNUSED","attempts":[{"attempt_id":"d","resolution":{"attempt_id":"d","outcome":"EXPIRED_UNUSED","height":1,"block_time":1,"hash":format!("0x{:064x}",1)}}]}}));
        f.6.remove("d");
        f.2[0]["semantic"] = json!("FAILED");
        f.2[0]["settlement"] = json!("EXPIRED_UNUSED");
        assert_eq!(assess(&f).unwrap()["rotation_status"], "passed");

        // An earlier expired authorization can be the consuming attempt,
        // even if another payer was tried later in the same case.
        let mut retry = f.1[2].clone();
        retry["detail"]["attempt_id"] = json!("later");
        retry["detail"]["payer_role"] = json!("ACTIVE");
        retry["detail"]["wallet"] = json!("a");
        retry["detail"]["address"] = json!(format!("0x{:040x}", 1));
        f.1.insert(3, retry);
        f.2[0]["settlement"] = json!("USED");
        f.6.insert("d".into(), json!({"attempts":[{"attempt_id":"later"}]}));
        assert_eq!(assess(&f).unwrap()["rotation_status"], "passed");
        f.1[2]["detail"]["reserve_slot"] = json!("large");
        assert_ne!(assess(&f).unwrap()["rotation_status"], "passed");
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
            let index = if pointer.starts_with("/0/") {
                5
            } else {
                f.1.len() - 1
            };
            *f.1[index].pointer_mut(&pointer[2..]).unwrap() = value;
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
            f.1.insert(f.1.len() - 1, duplicate);
            assert!(assess(&f).is_err(), "duplicate {kind}");
        }
        // Case lookup deliberately retains the first match.
        let mut f = fixture();
        f.2.push(json!({"case":"s","execution":"FAILED"}));
        assert_eq!(assess(&f).unwrap(), assess(&fixture()).unwrap());
    }

    fn delayed() -> Fixture {
        let mut f = fixture();
        let promotion = &mut f.1[5]["detail"];
        promotion["replacement_job"] = Value::Null;
        let vacant = &mut promotion["after"];
        vacant["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .pop();
        vacant["pools"][0]["reserve_claims"][0]["wallet_id"] = Value::Null;
        vacant["funding_jobs"] = json!([]);
        f
    }

    fn service_state<'a>(f: &'a mut Fixture, kind: &str) -> &'a mut Value {
        let event =
            f.1.iter_mut()
                .find(|e| e["kind"] == kind && e["detail"]["case"] == "s")
                .unwrap();
        if kind == "application_payment" {
            &mut event["detail"]["lifecycle"]
        } else {
            &mut event["detail"]["receipt"]["lifecycle"]["state"]
        }
    }

    #[test]
    fn delayed_allocation_uses_pending_service_without_rewriting_promotion() {
        let mut f = delayed();
        let promotion = f.1[0].clone();
        assert_eq!(assess(&f).unwrap(), assess(&fixture()).unwrap());
        assert_eq!(f.1[0], promotion);
        let ready = f.1.pop().unwrap();
        let pending = assess(&f).unwrap();
        assert_eq!(pending["status"], "incomplete");
        assert_eq!(pending["pending_service"][0]["job"], "j");
        f.1.insert(1, ready);
        assert!(
            assess(&f).is_err(),
            "pending service cannot follow readiness"
        );
    }

    #[test]
    fn service_timeout_evidence_is_independent_of_allocation_identity() {
        for kind in ["application_payment", "application_receipt"] {
            for timeout in [
                None,
                Some(Value::Null),
                Some(json!("false")),
                Some(json!(1)),
            ] {
                let mut f = delayed();
                let job = &mut service_state(&mut f, kind)["funding_jobs"][0];
                if let Some(value) = timeout {
                    job["timed_out"] = value;
                } else {
                    job.as_object_mut().unwrap().remove("timed_out");
                }
                assert_eq!(assess(&f).unwrap()["status"], "incomplete");
                service_state(&mut f, kind)["funding_jobs"][0]["recipient"] = json!("changed");
                assert!(assess(&f).is_err());
            }
        }
    }

    #[test]
    fn readiness_cannot_supply_missing_pending_service_evidence() {
        let mut f = delayed();
        let vacant = f.1[0]["detail"]["after"].clone();
        *service_state(&mut f, "application_payment") = vacant.clone();
        // Allocation during the call cannot prove a full pending interval.
        let result = assess(&f).unwrap();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["pending_service_status"], "not_observed");
        *service_state(&mut f, "application_receipt") = vacant;
        assert_eq!(assess(&f).unwrap()["status"], "incomplete");
        let mut f = delayed();
        service_state(&mut f, "application_payment")["funding_jobs"][0]["operation_id"] =
            Value::Null;
        assert_eq!(assess(&f).unwrap()["status"], "incomplete");
        for kind in ["application_payment", "application_receipt"] {
            let mut f = delayed();
            *service_state(&mut f, kind) = if kind == "application_payment" {
                json!({"available":false,"reason":"status_observation_unavailable"})
            } else {
                Value::Null
            };
            assert_eq!(assess(&f).unwrap()["status"], "incomplete");
        }
    }

    #[test]
    fn another_valid_promotion_cannot_supply_the_delayed_replacement() {
        let mut f = delayed();
        let mut other = service_state(&mut f, "application_payment").clone();
        let boundary = &mut f.1[5]["detail"];
        let large = json!({"slot":"large","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":9,"wallet_id":"d","destination_ready":true});
        for state in ["before", "after"] {
            let pool = &mut boundary[state]["pools"][0];
            pool["addresses"]
                .as_array_mut()
                .unwrap()
                .push(wallet("d", 4, "READY", "100"));
            pool["reserve_claims"]
                .as_array_mut()
                .unwrap()
                .push(large.clone());
        }
        let pool = &mut other["pools"][0];
        pool["addresses"][1] = wallet("b", 2, "READY", "100");
        pool["addresses"]
            .as_array_mut()
            .unwrap()
            .push(wallet("d", 4, "ACTIVE", "90"));
        pool["reserve_claims"] = json!([
            boundary["before"]["pools"][0]["reserve_claims"][0],
            {"slot":"large","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":10,"wallet_id":"c","destination_ready":false}
        ]);
        let typed_boundary: RotationPromotion =
            x402_treazury::config_io::decode_json(boundary).unwrap();
        assert!(
            allocation(&typed_boundary, "p", &typed_boundary.after)
                .unwrap()
                .0
                .is_none()
        );
        assert_eq!(
            crate::lifecycle::consumed_reserve(
                &typed_boundary.before,
                &other,
                "p"
            )
            .unwrap()
            .as_deref(),
            Some("j")
        );
        assert!(allocation(&typed_boundary, "p", &other).is_err());
    }

    #[test]
    fn delayed_allocation_rejects_changed_service_or_readiness_evidence() {
        for (path, value) in [
            ("/pools/0/reserve_claims/0/generation", json!(6)),
            ("/pools/0/reserve_claims/0/slot", json!("large")),
            ("/funding_jobs/0/id", json!("other")),
            ("/funding_jobs/0/operation_id", json!("other")),
            ("/funding_jobs/0/wallet_id", json!("other")),
            ("/funding_jobs/0/recipient", json!(format!("0x{:040x}", 4))),
        ] {
            for kind in [
                "application_payment",
                "application_receipt",
                "rotation_refill_ready",
            ] {
                let mut f = delayed();
                let state = if kind == "rotation_refill_ready" {
                    &mut f.1.last_mut().unwrap()["detail"]["state"]
                } else {
                    service_state(&mut f, kind)
                };
                *state.pointer_mut(path).unwrap() = value.clone();
                assert!(assess(&f).is_err(), "{kind} {path}");
            }
        }
        // Consistent admission and receipt still have to match readiness.
        let mut f = delayed();
        for kind in ["application_payment", "application_receipt"] {
            service_state(&mut f, kind)["funding_jobs"][0]["operation_id"] = json!("other");
        }
        assert!(assess(&f).is_err());
    }
}
