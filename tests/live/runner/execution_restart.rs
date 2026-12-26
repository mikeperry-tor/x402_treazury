//! Graceful application-only restart at an observed funding checkpoint. Tor is
//! owned by the outer run and is never stopped, restarted or signalled here.
use super::*;
use crate::manifest::{Phase, Restart};
use crate::lifecycle::restart::{self, Checkpoint};

pub(super) struct Wait<'a> {
    pub clients: &'a BTreeMap<String, mcp::Client>,
    pub snapshot: &'a Value,
    pub deadline: Instant,
    pub stop: &'a CancellationToken,
}
enum CheckpointState<'a> {
    Observed,
    Pending,
    Missed(&'a Value),
}

fn evaluate_checkpoint<'a>(
    snapshot: &'a Value,
    pool: &str,
    job: &str,
    checkpoint: Checkpoint,
) -> Result<CheckpointState<'a>> {
    if restart::observed(snapshot, pool, job, checkpoint)? {
        return Ok(CheckpointState::Observed);
    }
    let funding = snapshot["funding_jobs"]
        .as_array()
        .context("restart jobs missing")?
        .iter()
        .find(|j| j["id"] == job)
        .context("restart replacement disappeared")?;
    if restart::missed(funding, checkpoint) {
        return Ok(CheckpointState::Missed(funding));
    }
    Ok(CheckpointState::Pending)
}

