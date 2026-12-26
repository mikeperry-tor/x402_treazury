//! Authenticate the supervisor's restart transcript against registered sessions,
//! process completion, round baselines and durable funding continuity.
use crate::events::QualificationEvent as Event;
use crate::lifecycle::restart::{self, Checkpoint};
use crate::manifest::{Manifest, Phase, Restart, Scenario};
use crate::registry::{
    decisions::{Assessment, Status},
    projection::CurrentEvent,
};
use crate::rotation_report::{round_baseline, round_promotion, round_refill_ready};
use anyhow::{Context, Result, ensure};
#[cfg(test)]
use serde_json::Value;
use serde_json::json;

#[derive(Default)]
struct RestartState {
    requested: Option<usize>,
    drained: Option<usize>,
    completed: Option<usize>,
}
impl RestartState {
    fn record(&mut self, kind: &str, at: usize) -> Result<()> {
        match kind {
            "restart_requested" if self.requested.is_none() => self.requested = Some(at),
            "restart_drained" if self.requested.is_some() && self.drained.is_none() => {
                self.drained = Some(at)
            }
            "restart_completed" if self.drained.is_some() && self.completed.is_none() => {
                self.completed = Some(at)
            }
            _ => anyhow::bail!("unexpected restart transition"),
        }
        Ok(())
    }
}

