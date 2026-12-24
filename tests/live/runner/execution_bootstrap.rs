//! Wait for production bootstrap; never promotes, allocates or changes balances.
use super::*;
pub(super) fn ready(snapshot: &Value, pools: &[String]) -> Result<bool> {
    ensure!(
        snapshot["treasury_status"]["schema_version"] == 6,
        "unsupported bootstrap status version"
    );
    let actual = snapshot["treasury_status"]["pools"]
        .as_array()
        .context("bootstrap pool snapshot missing")?;
    Ok(pools.iter().all(|name| {
        actual.iter().any(|p| {
            p["name"] == *name
                && p["enabled"] == true
                && p["inventory_ready"] == true
                && p["serving_ready"] == true
        })
    }))
}

pub(super) async fn wait(
    registry: &mut Registry,
    manifest: &Manifest,
    state: &Path,
    child: &mut Process,
    deadline: Instant,
    stop: &CancellationToken,
) -> Result<()> {
    eprintln!(
        "qualification waiting for verified serving and configured reserve inventory; no API calls dispatched yet"
    );
    registry.event(
        &manifest.run_id,
        "bootstrap_wait_started",
        &json!({"pools":manifest.start.pools}),
        now()?,
    )?;
    let mut ticks = tokio::time::interval(Duration::from_secs(1));
    let mut progress = Instant::now();
    let mut funding_reason = "funding or destination confirmation has not completed";
    loop {
        ensure!(
            !child.exited()? && !child.fault.is_cancelled(),
            "application failed during bootstrap"
        );
        tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("bootstrap cancelled; accepted funding work remains durable"),
            _ = tokio::time::sleep_until(deadline) => anyhow::bail!("bootstrap deadline reached: {funding_reason}; inspect funding warnings/status; no API calls dispatched"),
            _ = ticks.tick() => {},
        }
        let state = state.to_owned();
        let treasury = manifest.treasury_id.clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            x402_treazury::rotation::store::qualification_state(
                &state,
                x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&treasury),
            )
        })
        .await??;
        let snapshot = serde_json::to_value(snapshot)?;
        funding_reason = if snapshot["treasury_status"]["funding_jobs"]
            .as_array()
            .is_some_and(|jobs| {
                jobs.iter().any(|job| {
                    job["last_error"].as_str().is_some_and(|error| {
                        error.starts_with("treasury_insufficient_spendable_funds")
                    })
                })
            }) {
            "the treasury has insufficient spendable ZEC for funding or its funds could not yet be assessed"
        } else {
            "funding or destination confirmation has not completed"
        };
        if ready(&snapshot, &manifest.start.pools)? {
            check_observation(child, deadline, stop)?;
            registry.event(
                &manifest.run_id,
                "bootstrap_ready",
                &json!({"pools":manifest.start.pools,
                "snapshot":snapshot["treasury_status"]}),
                now()?,
            )?;
            eprintln!(
                "qualification managed pools bootstrapped; proceeding with reviewed API cases"
            );
            return Ok(());
        }
        if progress.elapsed() >= Duration::from_secs(15) {
            let jobs = snapshot["treasury_status"]["funding_jobs"]
                .as_array()
                .context("funding job snapshot missing")?;
            let failures: Vec<_> = jobs
                .iter()
                .filter_map(|j| j["last_error"].as_str())
                .collect();
            eprintln!(
                "qualification still waiting for managed bootstrap; funding_jobs={}, recorded_funding_errors={}; source insufficiency and refill failures remain in application stderr/status",
                jobs.len(),
                failures.len()
            );
            registry.event(
                &manifest.run_id,
                "bootstrap_wait_progress",
                &json!({"funding_jobs":jobs.len(),"recorded_errors":failures.len()}),
                now()?,
            )?;
            progress = Instant::now();
        }
    }
}
#[derive(Clone, Copy)]
pub(crate) enum WaitScope<'a> {
    All,
    Dependencies(&'a Phase),
    Round(&'a crate::manifest::RotationRound),
}

pub(super) enum WaitOutcome {
    Finished,
    DependencyDeadline,
}

fn evidence_deadline(scope: WaitScope<'_>) -> Result<WaitOutcome> {
    if matches!(scope, WaitScope::Dependencies(_)) {
        return Ok(WaitOutcome::DependencyDeadline);
    }
    anyhow::bail!("payment observation deadline reached")
}

/// Keep the child reconciliation tasks alive while successful dispatched cases
/// await canonical evidence. Failed/unattempted prerequisites cannot be repaired
/// by waiting, and no paid case is retried.
pub(super) async fn wait_evidence(
    registry: &mut Registry,
    manifest: &Manifest,
    scope: WaitScope<'_>,
    child: &mut Process,
    deadline: Instant,
    stop: &CancellationToken,
) -> Result<WaitOutcome> {
    #[cfg(test)]
    if super::orchestration_tests::active() {
        super::orchestration_tests::readiness(scope, child, deadline)?;
        return Ok(WaitOutcome::Finished);
    }
    let mut progress = Instant::now() - Duration::from_secs(15);
    // Only canonical settlement can progress while dispatch is paused.
    // Recheck all assertions inside the eventual reservation transaction.
    let mut check_scenarios = matches!(scope, WaitScope::Dependencies(_));
    let mut terminal_reported = std::collections::BTreeSet::new();
    loop {
        registry.observe_settlement(&manifest.run_id, false)?;
        let projection = registry.projection(manifest, check_scenarios)?;
        #[cfg(test)]
        if matches!(scope, WaitScope::Dependencies(_)) {
            super::orchestration_tests::record_poll(projection.evaluation.is_some());
        }
        for case in &projection.cases {
            if case.execution == "COMPLETED"
                && case.semantic == "PASSED"
                && terminal_without_debit(case)
                && !complete(case, manifest, &projection.payments.proofs)
                && terminal_reported.insert(case.case.clone())
            {
                eprintln!(
                    "qualification case {} has terminal {} authorization without paid success. Ending its debit wait without retrying",
                    case.case, case.settlement
                );
            }
        }
        let waiting = waiting_for(
            &projection.cases,
            &projection.admitted,
            !check_scenarios
                || match scope {
                    WaitScope::Dependencies(p) => p.depends_on.iter().all(|id| {
                        projection
                            .phases
                            .get(id)
                            .is_some_and(|phase| phase.scenario != Readiness::Failed)
                    }),
                    _ => true,
                },
            manifest,
            scope,
            &projection.payments.proofs,
        )?;
        drop(projection);
        check_scenarios = false;
        check_application(child, stop)?;
        if Instant::now() >= deadline {
            return evidence_deadline(scope);
        }
        if waiting == 0 {
            return Ok(WaitOutcome::Finished);
        }
        if progress.elapsed() >= Duration::from_secs(15) {
            eprintln!(
                "qualification awaiting canonical payment evidence for {waiting} cases; no paid calls are retried"
            );
            progress = Instant::now();
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("payment observation cancelled; reservations remain held"),
            _ = child.fault.cancelled() => anyhow::bail!("application failed while awaiting payment evidence"),
            _ = tokio::time::sleep_until(deadline) => return evidence_deadline(scope),
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
        }
    }
}

use crate::registry::{decisions::Readiness, projection::CaseRow};
use std::collections::BTreeSet;
fn terminal_without_debit(case: &CaseRow) -> bool {
    matches!(case.settlement.as_str(), "EXPIRED_UNUSED" | "NOT_SIGNED")
}
fn complete(case: &CaseRow, m: &Manifest, debits: &BTreeMap<String, Value>) -> bool {
    super::has_debit(
        &case.case,
        Some(&case.settlement),
        Some(&case.semantic),
        m,
        debits,
    )
}
#[cfg(test)]
pub(crate) fn waiting_count(
    report: &Value,
    manifest: &Manifest,
    scope: WaitScope<'_>,
    debits: &BTreeMap<String, Value>,
) -> Result<usize> {
    let cases: Vec<CaseRow> = x402_treazury::config_io::decode_json(&report["cases"])?;
    let admitted = report["runtime_events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["kind"] == "application_payment")
        .filter_map(|e| e["detail"]["case"].as_str().map(str::to_owned))
        .collect();
    let mut eligible = true;
    if let WaitScope::Dependencies(p) = scope {
        let checks = crate::registry::decisions::Scenarios::fixture(report)?;
        eligible = manifest
            .phases
            .iter()
            .filter(|phase| p.depends_on.contains(&phase.id))
            .all(|phase| checks.readiness(phase) != Readiness::Failed);
    }
    waiting_for(&cases, &admitted, eligible, manifest, scope, debits)
}
fn waiting_for(
    cases: &[CaseRow],
    admitted: &BTreeSet<String>,
    eligible: bool,
    manifest: &Manifest,
    scope: WaitScope<'_>,
    debits: &BTreeMap<String, Value>,
) -> Result<usize> {
    let selected = |case: &&CaseRow| match scope {
        WaitScope::All => true,
        WaitScope::Dependencies(phase) => phase.depends_on.iter().any(|id| {
            manifest
                .phases
                .iter()
                .any(|p| p.id == *id && p.cases.contains(&case.case))
        }),
        WaitScope::Round(round) => round
            .depletion_cases
            .iter()
            .chain(&round.service_cases)
            .any(|id| case.case == *id),
    };
    let selected: Vec<_> = cases
        .iter()
        .filter(selected)
        .filter(|c| c.execution != "SKIPPED_TARGET_REACHED")
        .collect();
    let successful = |c: &CaseRow| c.execution == "COMPLETED" && c.semantic == "PASSED";
    let observable = |c: &CaseRow| admitted.contains(&c.case) && !terminal_without_debit(c);
    if let WaitScope::Dependencies(_) = scope {
        // Waiting can resolve a pending debit, but cannot create an admission
        // or repair a failed assertion. Never change settlement here.
        if selected
            .iter()
            .any(|c| !successful(c) || (!observable(c) && !complete(c, manifest, debits)))
            || !eligible
        {
            return Ok(0);
        }
    }
    // Independent failed cases must not prevent observing successful peers.
    let waiting = selected
        .iter()
        .filter(|c| successful(c) && observable(c))
        .filter(|c| c.settlement == "PENDING" || !complete(c, manifest, debits))
        .count();

    Ok(waiting)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capacity_readiness_uses_current_store_inventory_without_an_active_wallet() {
        crate::identity_fixture_child("execution::bootstrap::tests::capacity_readiness_child");
    }
    // BaseRpc owns process-global direct network policy; the cover fixture
    // independently installs Tor policy. Preserve both real boundaries in isolation.
    #[test]
    #[ignore = "isolated network owner; invoked by parent"]
    fn capacity_readiness_child() {
        use alloy_primitives::U256;
        use x402_treazury::rotation::store::{AllocationKind, Store};
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let pool = store
            .ensure_capacity_group(
                "a",
                &crate::capacity_fixture::small_reserve("1"),
                Some(U256::from(1_000_000)),
                0,
            )
            .unwrap();
        let job = store
            .allocate_capacity_kind(&pool, AllocationKind::Small, true)
            .unwrap()
            .unwrap();
        let wallet = store
            .funding_jobs()
            .unwrap()
            .into_iter()
            .find(|funding| funding.id == job)
            .unwrap()
            .wallet_id;
        let names = vec!["a".into()];
        let snapshot = serde_json::json!(store.qualification_state().unwrap());
        assert_eq!(snapshot["treasury_status"]["schema_version"], 6);
        assert_eq!(snapshot["treasury_status"]["state_schema_version"], 23);
        assert_eq!(snapshot["lifecycle"]["schema_version"], 2);
        assert!(!ready(&snapshot, &names).unwrap());
        crate::rpc_evidence::credit(&mut store, &wallet, "1000000", 100).unwrap();
        let snapshot = serde_json::json!(store.qualification_state().unwrap());
        assert!(
            snapshot["treasury_status"]["pools"][0]["addresses"]
                .as_array()
                .unwrap()
                .iter()
                .all(|wallet| wallet["role"] == "READY")
        );
        assert!(ready(&snapshot, &names).unwrap());
        store.disable_pool("a").unwrap();
        assert!(
            !ready(
                &serde_json::json!(store.qualification_state().unwrap()),
                &names
            )
            .unwrap()
        );
    }
    #[test]
    fn readiness_requires_each_enabled_groups_current_inventory_and_serving_identity() {
        let names = vec!["a".into(), "b".into()];
        let mut snapshot = json!({"treasury_status":{"schema_version":6,"pools":[
            {"name":"a","enabled":true,"inventory_ready":true,"serving_ready":true},
            {"name":"b","enabled":true,"inventory_ready":false,"serving_ready":true}
        ]}});
        assert!(!ready(&snapshot, &names).unwrap());
        snapshot["treasury_status"]["pools"][1]["inventory_ready"] = json!(true);
        assert!(ready(&snapshot, &names).unwrap());
        snapshot["treasury_status"]["pools"][1]["serving_ready"] = json!(false);
        assert!(!ready(&snapshot, &names).unwrap());
        snapshot["treasury_status"]["schema_version"] = json!(5);
        assert!(ready(&snapshot, &names).is_err());
    }
}
