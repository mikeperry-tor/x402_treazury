//! Explicit registry-bound execution; registry reservations precede every tools/call.
use crate::{
    files,
    manifest::{Manifest, Phase, Scenario},
    process::{Evidence, Process},
    registry::Registry,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use x402_treazury::{
    deployment::MetaConfig,
    network::{NetworkContext, NetworkPolicy},
};
#[path = "execution_bootstrap.rs"]
pub(crate) mod bootstrap;
#[path = "cover_report.rs"]
mod cover_report;
#[path = "execution_mcp.rs"]
mod mcp;
#[path = "execution_restart.rs"]
mod restart;
#[path = "execution_rotation.rs"]
mod rotation;
#[path = "execution_session.rs"]
mod session;
pub(crate) fn now() -> Result<i64> {
    Ok(i64::try_from(x402_treazury::rotation::base::now()?)?)
}

#[cfg(test)]
pub async fn run(state: &Path, run: &str) -> Result<u8> {
    run_with_funding(state,run,false).await
}
pub async fn run_with_funding(state: &Path, run: &str, allow: bool) -> Result<u8> {
    let mut registry=Registry::open(state,false)?;
    let signals=crate::process::StopSignals::install()?;
    run_inner(&mut registry,run,None,allow,signals.stop.clone()).await
}
pub async fn run_owned_with_funding(registry:&mut Registry,run:&str,runtime:&mut crate::tor::session::Runtime,bundle:crate::preparation::VerifiedBundle,allow:bool)->Result<u8>{
    let stop=runtime.stop.clone();
    run_inner(registry,run,Some((runtime,bundle)),allow,stop).await
}
async fn run_inner(
    registry:&mut Registry,
    run:&str,
    owned:Option<(&mut crate::tor::session::Runtime,crate::preparation::VerifiedBundle)>,
    allow_funding:bool,
    stop:CancellationToken,
)->Result<u8>{
    let (mut runtime,prepared)=owned.unzip();
    registry.require_unstarted(run)?;
    let manifest = registry.manifest(run)?;
    ensure!(
        (manifest.network.tor_mode == crate::manifest::TorMode::Owned)
            == runtime.is_some(),
        "owned Tor runs require the live supervised confinement context"
    );
    ensure!(
        manifest.limits.new_funding_jobs == 0 || allow_funding,
        "positive funding requires --allow-funding as well as reviewed registry authority"
    );
    let managed = !manifest.start.pools.is_empty();
    let (pins, digest) = registry.pins_with_digest(run)?;
    let catalogs = pins
        .catalogs
        .as_ref()
        .context("run requires complete prepare artifacts")?;
    diagnostic!("qualification verifying frozen catalog and executable provenance before serving");
    let bundle=match prepared{
        Some(bundle)=>bundle,
        None=>catalogs.verify_with_digest(&manifest,&pins,digest.clone())?,
    };
    ensure!(bundle.pins_digest==digest,"execution pins changed");
    let profile = runtime.as_ref().map(|r| r.profile.clone());
    if let Some(profile) = &profile {
        ensure!(
            catalogs.files.get("client.sb") == Some(&files::hash(profile)),
            "confinement profile differs from preparation"
        );
    }
    if !has_eligible_cases(registry, &manifest)? {
        return summarize(registry, &manifest);
    }
    let frozen = catalogs.directory.join("deployment.toml");
    let config=bundle.config.clone();
    let end = registry.admit_execution(run,&stop,now)?;
    let (_, deadline) = execution_deadline(u64::try_from(end)?, manifest.limits.run_seconds)?;
    ensure!(Instant::now() < deadline, "run execution deadline expired; no new work allowed");
    let new_funding = funding_enabled(&manifest, &config, allow_funding)?;
    let mut environment = BTreeMap::new();
    let clients=listener_clients(&manifest,&config,&mut environment)?;
    if managed {
        managed_environment(&config, &mut environment, |name| std::env::var(name).ok())?;
    }
    let launcher = session::Launcher {
        directory: &catalogs.directory,
        frozen: &frozen,
        environment: &environment,
        profile: profile.as_deref(),
        managed,
        new_funding,
        expires_at: end,
    };
    let mut application=session::Application::start(launcher,registry,&manifest,bundle,(&stop,deadline))?;
    // The execution owner drains dispatched calls and reaps owned processes.
    let outcome = execute(registry, &manifest, &clients, &mut application, deadline, &stop, &mut runtime).await;
    #[cfg(test)]
    if stop.is_cancelled() {
        diagnostic!("X402_TEST_CANCEL_OBSERVED");
    }
    application
        .close(
            registry,
            &manifest,
            &config,
            if outcome.is_ok() {
                "cases_finished"
            } else {
                "execution_failure"
            },
        )
        .await?;
    let (cover, report) = publish_completion(registry, run, managed, &application)?;
    finalize_run_exit(registry, &manifest, outcome, &stop, &cover, &report)
}

#[derive(Debug)]
struct IncompleteRun(String);

impl std::fmt::Display for IncompleteRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IncompleteRun {}

pub(crate) fn incomplete(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(IncompleteRun(message.into()))
}

#[cfg(test)]
pub(crate) fn is_incomplete(error: &anyhow::Error) -> bool {
    error.downcast_ref::<IncompleteRun>().is_some()
}

fn finalize_run_exit(
    registry: &Registry,
    manifest: &Manifest,
    outcome: Result<()>,
    stop: &CancellationToken,
    cover: &Value,
    report: &Value,
) -> Result<u8> {
    if let Err(error) = outcome.and_then(|_| check_stop(stop)) {
        if error.downcast_ref::<IncompleteRun>().is_some() {
            diagnostic!(
                "qualification incomplete: {}",
                crate::terminal_error(&error)
            );
            crate::print_report(report)?;
            return Ok(3);
        }
        return Err(error);
    }
    if let Err(error) = cover_report::require_samples(cover) {
        diagnostic!(
            "qualification incomplete: {}",
            crate::terminal_error(&error)
        );
        crate::print_report(report)?;
        return Ok(3);
    }
    summarize_with_report(registry, manifest, Some(report))
}
fn publish_completion(
    registry: &mut Registry,
    run: &str,
    managed: bool,
    application: &session::Application<'_>,
) -> Result<(Value, Value)> {
    let sessions = application.summaries();
    let complete = !sessions.is_empty() && sessions.iter().all(|s| s["complete"] == true);
    let cover = cover_report::combine(&sessions);
    let cover_value = cover
        .as_ref()
        .cloned()
        .unwrap_or_else(|_| json!({"status":"invalid_or_incomplete","sessions":sessions}));
    if managed {
        registry.observe_settlement(run, true)?;
    }
    let application_evidence = registry.application_evidence(run);
    if managed && complete && application_evidence.is_ok() {
        registry.capture_accounting(run, &application.current.binding.session, now()?)?;
    }
    let report = crate::publish_result(
        registry,
        run,
        now()?,
        &application.current.directory,
        cover_value,
        application_evidence.as_ref().ok(),
    )?;
    ensure!(
        complete,
        "child did not finish with complete evidence; see private process record"
    );
    application_evidence?;
    Ok((cover?, report))
}

fn listener_clients(manifest:&Manifest,config:&MetaConfig,environment:&mut BTreeMap<String,String>)->Result<BTreeMap<String,mcp::Client>>{
    let mut clients = BTreeMap::new();
    let local = NetworkContext::new(NetworkPolicy::default())?;
    for (name, listener) in &config.servers {
        ensure!(
            listener.auth,
            "live qualification requires authenticated listeners"
        );
        ensure!(
            listener.listen.ip().is_loopback() && listener.listen.port() != 0,
            "driver refuses non-loopback/ephemeral listener"
        );
        let token = environment
            .entry(listener.bearer_token_env.clone())
            .or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone();
        let endpoint = format!("http://{}/mcp", listener.listen);
        let http = local.discovery(&endpoint, Duration::from_secs(manifest.limits.call_seconds))?;
        clients.insert(
            name.clone(),
            mcp::Client {
                http,
                endpoint,
                token,
            },
        );
    }
    Ok(clients)
}
pub(crate) fn has_eligible_cases(registry: &Registry, m: &Manifest) -> Result<bool> {
    let inspection =
        crate::resumption::eligibility(m, &registry.projection(m, true)?, u64::try_from(now()?)?)?;
    if inspection.eligible.is_empty() {
        diagnostic!(
            "no untouched cases in an open execution window; no child started; prior work remains observation-only"
        );
        return Ok(false);
    }
    Ok(true)
}

pub(crate) fn summarize(registry: &Registry, m: &Manifest) -> Result<u8> {
    summarize_with_report(registry, m, None)
}

fn summarize_with_report(
    registry: &Registry,
    m: &Manifest,
    report: Option<&Value>,
) -> Result<u8> {
    let projection = registry.projection(m, true)?;
    use crate::registry::decisions::Outcome;
    let outcome = projection.summary(m)?;
    if projection.evaluation.as_ref().is_some_and(|e| e.outage) {
        for phase in &m.phases {
            if matches!(phase.scenario, Scenario::TorOutage { .. }) {
                crate::tor::outage::results(registry, m, phase)?;
            }
        }
    }
    match report {
        Some(report) => crate::print_report(report)?,
        None => crate::print_run(registry, &m.run_id, now()?)?,
    }
    Ok(match outcome {
        Outcome::Incomplete => 3,
        Outcome::Failed => 2,
        Outcome::Passed => 0,
    })
}
#[cfg(test)]
pub(crate) fn debit_complete(
    case: &Value,
    manifest: &Manifest,
    debits: &BTreeMap<String, Value>,
) -> bool {
    let Some(id) = case["case"].as_str() else {
        return false;
    };
    has_debit(id,case["settlement"].as_str(),case["semantic"].as_str(),manifest,debits)
}
pub(crate) fn has_debit(id:&str,settlement:Option<&str>,semantic:Option<&str>,manifest:&Manifest,debits:&BTreeMap<String,Value>)->bool{
    let requires_payment = manifest.cases.iter().any(|c| c.id == id && !c.unsigned);
    if settlement==Some("USED")||(requires_payment && semantic==Some("PASSED")){
        settlement==Some("USED") && debits.contains_key(id)
    } else {
        true
    }
}

fn check_stop(stop: &CancellationToken) -> Result<()> {
    if stop.is_cancelled() {
        return Err(incomplete(
            "qualification cancelled, accepted calls remain reserved",
        ));
    }
    Ok(())
}

fn check_application(child: &mut Process, stop: &CancellationToken) -> Result<()> {
    check_stop(stop)?;
    ensure!(!child.exited()? && !child.fault.is_cancelled(), "application failed during qualification observation");
    Ok(())
}

// A store or registry read can outlive the wait that started it.
fn check_observation(child: &mut Process, deadline: Instant, stop: &CancellationToken) -> Result<()> {
    check_application(child, stop)?;
    if Instant::now() >= deadline {
        return Err(incomplete("qualification observation deadline reached"));
    }
    Ok(())
}

// Validate readiness after the evidence has been assembled. Facts about
// completed work and cleanup must remain recordable even after expiry.
fn record_observation(
    registry: &Registry,
    run: &str,
    kind: &str,
    detail: &Value,
    child: &mut Process,
    deadline: Instant,
    stop: &CancellationToken,
) -> Result<()> {
    check_observation(child, deadline, stop)?;
    registry.event(run, kind, detail, now()?)
}

async fn inventory(client: &mcp::Client, expected: &Value, limit: usize, deadline: Instant, stop: &CancellationToken) -> Result<()> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(incomplete("inventory cancelled")),
        _ = tokio::time::sleep_until(deadline) => Err(incomplete("inventory deadline exceeded")),
        result = client.check_inventory(expected,limit) => result,
    }
}