#[cfg(test)]
fn report(events: &[Value], m: &Manifest, phase: &Phase) -> Result<Value> {
    let events = CurrentEvent::from_values(events)?;
    Ok(serde_json::to_value(assess(&events, m, phase)?.evidence)?)
}
pub(crate) struct RestartOutcome {
    pub evidence: Assessment,
    pub reopened: bool,
}
impl RestartOutcome {
    fn incomplete(reason: &str, reopened: bool) -> Self {
        Self {
            evidence: Assessment::new(Status::Incomplete, json!({"reason":reason})),
            reopened,
        }
    }
}
fn unique_session<'a>(
    events: &'a [CurrentEvent],
    session: &str,
) -> Result<Option<(usize, &'a crate::events::Binding)>> {
    let mut found = events.iter().enumerate().filter_map(|(i, e)| match &e.detail {
        Event::ApplicationSession(b) if b.session == session => Some((i, b.as_ref())),
        _ => None,
    });
    let result = found.next();
    ensure!(
        found.next().is_none(),
        "duplicate rotation evidence: application_session"
    );
    Ok(result)
}
fn unique_child_finished<'a>(
    events: &'a [CurrentEvent],
    session: &str,
) -> Result<Option<(usize, &'a crate::events::ChildFinished)>> {
    let mut found = events.iter().enumerate().filter_map(|(i, e)| match &e.detail {
        Event::ChildFinished(c) if c.session == session => Some((i, c.as_ref())),
        _ => None,
    });
    let result = found.next();
    ensure!(
        found.next().is_none(),
        "duplicate rotation evidence: child_finished"
    );
    Ok(result)
}
pub(crate) fn assess(
    events: &[CurrentEvent],
    manifest: &Manifest,
    phase: &Phase,
) -> Result<RestartOutcome> {
    let Scenario::Lifecycle {
        restart,
        ref rounds,
        ..
    } = phase.scenario
    else {
        anyhow::bail!("restart report requires lifecycle")
    };
    let mut state = RestartState::default();
    for (at, event) in events.iter().enumerate() {
        let (kind, ev_phase, round) = match &event.detail {
            Event::RestartRequested(r) => ("restart_requested", r.phase.as_str(), r.round),
            Event::RestartDrained(r) => ("restart_drained", r.phase.as_str(), r.round),
            Event::RestartCompleted(r) => ("restart_completed", r.phase.as_str(), r.round),
            _ => continue,
        };
        if ev_phase != phase.id {
            continue;
        }
        ensure!(round == 0, "restart belongs to another round");
        state.record(kind, at)?;
    }
    let Some(requested_at) = state.requested else {
        return Ok(RestartOutcome::incomplete(
            "restart checkpoint not observed",
            false,
        ));
    };
    let Some(drained_at) = state.drained else {
        return Ok(RestartOutcome::incomplete(
            "graceful drain not verified",
            false,
        ));
    };
    let Some(completed_at) = state.completed else {
        return Ok(RestartOutcome::incomplete(
            "application reopening not verified",
            false,
        ));
    };
    let Event::RestartRequested(requested) = &events[requested_at].detail else {
        unreachable!()
    };
    let Event::RestartDrained(drained) = &events[drained_at].detail else {
        unreachable!()
    };
    let Event::RestartCompleted(completed) = &events[completed_at].detail else {
        unreachable!()
    };
    ensure!(
        json!(requested.checkpoint) == serde_json::to_value(restart)?,
        "restart checkpoint differs from manifest"
    );
    let previous = &requested.binding;
    let next = &completed.binding;
    ensure!(
        previous.version == 1
            && next.version == 1
            && previous.run == manifest.run_id
            && next.run == previous.run
            && next.session != previous.session
            && !previous.session.is_empty()
            && !next.session.is_empty()
            && previous.registry == next.registry
            && previous.pin_digest == next.pin_digest
            && previous.config_sha256 == next.config_sha256
            && previous.expires_at == next.expires_at,
        "restart changed authority/configuration or reused session identity"
    );
    ensure!(
        drained.binding == *previous && completed.previous_binding == *previous,
        "restart transcript previous-session mismatch"
    );
    let (old_at, old) = unique_session(events, &previous.session)?
        .context("old session is not registered")?;
    let (new_at, new) = unique_session(events, &next.session)?
        .context("new session is not registered")?;
    ensure!(
        old == previous && new == next,
        "restart binding differs from registered session"
    );
    let (closed_at, closed) = unique_child_finished(events, &previous.session)?
        .context("restart lacks owned-child completion")?;
    ensure!(
        closed.success
            && closed.exit_code == Some(0)
            && !closed.forced_kill
            && closed.valid_output
            && closed.reason == "lifecycle_restart"
            && closed.pid > 0
            && drained.closed["session"] == previous.session
            && drained.closed["complete"] == true
            && drained.closed["process"] == serde_json::to_value(closed)?,
        "restart did not cleanly drain its owned child"
    );
    ensure!(
        old_at < requested_at
            && requested_at < closed_at
            && closed_at < drained_at
            && drained_at < new_at
            && new_at < completed_at,
        "restart session/process events are out of order"
    );
    let pool = requested.pool.as_str();
    let job = requested.job.as_str();
    ensure!(!pool.is_empty(), "restart pool missing");
    ensure!(!job.is_empty(), "restart job missing");
    let snapshot = crate::lifecycle::snapshot(&requested.state)?;
    let selected = snapshot
        .pools
        .iter()
        .find(|p| p.id == pool)
        .context("restart selected pool missing")?;
    let (promoted_at, promotion) =
        round_promotion(events, &phase.id, 0, rounds.len())?
            .context("restart first promotion missing")?;
    ensure!(promoted_at < requested_at, "restart preceded promotion");
    ensure!(
        rounds.len() == 2
            && selected.name == rounds[0].pool
            && snapshot.treasury_id == manifest.treasury_id,
        "restart does not belong to the first rotation pool"
    );
    let Some((original, _)) =
        crate::rotation_report::replacement_job(promotion, pool, events, &rounds[0])?
    else {
        return Ok(RestartOutcome::incomplete(
            "replacement allocation continuity not observed",
            false,
        ));
    };
    ensure!(
        original["id"] == job,
        "restart does not belong to the first verified replacement"
    );
    let checkpoint = match restart {
        Restart::QueuedRefill => Checkpoint::QueuedRefill,
        Restart::SubmittedDeposit => Checkpoint::SubmittedDeposit,
    };
    let continuity = restart::continuity(
        &requested.state,
        &drained.state,
        &completed.state,
        pool,
        job,
        checkpoint,
    )?;
    ensure!(
        completed.continuity == continuity,
        "recorded restart continuity differs from durable evidence"
    );
    // The rotation report owns the readiness proof. Check its position
    // against the restart transcript whenever the event is present.
    let ready_at = round_refill_ready(events, &phase.id, 0, rounds.len())?.map(|(at, _)| at);
    ensure!(
        ready_at.is_none_or(|at| completed_at < at),
        "first refill readiness preceded restart completion"
    );
    for (index, expected_session) in [(0, &previous.session), (1, &next.session)] {
        let Some((_, observed_at, observation)) =
            round_baseline(events, &phase.id, index, rounds.len(), &manifest.run_id, &manifest.treasury_id)?
        else {
            return Ok(RestartOutcome::incomplete(
                "rotation round lacks a session baseline",
                index == 1 && ready_at.is_some(),
            ));
        };
        ensure!(
            observation.session == *expected_session,
            "rotation used another restart session"
        );
        if index == 1 {
            ensure!(
                ready_at.is_some_and(|at| at < observed_at),
                "second round observation preceded reopening or first refill readiness"
            );
        }
    }
    Ok(RestartOutcome {
        reopened: true,
        evidence: Assessment::new(
            Status::Passed,
            json!({"checkpoint":restart,"from_session":previous.session,"to_session":next.session,"continuity":continuity}),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Manifest, Phase, Vec<Value>) {
        let mut m = crate::tests::manifest();
        m.treasury_id = "t".into();
        let mut phase = m.phases[0].clone();
        phase.id = "lifecycle".into();
        phase.scenario = Scenario::Lifecycle {
            refill_slots: 2,
            restart: Restart::SubmittedDeposit,
            rounds: (0..2)
                .map(|i| crate::manifest::RotationRound {
                    pool: "pool".into(),
                    expected_price_usdc: "0.01".into(),
                    depletion_cases: vec![format!("d{i}")],
                    service_cases: vec![format!("s{i}")],
                })
                .collect(),
        };
        let wallet = |id: &str, n: u64, role: &str| json!({"id":id,"address":format!("0x{n:040x}"),"balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"role":role,"target":"100","destination_recorded":role!="ALLOCATED"});
        let before = json!({"schema_version":2,"state_schema_version":23,"treasury_id":"t","pools":[{"id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":0,
            "addresses":[wallet("a",1,"ACTIVE"),wallet("b",2,"READY")],"reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":0,"wallet_id":"b","destination_ready":true}]}],"funding_jobs":[],"source_operations":[]});
        let state = json!({"schema_version":2,"state_schema_version":23,"treasury_id":"t","pools":[{"id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":0,
            "addresses":[wallet("a",1,"RETAINED"),wallet("b",2,"ACTIVE"),wallet("c",3,"ALLOCATED")],"reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":1,"wallet_id":"c","destination_ready":false}]}],
            "funding_jobs":[{"id":"j","pool_id":"p","pool_name":"pool","wallet_id":"c","recipient":format!("0x{:040x}",3),"target":"100","operation_id":"op","complete":false,"quoted":true,"source_status":"BROADCAST","credit_recorded":false,"provider_outcome":null,"timed_out":false}],
            "source_operations":[{"operation_id":"op","submission":"BROADCAST","attempts":1,"facts":{"txid":"tx","expiry_height":200,"amount_zatoshis":100,"fee_zatoshis":10,"deadline":5000},"prepared_record_sha256":"ab".repeat(32)}]});
        let binding = |session: &str| {
            json!({"version":1,"run":m.run_id,"session":session,"registry":"registry.sqlite",
            "pin_digest":"pins","config_sha256":"config","expires_at":1000})
        };
        let old = binding("old");
        let new = binding("new");
        let process = json!({"session":"old","pid":123,"success":true,"exit_code":0,"forced_kill":false,"valid_output":true,"reason":"lifecycle_restart"});
        let continuity = restart::continuity(
            &state,
            &state,
            &state,
            "p",
            "j",
            Checkpoint::SubmittedDeposit,
        )
        .unwrap();
        let event = |kind: &str, detail: Value| json!({"kind":kind,"detail":detail});
        let events = vec![
            event("application_session", old.clone()),
            event(
                "application_pool_observation",
                json!({"request":"q0","session":"old","pool":"p","pool_name":"pool","query_started_micros":1,"observed_micros":2,"state":before,"balances":{}}),
            ),
            event(
                "rotation_started",
                json!({"phase":"lifecycle","round":0,"request":"q0","estimate":{}}),
            ),
            event(
                "rotation_promotion",
                json!({"phase":"lifecycle","round":0,"before":before,"after":state,"replacement_job":"j","skipped":[]}),
            ),
            event(
                "restart_requested",
                json!({"phase":"lifecycle","round":0,"pool":"p","job":"j","checkpoint":"submitted_deposit","binding":old,"state":state}),
            ),
            event("child_finished", process.clone()),
            event(
                "restart_drained",
                json!({"phase":"lifecycle","round":0,"binding":old,"closed":{"session":"old","complete":true,"process":process},"state":state}),
            ),
            event("application_session", new.clone()),
            event(
                "restart_completed",
                json!({"phase":"lifecycle","round":0,"previous_binding":old,"binding":new,"state":state,"continuity":continuity}),
            ),
            event(
                "rotation_refill_ready",
                json!({"phase":"lifecycle","round":0,"job":"j","state":state}),
            ),
            event(
                "application_pool_observation",
                json!({"request":"q1","session":"new","pool":"p","pool_name":"pool","query_started_micros":3,"observed_micros":4,"state":state,"balances":{}}),
            ),
            event(
                "rotation_started",
                json!({"phase":"lifecycle","round":1,"request":"q1","estimate":{}}),
            ),
        ];
        (m, phase, events)
    }
    #[test]
    fn first_generation_needs_verified_reopening_before_next_observation() {
        let (m, phase, mut events) = fixture();
        events.truncate(10);
        let parsed = CurrentEvent::from_values(&events).unwrap();
        let reopened = assess(&parsed, &m, &phase).unwrap();
        assert!(reopened.reopened);
        assert_eq!(reopened.evidence.status, Status::Incomplete);
        let mut generations =
            crate::rotation_report::PassedRounds::from([((phase.id.clone(), 0), 17)]);
        crate::rotation_report::apply_restart(&mut generations, &phase, &reopened);
        assert_eq!(generations.len(), 1);
        events.remove(8);
        let parsed = CurrentEvent::from_values(&events).unwrap();
        let missing = assess(&parsed, &m, &phase).unwrap();
        crate::rotation_report::apply_restart(&mut generations, &phase, &missing);
        assert!(generations.is_empty());
    }
    #[test]
    fn positional_drained_records_cannot_prove_reopening() {
        let (m, phase, events) = fixture();
        assert!(assess(&CurrentEvent::from_values(&events).unwrap(), &m, &phase).unwrap().reopened);
        let state = &events[6]["detail"]["state"];
        let recipient = &state["funding_jobs"][0]["recipient"];
        for (pointer, tuple) in [
            (
                "",
                json!([
                    2,
                    23,
                    "t",
                    state["pools"],
                    state["funding_jobs"],
                    state["source_operations"],
                    []
                ]),
            ),
            (
                "/funding_jobs/0",
                json!([
                    "j",
                    "p",
                    "pool",
                    "c",
                    recipient,
                    "100",
                    "op",
                    true,
                    "BROADCAST",
                    false,
                    false,
                    null,
                    false
                ]),
            ),
            (
                "/source_operations/0",
                json!([
                    "op",
                    "BROADCAST",
                    1,
                    state["source_operations"][0]["facts"],
                    "ab".repeat(32)
                ]),
            ),
            (
                "/source_operations/0/facts",
                json!(["tx", 200, 100, 10, 5000]),
            ),
            (
                "/pools/0/reserve_claims/0",
                json!(["small", true, 1, "c", "100", "2000000", false, null]),
            ),
            (
                "/pools/0/addresses/2",
                json!([
                    "c",
                    recipient,
                    "ALLOCATED",
                    "100",
                    "0",
                    false,
                    null,
                    null,
                    null,
                    null,
                    null,
                    false,
                    null,
                    null,
                    null
                ]),
            ),
        ] {
            let mut wrong = events.clone();
            *wrong[6]["detail"]["state"].pointer_mut(pointer).unwrap() = tuple;
            assert!(report(&wrong, &m, &phase).is_err(), "{pointer}");
        }
    }

    #[test]
    fn authenticated_ordered_sessions_and_clean_drain_prove_restart_continuity() {
        let (m, phase, events) = fixture();
        assert_eq!(report(&events, &m, &phase).unwrap()["status"], "passed");
        for len in [0, 5, 8, 9, 10] {
            assert_eq!(
                report(&events[..len], &m, &phase).unwrap()["status"],
                "incomplete"
            );
        }
    }
    #[test]
    fn each_session_observes_the_pool_before_starting_and_promoting() {
        let (m, phase, mut ordered) = fixture();
        ordered.push(json!({"kind":"rotation_promotion","detail":{"phase":"lifecycle","round":1,"before":{},"after":{},"replacement_job":null,"skipped":[]}}));
        assert_eq!(report(&ordered, &m, &phase).unwrap()["status"], "passed");
        for at in [0, 1, 2, 10, 11] {
            let mut swapped = ordered.clone();
            swapped.swap(at, at + 1);
            assert!(
                report(&swapped, &m, &phase).is_err(),
                "accepted swap at {at}"
            );
        }
    }

    #[test]
    fn first_refill_readiness_follows_reopening_and_precedes_round_two() {
        let (m, phase, mut events) = fixture();
        let ready = events.remove(9);
        assert!(report(&events, &m, &phase).is_err());
        for index in [5, 8, 9, 10, 11] {
            let mut observed = events.clone();
            observed.insert(index, ready.clone());
            let result = report(&observed, &m, &phase);
            if index == 9 {
                assert_eq!(result.unwrap()["status"], "passed");
            } else {
                assert!(result.is_err(), "accepted readiness at {index}");
            }
        }
    }

    #[test]
    fn restart_can_first_observe_allocation_in_the_vacant_slot() {
        let (m, phase, mut events) = fixture();
        let promotion = &mut events[3]["detail"];
        promotion["replacement_job"] = Value::Null;
        let vacant = &mut promotion["after"];
        vacant["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .pop();
        vacant["pools"][0]["reserve_claims"][0]["wallet_id"] = Value::Null;
        vacant["funding_jobs"] = json!([]);
        vacant["source_operations"] = json!([]);
        let vacant = vacant.clone();
        assert_eq!(report(&events, &m, &phase).unwrap()["status"], "passed");
        let mut wrong = events.clone();
        for i in [4, 6, 8] {
            wrong[i]["detail"]["state"]["pools"][0]["reserve_claims"][0]["generation"] = json!(2);
        }
        assert!(report(&wrong, &m, &phase).is_err());
        let mut missing = events.clone();
        missing[4]["detail"]["state"] = vacant;
        assert_eq!(
            report(&missing, &m, &phase).unwrap()["status"],
            "incomplete"
        );

        // A consistent restart transcript can still disagree with the
        // replacement observed during paid service.
        let state = events[4]["detail"]["state"].clone();
        events.insert(
            4,
            json!({"kind":"application_payment","detail":{
                "case":"s0",
                "session":"session_1",
                "attempt_id":"attempt_1",
                "amount":"1",
                "address":"0x2",
                "pool":"auto_v1_managed",
                "pool_name":"managed",
                "wallet":"w2",
                "generation":2,
                "requirements_hash":"req",
                "stage":"signed",
                "admission_evidence_version":1,
                "admitted_micros":1,
                "ownership_evidence_version":1,
                "payer_role":"active",
                "reserve_slot":null,
                "claim_generation":null,
                "balance_evidence":{},
                "lifecycle":state
            }}),
        );
        assert_eq!(report(&events, &m, &phase).unwrap()["status"], "passed");
        events[4]["detail"]["lifecycle"]["funding_jobs"][0]["operation_id"] = json!("other");
        assert!(report(&events, &m, &phase).is_err());
    }

    #[test]
    fn restart_rejects_extended_authority_forced_exit_mixed_baselines_and_extra_submissions() {
        let (m, phase, events) = fixture();
        for (index, pointer, value) in [
            (8, "/detail/binding/expires_at", json!(1001)),
            (8, "/detail/binding/session", json!("old")),
            (8, "/detail/binding/pin_digest", json!("changed")),
            (5, "/detail/forced_kill", json!(true)),
            (5, "/detail/valid_output", json!(false)),
            (10, "/detail/session", json!("old")),
            (6, "/detail/state/funding_jobs/0/source_status", Value::Null),
            (
                8,
                "/detail/state/funding_jobs/0/source_status",
                json!("PREPARING"),
            ),
            (8, "/detail/state/source_operations/0/attempts", json!(2)),
            (
                8,
                "/detail/state/funding_jobs/0/operation_id",
                json!("different"),
            ),
            (4, "/detail/checkpoint", json!("queued_refill")),
            (4, "/detail/pool", json!("other")),
        ] {
            let mut wrong = events.clone();
            *wrong[index].pointer_mut(pointer).unwrap() = value;
            assert!(report(&wrong, &m, &phase).is_err(), "{pointer}");
        }
        let mut wrong = events.clone();
        wrong.swap(5, 7);
        assert!(report(&wrong, &m, &phase).is_err());
        let mut wrong = events.clone();
        wrong.push(events[8].clone());
        assert!(report(&wrong, &m, &phase).is_err());
        let mut wrong = events.clone();
        wrong.remove(7);
        assert!(report(&wrong, &m, &phase).is_err());
    }
}
