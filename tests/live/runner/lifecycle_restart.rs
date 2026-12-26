//! Durable checkpoint/identity checks. These do not prove that a process restarted.
//! The supervisor must separately authenticate sessions and successful drained exit.
use super::{CurrentJob, index, lifecycle_job_status, parse_job, snapshot};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use x402_treazury::{
    qualification::state::{LifecycleJob, LifecycleSnapshot, SourceOperation},
    rotation::store::{PoolStatus, ReserveClaimStatus},
};

#[derive(Clone, Copy, Debug)]
pub enum Checkpoint {
    QueuedRefill,
    SubmittedDeposit,
}
fn is_missed(status: &CurrentJob, checkpoint: Checkpoint) -> bool {
    status.complete
        || status.timed_out
        || status.credit_recorded
        || status.provider_outcome.is_some()
        || status.source_status.as_deref() == Some("EXPIRED")
        || (matches!(checkpoint, Checkpoint::QueuedRefill)
            && (status.quoted || status.source_status.is_some()))
}
pub fn missed(funding: &Value, checkpoint: Checkpoint) -> bool {
    parse_job(funding).map_or(true, |status| is_missed(&status, checkpoint))
}

struct Selected<'a> {
    state: &'a LifecycleSnapshot,
    pool: &'a PoolStatus,
    job: &'a LifecycleJob,
    status: CurrentJob,
    claim: &'a ReserveClaimStatus,
    source: Option<&'a SourceOperation>,
    submissions: u64,
}

fn selected<'a>(state: &'a LifecycleSnapshot, pool: &str, job: &str) -> Result<Selected<'a>> {
    let pool = *index(&state.pools, |p| &p.id)?
        .get(pool)
        .context("restart pool missing")?;
    let job = *index(&state.funding_jobs, |j| &j.id)?
        .get(job)
        .context("restart funding job missing")?;
    ensure!(
        job.pool_id == pool.id,
        "restart job belongs to another pool"
    );
    let status = lifecycle_job_status(job)?;
    let wallets = index(&pool.addresses, |w| &w.id)?;
    let wallet = wallets
        .get(job.wallet_id.as_str())
        .context("restart funding wallet missing")?;
    ensure!(
        wallet.address == job.recipient && wallet.target == job.target,
        "restart funding wallet binding differs"
    );
    ensure!(
        (wallet.role == "READY" && wallet.destination_recorded) || wallet.role == "ALLOCATED",
        "restart destination readiness differs"
    );
    let claims = super::claims(pool)?;
    let mut matching = claims
        .values()
        .filter(|c| c.wallet_id.as_deref() == Some(&wallet.id));
    let claim = *matching
        .next()
        .context("restart replacement claim missing")?;
    ensure!(
        matching.next().is_none()
            && claim.enabled
            && (wallet.role != "READY" || claim.destination_ready),
        "restart claim not ready"
    );
    ensure!(!job.operation_id.is_empty(), "restart operation ID missing");
    let ops = index(&state.source_operations, |o| &o.operation_id)?;
    let source = ops.get(job.operation_id.as_str()).copied();
    // Preparation precedes the creation of a treasury operation. Once
    // present, both projections describe the same submission in this read.
    ensure!(
        job.source_status.as_deref().filter(|s| *s != "PREPARING")
            == source.map(|op| op.submission.as_str()),
        "restart job and source operation disagree"
    );
    ensure!(
        !job.complete || source.is_some_and(|o| o.submission == "CONFIRMED"),
        "restart completed refill lacks source confirmation"
    );
    let submissions = attempts(source)?;
    Ok(Selected {
        status,
        state,
        pool,
        job,
        claim,
        source,
        submissions,
    })
}
fn attempts(source: Option<&SourceOperation>) -> Result<u64> {
    let Some(op) = source else { return Ok(0) };
    ensure!(
        matches!(
            (op.submission.as_str(), op.attempts),
            ("PREPARED", 0)
                | ("EXPIRED", 0 | 1)
                | (
                    "BROADCAST_REQUESTED" | "BROADCAST" | "UNKNOWN" | "CONFIRMED",
                    1
                )
        ),
        "restart source submission state/count disagree"
    );
    Ok(op.attempts.try_into()?)
}