async fn ready(
    clients: &BTreeMap<String, mcp::Client>,
    snapshot: &Value,
    child: &mut Process,
    limit: usize,
    deadline: Instant,
    stop: &CancellationToken,
) -> Result<()> {
    for (name, client) in clients {
        loop {
            ensure!(
                !child.exited()? && !child.fault.is_cancelled(),
                "supervised child failed before readiness"
            );
            let ready = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return Err(incomplete("run deadline reached during startup")),
                _ = stop.cancelled() => return Err(incomplete("startup cancelled")),
                result = client.initialize() => result,
            };
            match ready {
                Ok(_) => break,
                Err(mcp::Failure::Transport { connect: true, .. }) => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                Err(e) => return Err(e).context("MCP initialization failed"),
            }
        }
        let expected = snapshot["inventory"]
            .as_array()
            .context("missing inventory")?
            .iter()
            .find(|i| i["server"] == *name)
            .context("missing prepared listener")?;
        inventory(client, expected, limit, deadline, stop).await?;
        check_observation(child, deadline, stop)?;
    }
    Ok(())
}

async fn execute(
    registry: &mut Registry,
    m: &Manifest,
    clients: &BTreeMap<String, mcp::Client>,
    child: &mut session::Application<'_>,
    deadline: Instant,
    stop: &CancellationToken,
    runtime: &mut Option<&mut crate::tor::session::Runtime>,
) -> Result<()> {
    let snapshot = prepare_execution(registry, m, clients, child, deadline, stop).await?;
    let execution = ExecutionContext {
        manifest: m,
        clients,
        snapshot: &snapshot,
        origin: Instant::now(),
        stop,
    };
    for phase in &m.phases {
        check_stop(stop)?;
        let Some(phase_deadline) = phase_deadline(m, phase, deadline)? else {
            continue;
        };
        if !phase.depends_on.is_empty()
            && !execution.prerequisites_ready(
                registry, phase, child.running()?, phase_deadline, deadline,
            ).await?
        {
            continue;
        }
        prepare_outage(
            registry, &execution, phase, phase_deadline, child.running()?, runtime,
        ).await?;
        let round_count = match &phase.scenario {
            Scenario::Lifecycle { rounds, .. } => rounds.len(),
            _ => 1,
        };
        for round_index in 0..round_count {
            execution
                .run_round(registry, phase, round_index, child, phase_deadline)
                .await?;
        }
        if matches!(&phase.scenario, Scenario::TorOutage { .. }) {
            let evidence = crate::tor::outage::results(registry, m, phase)?;
            record_observation(
                registry, &m.run_id, "tor_outage_qualified", &evidence,
                child.running()?, phase_deadline, stop,
            )?;
            runtime
                .as_mut()
                .context("owned runtime missing")?
                .outage_completed = true;
        }
    }
    if !m.start.pools.is_empty() {
        bootstrap::wait_evidence(
            registry,
            m,
            bootstrap::WaitScope::All,
            child.running()?,
            deadline,
            stop,
        )
        .await?;
    }
    Ok(())
}