pub(super) async fn perform(
    registry: &Registry,
    m: &Manifest,
    phase: &Phase,
    controller: &rotation::Controller,
    application: &mut session::Application<'_>,
    wait: Wait<'_>,
) -> Result<()> {
    #[cfg(test)]
    if super::orchestration_tests::active() {
        return super::orchestration_tests::restart(registry, m, application, wait).await;
    }
    let Scenario::Lifecycle { restart, .. } = phase.scenario else {
        anyhow::bail!("restart requires lifecycle scenario")
    };
    let checkpoint = match restart {
        Restart::QueuedRefill => Checkpoint::QueuedRefill,
        Restart::SubmittedDeposit => Checkpoint::SubmittedDeposit,
    };
    let (state, pool, job_id) = controller
        .restart_target(application.running()?, wait.deadline, wait.stop)
        .await?;
    let job = job_id.as_str();
    let mut progress = Instant::now() - Duration::from_secs(15);
    let observed = loop {
        let snapshot = rotation::snapshot(state,&m.treasury_id).await?;
        check_observation(application.running()?, wait.deadline, wait.stop)?;
        match evaluate_checkpoint(&snapshot, pool, job, checkpoint)? {
            CheckpointState::Observed => break snapshot,
            CheckpointState::Missed(funding) => {
                registry.event(&m.run_id, "restart_checkpoint_unobserved",
                    &json!({"phase":phase.id,"round":0,"job":job,"checkpoint":restart,"complete":funding["complete"],"quoted":funding["quoted"],"timed_out":funding["timed_out"],"source_status":funding["source_status"],"credit_recorded":funding["credit_recorded"],"provider_outcome":funding["provider_outcome"]}), now()?)?;
                return Err(incomplete(
                    "restart checkpoint was not observed before funding advanced; no forced restart or additional paid calls",
                ));
            }
            CheckpointState::Pending => {}
        }
        if progress.elapsed() >= Duration::from_secs(15) {
            diagnostic!(
                "qualification phase {} awaiting {:?} restart checkpoint; no extra paid calls or funding delays",
                phase.id, restart
            );
            progress = Instant::now();
        }
        rotation::tick(application.running()?, wait.deadline, wait.stop).await?;
    };
    let previous = serde_json::to_value(&application.current.binding)?;
    record_observation(
        registry, &m.run_id,
        "restart_requested",
        &json!({"phase":phase.id,"round":0,
        "pool":pool,"job":job,"checkpoint":restart,"binding":previous,"state":observed}),
        application.running()?, wait.deadline, wait.stop,
    )?;
    diagnostic!(
        "qualification phase {} restarting application deliberately: draining for transaction safety; the owned Tor instance remains running",
        phase.id
    );
    let config = application.config();
    let closed = application
        .close(registry, m, &config, "lifecycle_restart")
        .await?;
    ensure!(
        closed["complete"] == true,
        "restart stopped after incomplete application cleanup"
    );
    let drained = rotation::snapshot(state,&m.treasury_id).await?;
    restart::continuity(&observed, &drained, &drained, pool, job, checkpoint)?;
    registry.event(
        &m.run_id,
        "restart_drained",
        &json!({"phase":phase.id,"round":0,
        "binding":previous,"closed":closed,"state":drained}),
        now()?,
    )?;
    if wait.stop.is_cancelled() || Instant::now() >= wait.deadline {
        return Err(incomplete(
            "restart cancelled or deadline reached after safe drain; no new application started",
        ));
    }
    application.reopen(registry, m,(wait.stop,wait.deadline))?;
    ready(
        wait.clients,
        wait.snapshot,
        application.running()?,
        m.limits.result_bytes,
        wait.deadline,
        wait.stop,
    )
    .await?;
    let reopened = rotation::snapshot(state,&m.treasury_id).await?;
    let continuity = restart::continuity(&observed, &drained, &reopened, pool, job, checkpoint)?;
    record_observation(registry, &m.run_id, "restart_completed", &json!({"phase":phase.id,"round":0,
        "previous_binding":previous,"binding":application.current.binding,"state":reopened,"continuity":continuity}),
        application.running()?, wait.deadline, wait.stop)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_snapshot_errors_instead_of_recording_missed_checkpoint() {
        let valid = json!({
            "schema_version": 2,
            "treasury_id": "t","state_schema_version":23,
            "pools": [{
                "id": "p",
                "name": "pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,
                "generation": 1,
                "reserve_claims": [{
                    "slot": "small","target_atomic":"100","maximum_output_atomic":"2000000",
                    "generation": 1,
                    "wallet_id": "replacement",
                    "enabled": true,
                    "destination_ready": false
                }],
                "addresses": [
                    {"id": "active", "address": "0x01", "role": "ACTIVE", "target": "2000000","balance_estimate_atomic":"0","low_balance":false,"destination_recorded":false,"destination_disputed":null},
                    {"id": "replacement", "address": "0x02", "role": "ALLOCATED", "target": "2000000","balance_estimate_atomic":"0","low_balance":false,"destination_recorded":false,"destination_disputed":null}
                ]
            }],
            "funding_jobs": [{
                "id": "j",
                "pool_id": "p","pool_name":"pool",
                "wallet_id": "replacement",
                "recipient": "0x02",
                "operation_id": "op",
                "complete": false,
                "quoted": false,
                "source_status": null,
                "credit_recorded": false,
                "provider_outcome": null,
                "timed_out": false,
                "target": "2000000"
            }],
            "source_operations": []
        });
        assert!(matches!(
            evaluate_checkpoint(&valid, "p", "j", Checkpoint::QueuedRefill).unwrap(),
            CheckpointState::Observed
        ));
        assert!(matches!(
            evaluate_checkpoint(&valid, "p", "j", Checkpoint::SubmittedDeposit).unwrap(),
            CheckpointState::Pending
        ));
        let mut quoted = valid.clone();
        quoted["funding_jobs"][0]["quoted"] = json!(true);
        assert!(matches!(
            evaluate_checkpoint(&quoted, "p", "j", Checkpoint::QueuedRefill).unwrap(),
            CheckpointState::Missed(_)
        ));
        for (field, value) in [
            ("timed_out", json!(true)),
            ("provider_outcome", json!("FAILED")),
            ("provider_outcome", json!("REFUNDED")),
            ("provider_outcome", json!("INCOMPLETE_DEPOSIT")),
        ] {
            let mut degraded = valid.clone();
            degraded["funding_jobs"][0][field] = value;
            assert!(
                matches!(
                    evaluate_checkpoint(&degraded, "p", "j", Checkpoint::SubmittedDeposit).unwrap(),
                    CheckpointState::Missed(_)
                ),
                "{field}"
            );
        }
        for attempts in [0, 1] {
            let mut expired = valid.clone();
            expired["funding_jobs"][0]["source_status"] = json!("EXPIRED");
            expired["source_operations"] = json!([{
                "operation_id": "op",
                "submission": "EXPIRED",
                "attempts": attempts,
                "facts": {"txid": "tx", "expiry_height": 200, "amount_zatoshis": 100, "fee_zatoshis": 10, "deadline": 5000},
                "prepared_record_sha256": "ab".repeat(32)
            }]);
            assert!(matches!(
                evaluate_checkpoint(&expired, "p", "j", Checkpoint::SubmittedDeposit).unwrap(),
                CheckpointState::Missed(_)
            ));
        }
        for field in ["source_status", "provider_outcome"] {
            let mut invalid = valid.clone();
            invalid["funding_jobs"][0][field] = json!("UNRECOGNIZED");
            assert!(evaluate_checkpoint(&invalid, "p", "j", Checkpoint::SubmittedDeposit).is_err(), "{field}");
        }
        let mut missing_timeout = valid.clone();
        missing_timeout["funding_jobs"][0]
            .as_object_mut()
            .unwrap()
            .remove("timed_out");
        assert!(evaluate_checkpoint(&missing_timeout, "p", "j", Checkpoint::QueuedRefill).is_err());
        let mut wrong_pool = quoted;
        wrong_pool["funding_jobs"][0]["pool_id"] = json!("other");
        assert!(evaluate_checkpoint(&wrong_pool, "p", "j", Checkpoint::QueuedRefill).is_err());
    }
}
