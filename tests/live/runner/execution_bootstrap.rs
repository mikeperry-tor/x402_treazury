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
            _ = stop.cancelled() => anyhow::bail!("bootstrap cancelled; accepted funding work remains durable"),
            _ = tokio::time::sleep_until(deadline) => anyhow::bail!("bootstrap deadline reached: {funding_reason}; inspect funding warnings/status; no API calls dispatched"),
            _ = ticks.tick() => {},
        }
        let state = state.to_owned();
        let treasury=manifest.treasury_id.clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            x402_treazury::rotation::store::qualification_state(&state,x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&treasury))
        })
        .await??;
        let snapshot=serde_json::to_value(snapshot)?;
        funding_reason = if snapshot["treasury_status"]["funding_jobs"].as_array().is_some_and(|jobs| jobs.iter().any(|job|
            job["last_error"].as_str().is_some_and(|error| error.starts_with("treasury_insufficient_spendable_funds")))) {
            "the treasury has insufficient spendable ZEC for funding or its funds could not yet be assessed"
        } else {
            "funding or destination confirmation has not completed"
        };
        if ready(&snapshot, &manifest.start.pools)? {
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
    let mut terminal_reported = std::collections::BTreeSet::new();
    loop {
        registry.observe_settlement(&manifest.run_id, false)?;
        let report = registry.report(Some(&manifest.run_id), now()?)?;
        let debits = registry.verified_debits(&manifest.run_id)?;
        for case in report["cases"].as_array().context("case report missing")? {
            if case["execution"] == "COMPLETED"
                && case["semantic"] == "PASSED"
                && terminal_without_debit(case)
                && !super::debit_complete(case, manifest, &debits)
            {
                let id = case["case"].as_str().context("case ID missing")?;
                if terminal_reported.insert(id.to_owned()) {
                    eprintln!(
                        "qualification case {id}: terminal {} authorization cannot establish a paid success; ending its debit wait without retrying, qualification remains incomplete",
                        case["settlement"].as_str().unwrap_or("unknown")
                    );
                }
            }
        }
        let waiting = waiting_count(&report, manifest, scope, &debits)?;
        if waiting == 0 {
            return Ok(WaitOutcome::Finished);
        }
        ensure!(
            !child.exited()? && !child.fault.is_cancelled(),
            "application failed while awaiting payment evidence"
        );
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
            _ = tokio::time::sleep_until(deadline) => {
                if matches!(scope, WaitScope::Dependencies(_)) {
                    return Ok(WaitOutcome::DependencyDeadline);
                }
                anyhow::bail!("payment observation deadline reached; unresolved debit evidence remains incomplete")
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
        }
    }
}

fn terminal_without_debit(case: &Value) -> bool {
    matches!(
        case["settlement"].as_str(),
        Some("EXPIRED_UNUSED" | "NOT_SIGNED")
    )
}

pub(crate) fn waiting_count(
    report: &Value,
    manifest: &Manifest,
    scope: WaitScope<'_>,
    debits: &BTreeMap<String, Value>,
) -> Result<usize> {
    let cases = report["cases"].as_array().context("case report missing")?;
    let selected = |case: &&Value| match scope {
        WaitScope::All => true,
        WaitScope::Dependencies(phase) => phase.depends_on.iter().any(|id| {
            manifest
                .phases
                .iter()
                .any(|p| p.id == *id && p.cases.iter().any(|c| case["case"] == *c))
        }),
        WaitScope::Round(round) => round
            .depletion_cases
            .iter()
            .chain(&round.service_cases)
            .any(|id| case["case"] == *id),
    };
    let selected: Vec<_> = cases
        .iter()
        .filter(selected)
        .filter(|c| c["execution"] != "SKIPPED_TARGET_REACHED")
        .collect();
    let admitted = |case: &Value| {
        report["runtime_events"].as_array().is_some_and(|events| {
            events
                .iter()
                .any(|e| e["kind"] == "application_payment" && e["detail"]["case"] == case["case"])
        })
    };
    let successful = |c: &Value| c["execution"] == "COMPLETED" && c["semantic"] == "PASSED";
    let observable = |c: &Value| admitted(c) && !terminal_without_debit(c);
    if let WaitScope::Dependencies(phase) = scope {
        // Waiting can resolve a pending debit, but cannot create an admission
        // or repair a failed assertion. Never change settlement here.
        if selected.iter().any(|c| {
            !successful(c) || (!observable(c) && !super::debit_complete(c, manifest, debits))
        }) || !Registry::scenario_dependencies_match(
            report,
            manifest,
            &phase.depends_on,
            &["passed", "incomplete"],
        )? {
            return Ok(0);
        }
    }
    // Independent failed cases must not prevent observing successful peers.
    let waiting = selected
        .iter()
        .filter(|c| successful(c) && observable(c))
        .filter(|c| c["settlement"] == "PENDING" || !super::debit_complete(c, manifest, debits))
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
        assert!(!ready(&serde_json::json!(store.qualification_state().unwrap()), &names).unwrap());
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