struct ExecutionContext<'a> {
    manifest: &'a Manifest,
    clients: &'a BTreeMap<String, mcp::Client>,
    snapshot: &'a Value,
    origin: Instant,
    stop: &'a CancellationToken,
}

enum BatchOutcome {
    Continue,
    StopRound,
}

impl ExecutionContext<'_> {
    // Decide before starting rotation or stopping Tor. Reservation still
    // checks the evidence for each batch.
    async fn prerequisites_ready(
        &self,
        registry: &mut Registry,
        phase: &Phase,
        child: &mut Process,
        phase_deadline: Instant,
        run_deadline: Instant,
    ) -> Result<bool> {
        let m = self.manifest;
        let waited = if m.start.pools.is_empty() {
            bootstrap::WaitOutcome::Finished
        } else {
            bootstrap::wait_evidence(
                registry, m, bootstrap::WaitScope::Dependencies(phase),
                child, phase_deadline, self.stop,
            ).await?
        };
        let ready = matches!(waited, bootstrap::WaitOutcome::Finished)
            && registry.dependencies_ready(&m.run_id, &phase.id)?;
        check_observation(child, run_deadline, self.stop)?;
        if Instant::now() >= phase_deadline {
            diagnostic!(
                "phase {} skipped because its deadline passed while checking prerequisites",
                phase.id
            );
            return Ok(false);
        }
        if !ready {
            diagnostic!("phase {} skipped because prerequisites have not passed", phase.id);
        }
        Ok(ready)
    }

    async fn run_round(
        &self,
        registry: &mut Registry,
        phase: &Phase,
        round_index: usize,
        child: &mut session::Application<'_>,
        phase_deadline: Instant,
    ) -> Result<()> {
        check_stop(self.stop)?;
        let mut rotation = rotation::Controller::start(
            registry,
            self.manifest,
            (phase, round_index),
            child.running()?,
            phase_deadline,
            self.stop,
        )
        .await?;
        let batches = round_batches(phase, round_index);
        for ids in batches {
            match self
                .run_batch(registry, phase, &ids, &mut rotation, child, phase_deadline)
                .await?
            {
                BatchOutcome::Continue => {}
                BatchOutcome::StopRound => break,
            }
        }
        if let Some(controller) = rotation {
            if round_index == 0 && matches!(phase.scenario, Scenario::Lifecycle { .. }) {
                check_stop(self.stop)?;
                restart::perform(
                    registry,
                    self.manifest,
                    phase,
                    &controller,
                    child,
                    restart::Wait {
                        clients: self.clients,
                        snapshot: self.snapshot,
                        deadline: phase_deadline,
                        stop: self.stop,
                    },
                )
                .await?;
            }
            controller
                .finish(
                    registry,
                    self.manifest,
                    child.running()?,
                    phase_deadline,
                    self.stop,
                )
                .await?;
        }
        Ok(())
    }

    async fn run_batch(
        &self,
        registry: &mut Registry,
        phase: &Phase,
        ids: &[String],
        rotation: &mut Option<rotation::Controller>,
        child: &mut session::Application<'_>,
        phase_deadline: Instant,
    ) -> Result<BatchOutcome> {
        let m = self.manifest;
        let mut untouched = true;
        for id in ids {
            if registry.execution_state(&m.run_id, id)? != "UNATTEMPTED" {
                untouched = false;
                break;
            }
        }
        if !untouched {
            // No replay, even after a reservation/dispatch crash.
            return Ok(BatchOutcome::Continue);
        }
        check_application(child.running()?, self.stop)?;
        if Instant::now() >= phase_deadline {
            diagnostic!(
                "phase {} stopped before dispatch because its deadline passed",
                phase.id
            );
            return Ok(BatchOutcome::StopRound);
        }
        if let Some(controller) = rotation.as_ref() {
            ensure!(ids.len() == 1, "rotation dispatch must be sequential");
            controller.before_case(&ids[0])?;
        }
        let batch = format!("batch_{}", files::hash(ids.join(":")));
        // Refusal stops this round's batches, but the controller still finalizes.
        if let crate::registry::Reservation::Refused(reason) =
            registry.reserve_at(&m.run_id, &batch, ids, || {
                if Instant::now() >= phase_deadline || self.stop.is_cancelled() {
                    Ok(None)
                } else {
                    Ok(Some(now()?))
                }
            })?
        {
            check_stop(self.stop)?;
            diagnostic!("phase {} cannot dispatch: {reason}", phase.id);
            return Ok(BatchOutcome::StopRound);
        }
        let mut tasks = dispatch_batch(
            registry,
            m,
            ids,
            self.clients,
            child,
            (phase_deadline, self.origin),
            self.stop,
        )?;
        drain_batch(registry, m, &mut tasks).await?;
        check_stop(self.stop)?;
        if let Some(controller) = rotation.as_mut() {
            controller
                .after_case(
                    registry,
                    m,
                    &ids[0],
                    child.running()?,
                    phase_deadline,
                    self.stop,
                )
                .await?;
        }
        settle_batch(registry, m, phase, &batch, child, phase_deadline, self.stop).await?;
        Ok(BatchOutcome::Continue)
    }
}