fn reached(s: &Selected<'_>, checkpoint: Checkpoint) -> bool {
    if is_missed(&s.status, checkpoint) {
        return false;
    }
    match checkpoint {
        Checkpoint::QueuedRefill => true,
        Checkpoint::SubmittedDeposit => matches!(
            s.status.source_status.as_deref(),
            Some("BROADCAST" | "CONFIRMED")
        ),
    }
}
pub fn observed(state: &Value, pool: &str, job: &str, checkpoint: Checkpoint) -> Result<bool> {
    Ok(reached(
        &selected(&snapshot(state)?, pool, job)?,
        checkpoint,
    ))
}
fn bindings<'a>(
    s: &Selected<'a>,
) -> std::collections::BTreeMap<&'a str, (&'a str, &'a str, &'a str)> {
    s.state
        .funding_jobs
        .iter()
        .filter(|j| j.pool_id == s.pool.id)
        .map(|j| {
            (
                j.id.as_str(),
                (
                    j.wallet_id.as_str(),
                    j.recipient.as_str(),
                    j.operation_id.as_str(),
                ),
            )
        })
        .collect()
}
fn unchanged(old: &Selected<'_>, new: &Selected<'_>) -> Result<()> {
    ensure!(
        old.state.treasury_id == new.state.treasury_id,
        "restart treasury changed"
    );
    ensure!(
        old.claim.slot == new.claim.slot
            && old.claim.generation == new.claim.generation
            && old.claim.wallet_id == new.claim.wallet_id,
        "restart changed the replacement reserve claim"
    );
    ensure!(
        bindings(old) == bindings(new) && !old.job.recipient.is_empty(),
        "restart changed the pool's funding jobs"
    );
    ensure!(
        old.pool.name == new.pool.name && old.pool.generation == new.pool.generation,
        "restart pool identity/generation changed"
    );
    check_wallets(old, new)?;
    ensure!(
        old.source.is_none() || new.source.is_some(),
        "restart lost prepared source operation"
    );
    ensure!(
        new.submissions >= old.submissions,
        "restart submission count regressed"
    );
    for op in [old.source, new.source].into_iter().flatten() {
        ensure!(
            op.submission != "EXPIRED",
            "restart source operation expired"
        );
        ensure!(
            op.prepared_record_sha256.len() == 64
                && op
                    .prepared_record_sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit()),
            "restart prepared record digest missing or malformed"
        );
    }
    if let (Some(before), Some(after)) = (old.source, new.source) {
        ensure!(
            before.facts == after.facts
                && before.prepared_record_sha256 == after.prepared_record_sha256,
            "restart changed prepared transaction identity"
        );
        ensure!(
            before.submission != "CONFIRMED" || after.submission == "CONFIRMED",
            "restart lost source confirmation"
        );
    }
    Ok(())
}
fn check_wallets(before: &Selected<'_>, after: &Selected<'_>) -> Result<()> {
    let wallets = index(&after.pool.addresses, |w| &w.id)?;
    ensure!(
        wallets.len() == before.pool.addresses.len(),
        "restart allocated or removed wallets"
    );
    for old in &before.pool.addresses {
        let new = wallets
            .get(old.id.as_str())
            .context("restart lost a wallet")?;
        ensure!(
            old.address == new.address,
            "restart changed a wallet address"
        );
        if old.id != before.job.wallet_id {
            ensure!(
                old.role == new.role && old.target == new.target,
                "restart changed an existing wallet role/target"
            );
            continue;
        }
        let a = old.target.parse::<alloy_primitives::U256>()?;
        let b = new.target.parse::<alloy_primitives::U256>()?;
        ensure!(
            a > alloy_primitives::U256::ZERO && b >= a,
            "restart decreased the replacement funding target"
        );
        ensure!(
            before.source.is_none() || a == b,
            "restart changed an already prepared funding target"
        );
        ensure!(
            (old.role == "READY" || before.status.is_pending())
                && (new.role == "READY" || after.status.is_pending()),
            "restart destination readiness differs"
        );
        ensure!(
            old.role == new.role || (old.role == "ALLOCATED" && new.role == "READY"),
            "restart regressed replacement readiness"
        );
    }
    Ok(())
}
pub fn continuity(
    observed_state: &Value,
    drained: &Value,
    reopened: &Value,
    pool: &str,
    job: &str,
    checkpoint: Checkpoint,
) -> Result<Value> {
    let states = [
        snapshot(observed_state)?,
        snapshot(drained)?,
        snapshot(reopened)?,
    ];
    let first = selected(&states[0], pool, job)?;
    ensure!(
        reached(&first, checkpoint),
        "restart checkpoint not observed"
    );
    let closed = selected(&states[1], pool, job)?;
    let last = selected(&states[2], pool, job)?;
    unchanged(&first, &closed)?;
    unchanged(&closed, &last)?;
    Ok(
        json!({"pool":pool,"job":job,"operation_id":last.job.operation_id,
        "checkpoint":match checkpoint {Checkpoint::QueuedRefill=>"queued_refill",Checkpoint::SubmittedDeposit=>"submitted_deposit"},
        "submission_attempts":last.submissions,
        "scope":"durable funding continuity only; process/session restart evidence is required separately"}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    fn queued() -> Value {
        json!({"schema_version":2,"state_schema_version":23,"treasury_id":"t","pools":[{"id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":1,"reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","generation":1,"wallet_id":"replacement","enabled":true,"destination_ready":false}],"addresses":[
            {"id":"active","address":"0x01","balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"destination_recorded":false,"role":"ACTIVE","target":"2000000"},
            {"id":"replacement","address":"0x02","balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"destination_recorded":false,"role":"ALLOCATED","target":"2000000"}
        ]}],"funding_jobs":[{"id":"j","pool_id":"p","pool_name":"pool","wallet_id":"replacement","recipient":"0x02",
            "operation_id":"op","complete":false,"quoted":false,"source_status":null,"credit_recorded":false,"provider_outcome":null,"timed_out":false,"target":"2000000"}],"source_operations":[]})
    }
    fn submitted() -> Value {
        let mut state = queued();
        state["funding_jobs"][0]["source_status"] = json!("BROADCAST");
        state["funding_jobs"][0]["quoted"] = json!(true);
        state["source_operations"] = json!([{"operation_id":"op","submission":"BROADCAST","attempts":1,"facts":{"txid":"tx","expiry_height":200,"amount_zatoshis":100,"fee_zatoshis":10,"deadline":5000},"prepared_record_sha256":"ab".repeat(32)}]);
        state
    }
    fn ready() -> Value {
        let mut state = submitted();
        state["funding_jobs"][0]["complete"] = json!(true);
        state["funding_jobs"][0]["credit_recorded"] = json!(true);
        state["funding_jobs"][0]["source_status"] = json!("CONFIRMED");
        state["pools"][0]["addresses"][1]["role"] = json!("READY");
        state["pools"][0]["addresses"][1]["destination_recorded"] = json!(true);
        state["pools"][0]["reserve_claims"][0]["destination_ready"] = json!(true);
        state["source_operations"][0]["submission"] = json!("CONFIRMED");
        state
    }
    #[test]
    fn requires_exact_observed_checkpoint_not_an_inferred_past_transition() {
        assert!(observed(&queued(), "p", "j", Checkpoint::QueuedRefill).unwrap());
        assert!(observed(&submitted(), "p", "j", Checkpoint::SubmittedDeposit).unwrap());
        for checkpoint in [Checkpoint::QueuedRefill, Checkpoint::SubmittedDeposit] {
            assert!(!observed(&ready(), "p", "j", checkpoint).unwrap());
            assert!(continuity(&ready(), &ready(), &ready(), "p", "j", checkpoint).is_err());
        }
        for (field, value, degraded) in [
            ("provider_outcome", json!("SUCCESS"), false),
            ("provider_outcome", json!("FAILED"), true),
            ("provider_outcome", json!("REFUNDED"), true),
            ("provider_outcome", json!("INCOMPLETE_DEPOSIT"), true),
            ("credit_recorded", json!(true), false),
            ("timed_out", json!(true), true),
        ] {
            let mut advanced = queued();
            advanced["funding_jobs"][0][field] = value;
            assert!(!observed(&advanced, "p", "j", Checkpoint::QueuedRefill).unwrap());
            if degraded {
                assert!(
                    continuity(
                        &queued(),
                        &advanced,
                        &advanced,
                        "p",
                        "j",
                        Checkpoint::QueuedRefill
                    )
                    .is_err(),
                    "{field}"
                );
            }
        }
        for attempts in [0, 1] {
            let mut expired = submitted();
            expired["funding_jobs"][0]["source_status"] = json!("EXPIRED");
            expired["source_operations"][0]["submission"] = json!("EXPIRED");
            expired["source_operations"][0]["attempts"] = json!(attempts);
            assert!(!observed(&expired, "p", "j", Checkpoint::SubmittedDeposit).unwrap());
            assert!(
                continuity(
                    &submitted(),
                    &expired,
                    &expired,
                    "p",
                    "j",
                    Checkpoint::SubmittedDeposit
                )
                .is_err()
            );
            let mut ready_expired = expired;
            ready_expired["pools"][0]["addresses"][1]["role"] = json!("READY");
            ready_expired["pools"][0]["addresses"][1]["destination_recorded"] = json!(true);
            ready_expired["pools"][0]["reserve_claims"][0]["destination_ready"] = json!(true);
            assert!(
                continuity(
                    &submitted(),
                    &ready_expired,
                    &ready_expired,
                    "p",
                    "j",
                    Checkpoint::SubmittedDeposit
                )
                .is_err()
            );
        }
        let mut unsupported = queued();
        unsupported["schema_version"] = Value::Null;
        assert!(observed(&unsupported, "p", "j", Checkpoint::QueuedRefill).is_err());
        for pointer in [
            "/pools/0/addresses/1/destination_recorded",
            "/pools/0/reserve_claims/0/enabled",
            "/pools/0/reserve_claims/0/destination_ready",
        ] {
            let mut invalid = ready();
            *invalid.pointer_mut(pointer).unwrap() = json!(false);
            assert!(
                observed(&invalid, "p", "j", Checkpoint::SubmittedDeposit).is_err(),
                "{pointer}"
            );
        }
        for (field, value) in [("slot", json!("unknown")), ("generation", Value::Null)] {
            let mut invalid = queued();
            invalid["pools"][0]["reserve_claims"][0][field] = value;
            assert!(
                observed(&invalid, "p", "j", Checkpoint::QueuedRefill).is_err(),
                "{field}"
            );
        }
        let mut missing = ready();
        missing["pools"][0]["reserve_claims"] = json!([]);
        assert!(observed(&missing, "p", "j", Checkpoint::SubmittedDeposit).is_err());
        for status in ["UNKNOWN", "BROADCAST_REQUESTED"] {
            let mut ambiguous = submitted();
            ambiguous["source_operations"][0]["submission"] = json!(status);
            assert!(observed(&ambiguous, "p", "j", Checkpoint::SubmittedDeposit).is_err());
            ambiguous["funding_jobs"][0]["source_status"] = json!(status);
            assert!(!observed(&ambiguous, "p", "j", Checkpoint::SubmittedDeposit).unwrap());
        }
    }
    #[test]
    fn each_restart_snapshot_binds_the_job_to_its_own_source() {
        let checkpoint = Checkpoint::SubmittedDeposit;
        let valid = submitted();
        for status in [Value::Null, json!("PREPARING"), json!("CONFIRMED")] {
            let mut conflict = valid.clone();
            conflict["funding_jobs"][0]["source_status"] = status;
            assert!(continuity(&valid, &conflict, &valid, "p", "j", checkpoint).is_err());
            assert!(continuity(&valid, &valid, &conflict, "p", "j", checkpoint).is_err());
            assert!(observed(&conflict, "p", "j", checkpoint).is_err());
        }
        let mut preparing = queued();
        preparing["funding_jobs"][0]["source_status"] = json!("PREPARING");
        preparing["funding_jobs"][0]["quoted"] = json!(true);
        continuity(
            &queued(),
            &preparing,
            &valid,
            "p",
            "j",
            Checkpoint::QueuedRefill,
        )
        .unwrap();
    }

    #[test]
    fn restart_requires_current_fields_even_after_credit() {
        for field in [
            "complete",
            "timed_out",
            "quoted",
            "credit_recorded",
            "source_status",
            "provider_outcome",
        ] {
            let mut drained = ready();
            let job = &mut drained["funding_jobs"][0];
            job.as_object_mut().unwrap().remove(field);
            job["phase"] = json!("COMPLETE");
            assert!(
                continuity(
                    &submitted(),
                    &drained,
                    &drained,
                    "p",
                    "j",
                    Checkpoint::SubmittedDeposit
                )
                .is_err(),
                "{field}"
            );
            let mut pending = queued();
            let job = &mut pending["funding_jobs"][0];
            job.as_object_mut().unwrap().remove(field);
            assert!(missed(job, Checkpoint::QueuedRefill));
            assert!(parse_job(job).is_err());
        }
    }

    #[test]
    fn graceful_drain_may_advance_but_preserves_one_operation_and_submission() {
        let proof = continuity(
            &queued(),
            &submitted(),
            &ready(),
            "p",
            "j",
            Checkpoint::QueuedRefill,
        )
        .unwrap();
        assert_eq!(proof["submission_attempts"], 1);
        assert_eq!(proof["operation_id"], "op");
        continuity(
            &submitted(),
            &ready(),
            &ready(),
            "p",
            "j",
            Checkpoint::SubmittedDeposit,
        )
        .unwrap();
        // This proof binds the selected replacement; it does not freeze other
        // reserve settings. Destination readiness may advance during the drain.
        let mut observed = queued();
        observed["pools"][0]["reserve_claims"].as_array_mut().unwrap().push(
            json!({"slot":"large","target_atomic":"100","maximum_output_atomic":"2000000","generation":0,"wallet_id":null,"enabled":false,"destination_ready":false})
        );
        let mut progressed = ready();
        progressed["pools"][0]["reserve_claims"].as_array_mut().unwrap().push(
            json!({"slot":"large","target_atomic":"100","maximum_output_atomic":"2000000","generation":0,"wallet_id":null,"enabled":true,"destination_ready":false})
        );
        continuity(
            &observed,
            &progressed,
            &progressed,
            "p",
            "j",
            Checkpoint::QueuedRefill,
        )
        .unwrap();
        // An unsigned bridge minimum can increase before preparation.
        let mut larger = ready();
        larger["funding_jobs"][0]["target"] = json!("2100000");
        larger["pools"][0]["addresses"][1]["target"] = json!("2100000");
        continuity(
            &queued(),
            &larger,
            &larger,
            "p",
            "j",
            Checkpoint::QueuedRefill,
        )
        .unwrap();
        assert!(
            continuity(
                &queued(),
                &submitted(),
                &larger,
                "p",
                "j",
                Checkpoint::QueuedRefill
            )
            .is_err()
        );
    }
    #[test]
    fn newly_prepared_and_historical_records_require_identity_evidence() {
        for field in ["facts", "prepared_record_sha256"] {
            let mut missing = submitted();
            missing["source_operations"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(
                continuity(
                    &queued(),
                    &queued(),
                    &missing,
                    "p",
                    "j",
                    Checkpoint::QueuedRefill
                )
                .is_err()
            );
            assert!(
                continuity(
                    &missing,
                    &missing,
                    &missing,
                    "p",
                    "j",
                    Checkpoint::SubmittedDeposit
                )
                .is_err()
            );
            assert!(
                continuity(
                    &submitted(),
                    &missing,
                    &submitted(),
                    "p",
                    "j",
                    Checkpoint::SubmittedDeposit
                )
                .is_err()
            );
        }
    }
    #[test]
    fn rejects_rebinding_duplicate_submission_and_state_loss() {
        for (pointer, value) in [
            ("/treasury_id", json!("another")),
            ("/pools/0/generation", json!(2)),
            ("/pools/0/reserve_claims/0/generation", json!(2)),
            ("/pools/0/reserve_claims/0/slot", json!("large")),
            ("/pools/0/addresses/0/role", json!("RETIRED")),
            ("/pools/0/addresses/0/address", json!("changed")),
            ("/funding_jobs/0/operation_id", json!("new_operation")),
            ("/funding_jobs/0/recipient", json!("another")),
            ("/source_operations/0/facts/txid", json!("replacement")),
            ("/source_operations/0/facts/deadline", json!(6000)),
            ("/source_operations/0/facts/fee_zatoshis", json!(0)),
            ("/source_operations/0/facts", Value::Null),
            (
                "/source_operations/0/prepared_record_sha256",
                json!("cd".repeat(32)),
            ),
            ("/source_operations/0/prepared_record_sha256", Value::Null),
            ("/source_operations/0/attempts", json!(2)),
            ("/source_operations/0/attempts", json!(0)),
            ("/source_operations", json!([])),
        ] {
            let mut changed = submitted();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(
                continuity(
                    &submitted(),
                    &submitted(),
                    &changed,
                    "p",
                    "j",
                    Checkpoint::SubmittedDeposit
                )
                .is_err(),
                "{pointer}"
            );
        }
        let mut unknown = submitted();
        unknown["source_operations"][0]["facts"]["other"] = json!(1);
        assert!(
            continuity(
                &submitted(),
                &submitted(),
                &unknown,
                "p",
                "j",
                Checkpoint::SubmittedDeposit
            )
            .is_err()
        );
        let mut duplicate = submitted();
        let operation = duplicate["source_operations"][0].clone();
        duplicate["source_operations"]
            .as_array_mut()
            .unwrap()
            .push(operation);
        assert!(observed(&duplicate, "p", "j", Checkpoint::SubmittedDeposit).is_err());
        let mut extra = submitted();
        let mut job = extra["funding_jobs"][0].clone();
        job["id"] = json!("extra_job");
        job["operation_id"] = json!("extra_operation");
        extra["funding_jobs"].as_array_mut().unwrap().push(job);
        assert!(
            continuity(
                &submitted(),
                &submitted(),
                &extra,
                "p",
                "j",
                Checkpoint::SubmittedDeposit
            )
            .is_err()
        );
        let mut lower = submitted();
        lower["funding_jobs"][0]["target"] = json!("1999999");
        lower["pools"][0]["addresses"][1]["target"] = json!("1999999");
        assert!(
            continuity(
                &queued(),
                &lower,
                &lower,
                "p",
                "j",
                Checkpoint::QueuedRefill
            )
            .is_err()
        );
        assert!(
            continuity(
                &submitted(),
                &ready(),
                &submitted(),
                "p",
                "j",
                Checkpoint::SubmittedDeposit
            )
            .is_err()
        );
    }
}
