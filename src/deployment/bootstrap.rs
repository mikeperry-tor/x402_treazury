//! Catalog-free initial funding, using the ordinary durable worker and owner.
use super::*;
use crate::rotation::store::{
    AllocationKind, Store, StoreHandle,
    bootstrap::{GROUP_PAGE, StartupClaim, StartupDisposition, StartupPath, startup_local_error},
};

#[derive(Serialize)]
pub struct BootstrapSummary {
    pub schema_version: u32,
    pub serving_ready_groups: Vec<String>,
    pub inventory_ready_groups: Vec<String>,
    pub captured_completed_groups: Vec<String>,
    pub incomplete_captured_jobs: Vec<String>,
    pub balance_estimates: Vec<BootstrapBalance>,
}

#[derive(Serialize)]
pub struct BootstrapBalance {
    pub wallet_name: String,
    pub wallet_type: String,
    pub balance_estimate_usdc: String,
}

type CapturedClaims = BTreeMap<String, Vec<StartupClaim>>;

#[derive(Default)]
struct StartupProgress {
    pending: CapturedClaims,
    completed: Vec<String>,
    obstructed: BTreeMap<String, GroupObstruction>,
}

#[derive(Debug)]
enum GroupObstruction {
    Disabled,
    Damaged,
    Funding(Vec<(String, &'static str)>),
}

async fn bootstrap_summary(
    store: &StoreHandle,
    captured: &CapturedClaims,
    mut progress: StartupProgress,
) -> Result<BootstrapSummary> {
    let mut summary = BootstrapSummary {
        schema_version: 3,
        serving_ready_groups: Vec::new(),
        inventory_ready_groups: Vec::new(),
        captured_completed_groups: Vec::new(),
        incomplete_captured_jobs: Vec::new(),
        balance_estimates: Vec::new(),
    };
    for name in progress.completed {
        let claims = captured[&name].clone();
        let query = name.clone();
        let result = store
            .call(move |s| {
                let group = s.startup_group(&query)?;
                let balances = s.startup_claim_balances(&group.pool, &claims)?;
                Ok((group, balances))
            })
            .await;
        let (group, balances) = match result {
            Ok(result) => result,
            Err(error) if startup_local_error(&error) => {
                progress.obstructed.insert(name, GroupObstruction::Damaged);
                continue;
            }
            Err(error) => return Err(error),
        };
        if !group.enabled {
            progress.obstructed.insert(name, GroupObstruction::Disabled);
            continue;
        }
        for (wallet_type, balance_estimate_usdc) in balances {
            summary.balance_estimates.push(BootstrapBalance {
                wallet_name: name.clone(),
                wallet_type,
                balance_estimate_usdc,
            });
        }
        if group.serving_ready {
            summary.serving_ready_groups.push(name.clone());
        }
        if group.inventory_ready {
            summary.inventory_ready_groups.push(name.clone());
        }
        summary.captured_completed_groups.push(name);
    }
    if !progress.obstructed.is_empty() {
        return Err(StartupObstructed {
            completed: summary.captured_completed_groups,
            obstructed: progress.obstructed,
        }
        .into());
    }
    Ok(summary)
}

/// Explicit funding authority still requires the deployment's auto_fund policy.
/// No listener tokens, static signing keys, catalogs or pricing are loaded.
pub async fn bootstrap_wallets(path: &Path) -> Result<BootstrapSummary> {
    bootstrap_wallets_with_network(path, None).await
}
pub async fn bootstrap_wallets_with_network(
    path: &Path,
    network_override: Option<&crate::network::NetworkConfig>,
) -> Result<BootstrapSummary> {
    ensure!(
        !crate::qualification::active() && !catalog_evidence::collecting(),
        "wallet bootstrap is unavailable during qualification"
    );
    let mut config = MetaConfig::parse_with_network(
        &tokio::fs::read_to_string(path).await.with_context(|| {
            format!("failed to read deployment config file '{}'", path.display())
        })?,
        network_override,
    )?;
    crate::discovery::policy::resolve(&mut config, path);
    let wallet_resolution = config.validate()?;
    crate::network::install(config.network.clone())?;
    if let Some(treasury) = &mut config.treasury {
        treasury.resolve(path);
    }
    crate::discovery::policy::validate_registry_path(&config, path)?;
    let deployment = Deployment {
        direct_history: None,
        catalog_capacity: std::sync::Arc::new(crate::network::DiscoveryCapacity::new(
            config.startup.catalog_concurrency,
        )),
        listeners: wallet_resolution.source_bindings.listeners(&config),
        search_relay: None,
        prebound: BTreeMap::new(),
        pending_sources: BTreeMap::new(),
        defer_discovery: false,
        unavailable_sources: Default::default(),
        config,
        wallet_resolution,
        initialized: None,
        sources: BTreeMap::new(),
        selected: BTreeMap::new(),
        conflicting_tools: BTreeMap::new(),
        selection_errors: BTreeMap::new(),
        config_path: path.to_owned(),
    };
    deployment.bootstrap(&std::env::vars().collect()).await
}

impl Deployment {
    pub(super) async fn bootstrap(
        &self,
        env: &BTreeMap<String, String>,
    ) -> Result<BootstrapSummary> {
        ensure!(
            self.config.funding.as_ref().is_some_and(|f| f.auto_fund),
            "wallet bootstrap requires funding.auto_fund=true; funding remains paused"
        );
        let names: BTreeSet<String> = self
            .wallet_resolution
            .wallets
            .iter()
            .filter(|(name, wallet)| {
                wallet.managed()
                    && self
                        .wallet_resolution
                        .bootstrap
                        .as_ref()
                        .is_none_or(|policy| *name == &policy.bootstrap_group)
            })
            .map(|(name, _)| name.clone())
            .collect();
        ensure!(
            !names.is_empty(),
            "wallet bootstrap requires at least one managed wallet"
        );
        let initialized = self
            .initialize_wallets_for(
                env,
                Default::default(),
                Some(&names),
                &BTreeSet::new(),
                WalletInitMode::Bootstrap,
            )
            .await?;
        let stop = CancellationToken::new();
        let _cancel_on_drop = stop.clone().drop_guard();
        // The supervisor retains ownership and drains even if its caller disappears.
        let task = tokio::spawn(supervise(initialized, names, stop.clone()));
        crate::wallet_cli::finish_on_shutdown("bootstrap", &stop, async {
            task.await.context("bootstrap supervisor failed")?
        })
        .await
    }
}

impl InitializedWallets {
    pub(super) async fn shutdown(self) -> Result<()> {
        let Self {
            wallets,
            runtime,
            managed_pools,
            ..
        } = self;
        drop(wallets);
        drop(managed_pools);
        runtime.close().await
    }
}

async fn supervise(
    initialized: InitializedWallets,
    names: BTreeSet<String>,
    stop: CancellationToken,
) -> Result<BootstrapSummary> {
    let InitializedWallets {
        wallets,
        runtime,
        managed_pools,
        bootstrap_obstructions,
    } = initialized;
    // No paid clients or pool gates are needed. Drop their store handles before
    // closing the owner, whose close waits for the store worker to drain.
    drop(wallets);
    drop(managed_pools);
    let treasury = match runtime {
        ManagedRuntime::Treasury(treasury) => treasury,
        runtime => {
            runtime.close().await?;
            bail!("explicit bootstrap requires treasury SDK");
        }
    };
    let store = treasury.owner.store_handle();
    // Keep failed setup names in the report and outside the captured funding set.
    let capturable = names.difference(&bootstrap_obstructions).cloned().collect();
    let captured = match capture_startup(&store, &capturable).await {
        Ok(captured) => captured,
        Err(error) => {
            drop(store);
            ManagedRuntime::Treasury(treasury).close().await?;
            return Err(error);
        }
    };
    match poll_startup(&store, &names, &captured, true, Some(&stop)).await {
        Ok(initial) if !initial.pending.is_empty() => {}
        result => {
            let summary = match result {
                Ok(progress) => bootstrap_summary(&store, &captured, progress).await,
                Err(error) => Err(error),
            };
            drop(store);
            ManagedRuntime::Treasury(treasury).close().await?;
            if summary.is_ok() {
                tracing::info!(
                    wallets = names.len(),
                    "Initial managed capacity bootstrap already complete"
                );
            }
            return summary;
        }
    };
    let TreasuryRuntime {
        owner,
        funding: (commands, sender, worker),
        direct,
    } = *treasury;
    drop(direct);
    tracing::info!(
        wallets = names.len(),
        "Explicit wallet bootstrap waiting for captured initial USDC credit"
    );
    let monitored_names = names.clone();
    let monitor_stop = stop.clone();
    let monitor = async move {
        let mut next_progress = tokio::time::Instant::now();
        loop {
            let progress = tokio::time::Instant::now() >= next_progress;
            let status = poll_startup(
                &store,
                &monitored_names,
                &captured,
                progress,
                Some(&monitor_stop),
            )
            .await?;
            if status.pending.is_empty() {
                // A parked group can gain credit or a new path while the
                // remaining groups finish. Read it again before stopping workers.
                let final_status = poll_startup(
                    &store,
                    &monitored_names,
                    &captured,
                    false,
                    Some(&monitor_stop),
                )
                .await?;
                if final_status.pending.is_empty() {
                    return bootstrap_summary(&store, &captured, final_status).await;
                }
            }
            if progress {
                next_progress = tokio::time::Instant::now() + Duration::from_secs(60);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let summary = run_workers(
        monitor,
        owner.run_commands(commands, sender, stop.clone()),
        worker
            .with_allocation_selection(names.clone())
            .run_bootstrap(stop.clone()),
        stop,
    )
    .await?;
    tracing::info!(
        wallets = names.len(),
        "Initial managed capacity bootstrap complete"
    );
    Ok(summary)
}

async fn capture_startup(store: &StoreHandle, names: &BTreeSet<String>) -> Result<CapturedClaims> {
    let mut captured = BTreeMap::new();
    let names: Vec<_> = names.iter().cloned().collect();
    for page in names.chunks(GROUP_PAGE) {
        let page = page.to_vec();
        captured.extend(
            store
                .call(move |s| {
                    let mut captured = Vec::with_capacity(page.len());
                    for name in page {
                        match s
                            .startup_pool(&name)
                            .and_then(|(pool, _)| s.startup_claims(&pool))
                        {
                            Ok(claims) => captured.push((name, claims)),
                            Err(error) if startup_local_error(&error) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    Ok(captured)
                })
                .await?,
        );
    }
    Ok(captured)
}

enum GroupProgress {
    Pending {
        pool: String,
        claims: Vec<StartupClaim>,
        vacancies: Vec<AllocationKind>,
    },
    Completed,
    Obstructed(GroupObstruction),
}

async fn poll_startup(
    store: &StoreHandle,
    names: &BTreeSet<String>,
    captured: &CapturedClaims,
    log_progress: bool,
    funding: Option<&CancellationToken>,
) -> Result<StartupProgress> {
    let mut progress = StartupProgress::default();
    let names: Vec<_> = names.iter().collect();
    for page in names.chunks(GROUP_PAGE) {
        let page: Vec<_> = page
            .iter()
            .map(|&name| (name.clone(), captured.get(name).cloned()))
            .collect();
        let funding = funding.cloned();
        let statuses = store
            .call_retrying(move |s| {
                let mut statuses = page
                    .into_iter()
                    .map(|(name, claims)| {
                        let status =
                            match assess_startup_group(s, &name, claims.as_deref(), log_progress) {
                                Ok(status) => status,
                                Err(error) if startup_local_error(&error) => {
                                    GroupProgress::Obstructed(GroupObstruction::Damaged)
                                }
                                Err(error) => return Err(error),
                            };
                        Ok((name, status))
                    })
                    .collect::<Result<Vec<_>>>()?;
                if let Some(stop) = funding {
                    s.update_bootstrap_selection(statuses.iter().map(|(name, status)| {
                        (
                            name.as_str(),
                            match status {
                                GroupProgress::Pending { claims, .. } => Some(claims.as_slice()),
                                _ => None,
                            },
                        )
                    }));
                    for (name, status) in &mut statuses {
                        let GroupProgress::Pending { pool, vacancies, .. } = status else {
                            continue;
                        };
                        let allocation = vacancies.iter().try_for_each(|&kind| {
                            ensure!(!stop.is_cancelled(), "wallet bootstrap interrupted. Funding progress remains saved");
                            s.allocate_capacity_kind(pool, kind, true).map(|_| ())
                        });
                        match allocation {
                            Ok(()) => {}
                            Err(error) if crate::rotation::store::database_busy(&error) => {
                                tracing::debug!(wallet=%name, "Bootstrap reserve allocation is waiting for wallet storage");
                                break;
                            }
                            Err(error) if startup_local_error(&error) => {
                                s.update_bootstrap_selection([(name.as_str(), None)]);
                                *status = GroupProgress::Obstructed(GroupObstruction::Damaged);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
                Ok(statuses)
            })
            .await?;
        for (name, status) in statuses {
            match status {
                GroupProgress::Completed => progress.completed.push(name),
                GroupProgress::Pending { claims, .. } => {
                    progress.pending.insert(name, claims);
                }
                GroupProgress::Obstructed(reason) => {
                    progress.obstructed.insert(name, reason);
                }
            }
        }
    }
    Ok(progress)
}

fn assess_startup_group(
    store: &Store,
    name: &str,
    claims: Option<&[StartupClaim]>,
    log_progress: bool,
) -> Result<GroupProgress> {
    let Some(claims) = claims else {
        return Ok(GroupProgress::Obstructed(GroupObstruction::Damaged));
    };
    let (pool, enabled) = store.startup_pool(name)?;
    if !enabled {
        return Ok(GroupProgress::Obstructed(GroupObstruction::Disabled));
    }
    let mut pending = Vec::new();
    let mut vacancies = Vec::new();
    let mut blocked = Vec::new();
    let mut viable = false;
    for claim in claims {
        let (effective, job) = store.startup_claim_resolution(&pool, claim)?;
        if let Some(job) = job {
            let path = store.startup_resolved_path(&pool, &effective.slot, &job)?;
            match path.disposition() {
                StartupDisposition::DestinationReady => continue,
                StartupDisposition::Obstructed(reason) => blocked.push((job, reason)),
                StartupDisposition::Actionable
                    if !path.facts.accepted_quote
                        && path
                            .job
                            .recipient
                            .parse::<alloy_primitives::Address>()
                            .is_err() =>
                {
                    blocked.push((job, "destination_support_requires_review"));
                    continue;
                }
                _ => viable = true,
            }
            if log_progress {
                log_startup_path(name, &path);
            }
        } else {
            viable = true;
            let kind = match effective.slot.as_str() {
                "small" => AllocationKind::Small,
                "large" => AllocationKind::Large,
                _ => unreachable!("validated reserve slot"),
            };
            vacancies.push(kind);
        }
        pending.push(effective);
    }
    Ok(if viable {
        GroupProgress::Pending {
            pool,
            claims: pending,
            vacancies,
        }
    } else if !blocked.is_empty() {
        GroupProgress::Obstructed(GroupObstruction::Funding(blocked))
    } else {
        GroupProgress::Completed
    })
}

#[cfg(test)]
async fn check_startup(
    store: &StoreHandle,
    names: &BTreeSet<String>,
    captured: &CapturedClaims,
    progress: bool,
) -> Result<bool> {
    let status = poll_startup(store, names, captured, progress, None).await?;
    if !status.pending.is_empty() {
        return Ok(false);
    }
    if status.obstructed.is_empty() {
        return Ok(true);
    }
    Err(StartupObstructed {
        completed: status.completed,
        obstructed: status.obstructed,
    }
    .into())
}

fn log_startup_path(name: &str, path: &StartupPath) {
    let waiting_for =
        if path.facts.source_closed && path.facts.source_submission.as_deref() == Some("EXPIRED") {
            "replacement funding after verified source expiry"
        } else if path.facts.refund_observation_needed() {
            "Zcash source and refund evidence"
        } else if path.facts.provider_refunded {
            "replacement funding under current authority"
        } else if path.facts.provider_failed {
            "NEAR refund outcome"
        } else {
            "initial USDC credit"
        };
    tracing::info!(wallet=%name,size=%path.wallet_type,status=?path.job.phase,waiting_for,"Bootstrap funding in progress");
    tracing::debug!(wallet=%name,job_id=%path.job.id,phase=?path.job.phase,disposition=?path.disposition(),source_submission=path.facts.source_submission.as_deref(),"Bootstrap funding observation details");
}

#[derive(Debug)]
struct StartupObstructed {
    completed: Vec<String>,
    obstructed: BTreeMap<String, GroupObstruction>,
}
impl std::fmt::Display for StartupObstructed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let completed = if self.completed.is_empty() {
            "none".to_owned()
        } else {
            self.completed.join(", ")
        };
        write!(
            f,
            "Wallet bootstrap incomplete. Completed groups are {completed}. The following groups are obstructed."
        )?;
        for (group, obstruction) in &self.obstructed {
            write!(f, " {group}.")?;
            let obstructions = match obstruction {
                GroupObstruction::Disabled => {
                    write!(f, " The bootstrap group is disabled.")?;
                    continue;
                }
                GroupObstruction::Damaged => {
                    write!(f, " Saved wallet or funding records require review.")?;
                    continue;
                }
                GroupObstruction::Funding(obstructions) => obstructions,
            };
            for (job, reason) in obstructions {
                let explanation = match *reason {
                    "treasury_insufficient_spendable_funds" => {
                        "The treasury has insufficient spendable ZEC. Fund it and allow confirmations before retrying"
                    }
                    "funding_disabled" | "funding_group_disabled" => {
                        "Funding is disabled. Check the deployment funding and wallet settings"
                    }
                    "qualification_funding_denied" => {
                        "This qualification run does not authorize funding"
                    }
                    "funding_policy_requires_review" => {
                        "Funding was blocked by cost, amount, or authentication policy. Review the configured limits and credentials"
                    }
                    "funding_evidence_requires_review" | "destination_support_requires_review" => {
                        "Saved funding evidence is inconsistent and requires operator review"
                    }
                    "funding_outcome_requires_review" => {
                        "The swap failed, was refunded, or has an uncertain outcome. Review the saved swap"
                    }
                    "preparation_or_swap_requires_review" => {
                        "Transaction preparation or swap completion is unresolved. Review the saved operation"
                    }
                    "completed_uncredited_reserve_requires_replacement" => {
                        "A completed reserve has no USDC credit. Start serve to allow automatic reserve replacement"
                    }
                    _ => "Funding cannot proceed. Inspect the saved funding state",
                };
                write!(f, " {explanation} (job={job}, reason={reason}).")?;
            }
        }
        write!(
            f,
            " Accepted work and reservations are saved. Inspect them with wallet recover --config FILE."
        )
    }
}
impl std::error::Error for StartupObstructed {}

async fn run_workers<T>(
    monitor: impl std::future::Future<Output = Result<T>>,
    treasury: impl std::future::Future<Output = Result<()>> + Send + 'static,
    funding: impl std::future::Future<Output = Result<()>> + Send + 'static,
    stop: CancellationToken,
) -> Result<T> {
    let mut treasury_task = tokio::spawn(treasury);
    let mut funding_task = tokio::spawn(funding);
    let mut treasury_finished = false;
    let mut funding_finished = false;
    let result: Result<T> = tokio::select! {
        result = monitor => result,
        _ = stop.cancelled() => Err(anyhow::anyhow!("wallet bootstrap interrupted; persisted funding progress retained")),
        result = &mut treasury_task => {
            treasury_finished = true;
            result.context("bootstrap treasury task failed").and_then(|r| r)
                .and(Err(anyhow::anyhow!("bootstrap treasury stopped")))
        },
        result = &mut funding_task => {
            funding_finished = true;
            result.context("bootstrap funding task failed").and_then(|r| r)
                .and(Err(anyhow::anyhow!("bootstrap funding stopped")))
        },
    };
    stop.cancel();
    tracing::info!("Bootstrap draining accepted financial work before closing treasury");
    // Always drain both, including when one fails. Never abort a funding task.
    let funding_result = if funding_finished {
        Ok(())
    } else {
        funding_task
            .await
            .context("bootstrap funding task failed")
            .and_then(|r| r)
    };
    let treasury_result = if treasury_finished {
        Ok(())
    } else {
        treasury_task
            .await
            .context("bootstrap treasury task failed")
            .and_then(|r| r)
    };
    let value = result?;
    funding_result?;
    treasury_result?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bootstrap_output_contract_v2_separates_current_and_captured_inventory() {
        let summary = BootstrapSummary {
            schema_version: 3,
            serving_ready_groups: vec!["web".into()],
            inventory_ready_groups: vec![],
            captured_completed_groups: vec!["web".into()],
            incomplete_captured_jobs: vec![],
            balance_estimates: vec![],
        };
        let expected: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/capacity/bootstrap-output-v3.json"
        ))
        .unwrap();
        assert_eq!(serde_json::to_value(summary).unwrap(), expected);
    }

    #[test]
    fn info_progress_uses_wallet_name_and_size_without_internal_identifiers() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::rotation::store::Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        crate::rotation::test_capacity::declare_and_allocate!(
            state,
            "web",
            crate::rotation::test_capacity::two_reserves("5"),
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0
        )
        .unwrap();
        let group = state.startup_groups(&["web".into()]).unwrap().remove(0);
        let paths = state
            .startup_claim_paths(&group.pool, &group.claims)
            .unwrap();
        let ids: Vec<_> = paths.iter().map(|p| p.job.id.clone()).collect();
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(log.reopen().unwrap())
            .finish();
        {
            let _guard = tracing::subscriber::set_default(subscriber);
            for path in &paths {
                log_startup_path(&group.name, path);
            }
        }
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("wallet=web"), "{text}");
        assert!(
            text.contains("size=small") && text.contains("size=large"),
            "{text}"
        );
        for id in ids {
            assert!(!text.contains(&id));
        }
        assert!(!text.contains("job_id") && !text.contains(&group.pool));
    }

    #[tokio::test]
    async fn rejected_store_only_bootstrap_closes_owner_before_returning() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state");
        let key = dir.path().join("key");
        let state =
            crate::rotation::store::Store::create(&state_path, &key, 1, b"fixture").unwrap();
        let id = state.id().to_owned();
        let initialized = InitializedWallets {
            wallets: BTreeMap::new(),
            runtime: ManagedRuntime::StoreOnly(StoreOnlyOwner::new(state)),
            managed_pools: Vec::new(),
            bootstrap_obstructions: BTreeSet::new(),
        };
        let error = supervise(initialized, BTreeSet::new(), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "explicit bootstrap requires treasury SDK"
        );
        let reopened = crate::rotation::store::Store::open(&state_path, &key, &id).unwrap();
        assert!(reopened.funding_jobs().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scoped_startup_waits_for_actionable_sibling_and_reports_only_fixed_obstructions() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::rotation::store::Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        crate::rotation::test_capacity::declare_and_allocate!(
            state,
            "web",
            crate::rotation::test_capacity::two_reserves("5"),
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0
        )
        .unwrap();
        let jobs = state.funding_jobs().unwrap();
        state
            .defer_funding(
                &jobs[0].id,
                0,
                Some("treasury_insufficient_spendable_funds; private fixture prose"),
                false,
            )
            .unwrap();
        state
            .observe_funding_condition(
                &jobs[0].id,
                &jobs[0].operation_id,
                Some(crate::rotation::error::FundingCondition::InsufficientFunds),
            )
            .unwrap();
        let (store, owner) = StoreHandle::spawn(state);
        let names = BTreeSet::from(["web".to_owned()]);

        let captured = capture_startup(&store, &names).await.unwrap();
        assert!(
            !check_startup(&store, &names, &captured, false)
                .await
                .unwrap()
        );
        let blocked = jobs[1].id.clone();
        store
            .call(move |s| {
                s.defer_funding(
                    &blocked,
                    0,
                    Some("funding_amount_limit_exceeded; private fixture prose"),
                    false,
                )?;
                let operation = s.funding_job(&blocked)?.unwrap().operation_id;
                s.observe_funding_condition(
                    &blocked,
                    &operation,
                    Some(crate::rotation::error::FundingCondition::AmountLimit),
                )
            })
            .await
            .unwrap();
        let error = check_startup(&store, &names, &captured, false)
            .await
            .unwrap_err();
        let issue = error.downcast_ref::<StartupObstructed>().unwrap();
        let GroupObstruction::Funding(reasons) = &issue.obstructed["web"] else {
            panic!("expected saved funding obstructions");
        };
        assert!(reasons.contains(&(jobs[0].id.clone(), "treasury_insufficient_spendable_funds")));
        assert!(reasons.contains(&(jobs[1].id.clone(), "funding_policy_requires_review")));
        let message = error.to_string();
        for job in &jobs {
            assert!(message.contains(&job.id));
            assert!(!message.contains(&job.recipient));
        }
        assert!(!message.contains("private fixture prose"));
        store
            .call(move |s| {
                for job in jobs {
                    s.record_credit(&job.wallet_id, &job.target, "fixture", 100)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        assert!(
            check_startup(&store, &names, &captured, false)
                .await
                .unwrap()
        );
        drop(store);
        owner.await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_drains_accepted_funding_and_releases_monitor_before_owner() {
        let stop = CancellationToken::new();
        let (store, released) = tokio::sync::oneshot::channel::<()>();
        let (finish, accepted) = tokio::sync::oneshot::channel::<()>();
        let owner_stop = stop.clone();
        let (closing, owner_closing) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(run_workers::<()>(
            async move {
                let _store = store;
                std::future::pending::<Result<()>>().await
            },
            async move {
                owner_stop.cancelled().await;
                let _ = released.await;
                closing.send(()).unwrap();
                Ok(())
            },
            async move {
                accepted.await?;
                Ok(())
            },
            stop.clone(),
        ));
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), owner_closing)
            .await
            .unwrap()
            .unwrap();
        assert!(!task.is_finished(), "accepted financial work must drain");
        finish.send(()).unwrap();
        let error = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("interrupted"));
    }
    #[tokio::test]
    async fn funding_failure_cancels_and_drains_owner() {
        let stop = CancellationToken::new();
        let owner_stop = stop.clone();
        let (closed, closure) = tokio::sync::oneshot::channel();
        let result = run_workers::<()>(
            std::future::pending(),
            async move {
                owner_stop.cancelled().await;
                closed.send(()).unwrap();
                Ok(())
            },
            async { anyhow::bail!("fixture funding failure") },
            stop.clone(),
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("fixture funding failure")
        );
        assert!(stop.is_cancelled());
        closure.await.unwrap();
    }
    #[tokio::test]
    async fn completed_bootstrap_stops_both_workers() {
        let stop = CancellationToken::new();
        let owner_stop = stop.clone();
        let funding_stop = stop.clone();
        run_workers::<()>(
            async { Ok(()) },
            async move {
                owner_stop.cancelled().await;
                Ok(())
            },
            async move {
                funding_stop.cancelled().await;
                Ok(())
            },
            stop.clone(),
        )
        .await
        .unwrap();
        assert!(stop.is_cancelled());
    }
}

#[cfg(test)]
#[path = "bootstrap_paused_tests.rs"]
mod paused_tests;

#[cfg(test)]
#[path = "bootstrap_actor_tests.rs"]
mod actor_tests;

#[cfg(test)]
#[path = "bootstrap_readiness_tests.rs"]
mod readiness_tests;