fn round_batches(phase: &Phase, round_index: usize) -> Vec<Vec<String>> {
    match &phase.scenario {
        Scenario::Concurrency { batches } => batches.clone(),
        Scenario::Lifecycle { rounds, .. } => rounds[round_index]
            .depletion_cases
            .iter()
            .chain(&rounds[round_index].service_cases)
            .map(|id| vec![id.clone()])
            .collect(),
        _ => phase.cases.iter().map(|c| vec![c.clone()]).collect(),
    }
}

struct McpCompletion {
    id: String,
    result: Result<(Vec<u8>, bool), mcp::Failure>,
    began: Option<u128>,
    ended: u128,
    late: bool,
}

impl McpCompletion {
    fn capture(
        id: String,
        result: Result<(Vec<u8>, bool), mcp::Failure>,
        began: Option<u128>,
        origin: Instant,
        deadline: Instant,
    ) -> Self {
        // timeout_at may return a ready result after a long final poll.
        let finished = Instant::now();
        Self {
            id, result, began,
            ended: finished.duration_since(origin).as_millis(),
            late: finished >= deadline,
        }
    }
}

fn dispatch_batch(
    registry: &mut Registry,
    m: &Manifest,
    ids: &[String],
    clients: &BTreeMap<String, mcp::Client>,
    child: &mut session::Application<'_>,
    (phase_deadline, execution_origin): (Instant, Instant),
    stop: &CancellationToken,
) -> Result<tokio::task::JoinSet<McpCompletion>> {
    let mut tasks = tokio::task::JoinSet::new();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(ids.len()));
    for id in ids {
        let case = m
            .cases
            .iter()
            .find(|c| &c.id == id)
            .context("unknown reserved case")?
            .clone();
        registry.dispatching(&m.run_id, id)?;
        registry.event(
            &m.run_id,
            "mcp_dispatch_intent",
            &json!({"case":id,"server":case.server,"source":case.source}),
            now()?,
        )?;
        let client = clients[&case.server].clone();
        let barrier = barrier.clone();
        let limit = m.limits.result_bytes;
        let end = phase_deadline.min(Instant::now() + Duration::from_secs(m.limits.call_seconds));
        let stop = stop.clone();
        let fault = child.running()?.fault.clone();
        tasks.spawn(async move {
            let mut began = None;
            let result = tokio::select! {
                biased;
                _ = stop.cancelled() => Err(mcp::Failure::Request("case cancelled")),
                _ = fault.cancelled() => Err(mcp::Failure::Request("child output failure")),
                result = tokio::time::timeout_at(end, async {
                    barrier.wait().await;
                    if stop.is_cancelled() || fault.is_cancelled() {
                        return Err(mcp::Failure::Request("case closed before dispatch"));
                    }
                    if Instant::now() >= end {
                        return Err(mcp::Failure::Deadline);
                    }
                    began = Some(execution_origin.elapsed().as_millis());
                    client.call(&case.id, &case.tool, Value::Object(case.arguments), limit).await
                }) => result.unwrap_or(Err(mcp::Failure::Deadline)),
            };
            McpCompletion::capture(case.id, result, began, execution_origin, end)
        });
    }
    Ok(tasks)
}

async fn drain_batch(
    registry: &mut Registry,
    m: &Manifest,
    tasks: &mut tokio::task::JoinSet<McpCompletion>,
) -> Result<()> {
    let mut progress = tokio::time::interval(Duration::from_secs(15));
    progress.tick().await;
    let mut first_error = None;
    while !tasks.is_empty() {
        let result = tokio::select! {
            value = tasks.join_next() => value.context("missing MCP task result")?,
            _ = progress.tick() => {
                diagnostic!("qualification awaiting {} in-flight MCP calls within their deadlines; reservations remain held", tasks.len());
                continue;
            }
        };
        if let Err(error) = result.context("MCP driver task failed, reserved cases remain uncertain")
            .and_then(|completion| record_completion(registry, m, completion)) {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
pub(crate) fn record_expired_response(registry: &mut Registry, m: &Manifest, bytes: &[u8]) -> Result<()> {
    let end = Instant::now();
    let call = McpCompletion::capture("call".into(), Ok((bytes.to_vec(), true)), Some(0), end, end);
    record_completion(registry, m, call)
}

fn record_completion(
    registry: &mut Registry,
    m: &Manifest,
    McpCompletion { id, result, began, ended, late }: McpCompletion,
) -> Result<()> {
    let unsigned = m.cases.iter().find(|c| c.id == id).context("unknown case")?.unsigned;
    let (bytes, passed, failure) = match result {
        Ok((bytes, _)) if late => (Some(bytes), None, Some(mcp::Failure::Deadline)),
        Ok((bytes, passed)) => (Some(bytes), Some(passed), None),
        Err(error) => (None, None, Some(error)),
    };
    registry.record_result(&m.run_id, &id, bytes.as_deref(), passed, unsigned)?;
    if let Some(error) = failure {
        diagnostic!("case {id} incomplete: {error}");
        registry.event(
            &m.run_id,
            "mcp_failure",
            &json!({"case":id,"category":error.category(),"error":error.to_string()}),
            now()?,
        )?;
    }
    registry.event(&m.run_id, "mcp_finished", &json!({"case":id,"mcp_started_ms":began,"mcp_finished_ms":ended,"scope":"MCP request interval, not payment/signature interval"}), now()?)?;
    Ok(())
}

async fn settle_batch(
    registry: &mut Registry,
    m: &Manifest,
    phase: &Phase,
    batch: &str,
    child: &mut session::Application<'_>,
    phase_deadline: Instant,
    stop: &CancellationToken,
) -> Result<()> {
    if m.limits.post_batch_wait_ms > 0 && !matches!(phase.scenario, Scenario::TorOutage { .. }) {
        let wait = Duration::from_millis(m.limits.post_batch_wait_ms);
        if Instant::now() + wait > phase_deadline {
            return Err(incomplete(
                "post-batch wait cannot fit within remaining phase/run/window deadline",
            ));
        }
        diagnostic!(
            "qualification settling for {} ms after batch; no new API calls are dispatched",
            m.limits.post_batch_wait_ms
        );
        registry.event(
            &m.run_id,
            "post_batch_wait",
            &json!({"batch":batch,"milliseconds":m.limits.post_batch_wait_ms}),
            now()?,
        )?;
        let fault = child.running()?.fault.clone();
        tokio::select! {
            _ = stop.cancelled() => return Err(incomplete("post-batch wait cancelled")),
            _ = fault.cancelled() => anyhow::bail!("child evidence failed during post-batch wait"),
            _ = tokio::time::sleep_until(phase_deadline) => return Err(incomplete("post-batch deadline reached")),
            _ = tokio::time::sleep(wait) => {},
        }
        record_observation(
            registry, &m.run_id, "post_batch_wait_completed", &json!({"batch":batch}),
            child.running()?, phase_deadline, stop,
        )?;
    }
    if !m.start.pools.is_empty() {
        registry.observe_settlement(&m.run_id, false)?;
    }
    Ok(())
}
async fn prepare_execution(
    registry: &mut Registry,
    m: &Manifest,
    clients: &BTreeMap<String, mcp::Client>,
    child: &mut session::Application<'_>,
    deadline: Instant,
    stop: &CancellationToken,
)->Result<std::sync::Arc<Value>>{
    let pins=registry.pins(&m.run_id)?;
    let snapshot=child.bundle.snapshot.clone();
    ready(
        clients,
        &snapshot,
        child.running()?,
        m.limits.result_bytes,
        deadline,
        stop,
    )
    .await?;
    if matches!(m.start.mode, crate::manifest::StartMode::TreasuryOnly) && !m.start.pools.is_empty()
    {
        let state_dir = config_state(&pins.resolved_config)?;
        bootstrap::wait(
            registry,
            m,
            &state_dir,
            child.running()?,
            deadline.min(Instant::now() + Duration::from_secs(m.limits.phase_seconds)),
            stop,
        )
        .await?;
    }
    Ok(snapshot)
}

fn remaining_budget(wall: Duration, expires: u64, limit: u64) -> Duration {
    Duration::from_secs(expires)
        .saturating_sub(wall)
        .min(Duration::from_secs(limit))
}

fn execution_deadline(expires: u64, limit: u64) -> Result<(u64, Instant)> {
    // Sample the monotonic clock first so sampling cannot extend the window.
    let start = Instant::now();
    let wall = std::time::UNIX_EPOCH.elapsed()?;
    Ok((wall.as_secs(), start + remaining_budget(wall, expires, limit)))
}

fn phase_deadline(m: &Manifest, phase: &Phase, deadline: Instant) -> Result<Option<Instant>> {
    let window = m
        .windows
        .iter()
        .find(|w| w.id == phase.window)
        .context("phase window missing")?;
    let (time, end) = execution_deadline(window.not_after, m.limits.phase_seconds)?;
    if time < window.not_before {
        diagnostic!(
            "phase {} waiting_window; no daemon or automatic scheduling",
            phase.id
        );
        return Ok(None);
    }
    if time >= window.not_after {
        diagnostic!("phase {} expired_window; no calls dispatched", phase.id);
        return Ok(None);
    }
    Ok(Some(deadline.min(end)))
}

async fn prepare_outage(
    registry: &Registry,
    execution: &ExecutionContext<'_>,
    phase: &Phase,
    phase_deadline: Instant,
    child: &mut Process,
    runtime: &mut Option<&mut crate::tor::session::Runtime>,
) -> Result<()> {
    let m = execution.manifest;
    let stop = execution.stop;
    if let Scenario::TorOutage { warm_case, .. } = &phase.scenario {
        ensure!(
            m.start.pools.is_empty(),
            "refusing Tor outage while a managed application is running; use a separate keyless deployment"
        );
        let warm = registry.response(&m.run_id, warm_case)?;
        ensure!(
            warm["result"]["isError"] != true,
            "warm help failed; refusing outage qualification"
        );
        check_observation(child, phase_deadline, stop)?;
        runtime.as_mut().context("Tor outage requires owned runtime")?.outage(phase_deadline).await?;
        for (name, client) in execution.clients {
            let expected = execution.snapshot["inventory"]
                .as_array()
                .context("inventory missing")?
                .iter()
                .find(|i| i["server"] == *name)
                .context("listener missing")?;
            inventory(client, expected, m.limits.result_bytes, phase_deadline, stop).await?;
        }
        record_observation(
            registry,
            &m.run_id,
            "tor_outage_started",
            &json!({"phase":phase.id,"socks_closed":true,"inventory_unchanged":true}),
            child, phase_deadline, stop,
        )?;
    }
    Ok(())
}
fn save_process(dir: &Path, e: &Evidence) -> Result<()> {
    for (label, output) in [("stdout", &e.stdout), ("stderr", &e.stderr)] {
        files::publish(&dir.join(format!("serve.{label}")), &output.bytes)?;
    }
    let record = json!({"pid":e.pid,"success":e.success,"exit_code":e.exit_code,"reason":e.reason,"forced_kill":e.forced_kill,"valid_output":e.valid_output(),
        "stdout":{"bytes":e.stdout.bytes.len(),"limit_exceeded":e.stdout.limit_exceeded,"read_error":e.stdout.read_error,"pipe_incomplete":e.stdout.pipe_incomplete},
        "stderr":{"bytes":e.stderr.bytes.len(),"limit_exceeded":e.stderr.limit_exceeded,"read_error":e.stderr.read_error,"pipe_incomplete":e.stderr.pipe_incomplete}});
    files::publish(
        &dir.join("serve.process.json"),
        &serde_json::to_vec_pretty(&record)?,
    )
}

// Copy only configured transport credentials/endpoints. Never inherit dotenv,
// wallet keys, proxy variables, or the parent's complete environment.
fn managed_environment(
    config: &MetaConfig,
    environment: &mut BTreeMap<String, String>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    let names = config.managed_transport_env()?;
    for (name, required) in names {
        ensure!(
            !environment.contains_key(name),
            "managed transport environment {name} collides with listener credentials"
        );
        match lookup(name) {
            Some(value) => {
                environment.insert(name.into(), value);
            }
            None => ensure!(!required, "missing managed transport environment {name}"),
        }
    }
    Ok(())
}

fn config_state(config: &Value) -> Result<std::path::PathBuf> {
    Ok(config["treasury"]["state_dir"]
        .as_str()
        .context("managed state directory missing")?
        .into())
}

pub(crate) fn funding_enabled(
    manifest: &Manifest,
    config: &MetaConfig,
    allow: bool,
) -> Result<bool> {
    ensure!(
        manifest.limits.new_funding_jobs == 0 || allow,
        "positive funding requires --allow-funding as well as reviewed registry authority"
    );
    let enabled = allow && manifest.limits.new_funding_jobs > 0;
    ensure!(
        !enabled
            || (!manifest.start.pools.is_empty()
                && config.funding.as_ref().is_some_and(|f| f.auto_fund)),
        "funding-enabled execution requires managed pools and auto_fund=true"
    );
    Ok(enabled)
}

#[cfg(test)]
mod environment_tests {
    use super::*;
    #[test]
    fn cancelled_before_start_has_no_dispatch_interval() {
        use crate::events::{McpFinished, object};
        let detail = json!({"case":"pending","mcp_started_ms":null,"mcp_finished_ms":3,"scope":"MCP"});
        let event: McpFinished = object(&detail.to_string()).unwrap();
        assert!(event.mcp_started_ms.is_none());
    }

    #[test]
    fn managed_child_receives_only_explicit_transport_environment() {
        let mut config: MetaConfig =
            toml::from_str(include_str!("../deployments/public-swap-demo.toml")).unwrap();
        // Explicit overrides are independent of the demo's default endpoints.
        let treasury = config.treasury.as_mut().unwrap();
        treasury.indexer_url_env = "TEST_INDEXER_URL".into();
        treasury.submission_url_env = "TEST_SUBMISSION_URL".into();
        let expected = std::collections::BTreeSet::from([
            treasury.indexer_url_env.clone(),
            treasury.submission_url_env.clone(),
            "BASE_RPC_URL".into(),
        ]);
        let funding = config.funding.as_mut().unwrap();
        funding.base_rpc_url_env = "BASE_RPC_URL".into();
        funding.base_rpc_fallback_url_envs = None;
        funding.near_api_key_env = None;
        funding.near_user_session_env = None;
        let mut environment = BTreeMap::new();
        managed_environment(&config, &mut environment, |_| Some("fixture-value".into())).unwrap();
        assert_eq!(
            environment
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            expected
        );
        assert!(!environment.contains_key("EVM_PRIVATE_KEY"));
        assert!(managed_environment(&config, &mut BTreeMap::new(), |_| None).is_err());
        let collision = config.treasury.as_ref().unwrap().indexer_url_env.clone();
        assert!(
            managed_environment(
                &config,
                &mut BTreeMap::from([(collision, "token".into())]),
                |_| Some("fixture-value".into())
            )
            .is_err()
        );
        let mut environment = BTreeMap::new();
        managed_environment(&config, &mut environment, |name| {
            (name != "BASE_RPC_URL").then(|| "endpoint".into())
        })
        .unwrap();
        assert!(!environment.contains_key("BASE_RPC_URL"));
    }
}

#[cfg(test)]
#[path = "execution_tests.rs"]
mod orchestration_tests;
