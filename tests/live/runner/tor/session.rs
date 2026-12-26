//! Preparation and execution each supervise a separate Tor process.
use super::{audit, confinement, identities, owned::Tor};
use crate::{execution, files, manifest::Manifest, preparation, registry::Registry};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
pub struct Runtime {
    tor: Option<Tor>,
    events: Option<super::control::Observed>,
    digests: std::collections::BTreeMap<&'static str, String>,
    evidence: PathBuf,
    pub(crate) profile: String,
    socks: std::net::SocketAddr,
    pub outage_completed: bool,
    pub stop: tokio_util::sync::CancellationToken,
}
impl Runtime {
    async fn prepare(
        mut self,
        m: &Manifest,
        inputs: preparation::Inputs,
        registry: &mut Registry,
    ) -> Result<()> {
        let result = async {
            self.tor.as_mut().context("owned Tor missing")?.healthy()?;
            preparation::collect_catalogs_confined(
                m,
                inputs,
                Some(&self.profile),
                self.stop.clone(),
            )
            .await
        }
        .await;
        self.stop().await?;
        super::seal::complete(
            &self.evidence,
            self.events.as_ref().context("Tor events missing")?,
            None,
        )?;
        let (plan, pins) = result?;
        registry.prepare_with_stop(&plan, &pins, &self.stop)?;
        output!(
            "{}",
            serde_json::to_string_pretty(&json!({"version":1,"run":m.run_id,
            "status":"prepared","tor_isolation":"not_qualified","spending_authorized":false}))?
        );
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        if let Some(tor) = self.tor.take() {
            let (events, process) = tor.stop_observed(&self.evidence).await?;
            self.digests.insert("tor.process.json", process);
            self.events = Some(events);
        }
        ensure!(
            self.events.is_some(),
            "owned Tor shutdown evidence is incomplete"
        );
        Ok(())
    }
    pub async fn outage(&mut self, deadline: tokio::time::Instant) -> Result<()> {
        ensure!(
            self.tor.is_some(),
            "outage must stop this session's running owned Tor exactly once"
        );
        diagnostic!(
            "Tor outage qualification: deliberately stopping only the owned Tor; the MCP application stays running"
        );
        if self.stop.is_cancelled() || tokio::time::Instant::now() >= deadline {
            return Err(execution::incomplete("outage window closed"));
        }
        self.stop().await?;
        let closed = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Err(execution::incomplete("outage cancelled")),
            _ = tokio::time::sleep_until(deadline) => return Err(execution::incomplete("outage deadline exceeded")),
            result = x402_treazury::network::local_control(self.socks, Duration::from_secs(2)) => result,
        };
        match closed {
            Ok(_) => anyhow::bail!("owned SOCKS listener still accepts connections after shutdown"),
            Err(error) => ensure!(
                error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused),
                "SOCKS closure was not an explicit connection refusal: {error:#}"
            ),
        }
        let evidence = self.evidence.join("outage-egress");
        files::create_dir(&evidence)?;
        confinement::qualify_with_cancel(
            &std::env::current_exe()?.canonicalize()?,
            &self.profile,
            &evidence,
            self.stop.clone(),
            Some(deadline),
        )
        .await?;
        Ok(())
    }
}
#[cfg(test)]
pub(super) async fn cancel_during_shutdown(tor: Tor, evidence: &Path, socks: std::net::SocketAddr) {
    let stop = tokio_util::sync::CancellationToken::new();
    let mut runtime = Runtime {
        tor: Some(tor),
        events: None,
        digests: Default::default(),
        evidence: evidence.to_owned(),
        profile: String::new(),
        socks,
        outage_completed: false,
        stop: stop.clone(),
    };
    let (result, ()) = tokio::join!(biased;
        runtime.outage(tokio::time::Instant::now() + Duration::from_secs(60)),
        async { stop.cancel(); }
    );
    assert!(result.is_err());
    runtime.stop().await.unwrap();
    assert!(runtime.digests.contains_key("tor.process.json"));
    assert!(!evidence.join("outage-egress").exists());
}

pub async fn prepare(state: &Path, m: &Manifest) -> Result<u8> {
    supervise(state, m, false, true).await
}
pub async fn run(state: &Path, m: &Manifest, allow: bool) -> Result<u8> {
    supervise(state, m, allow, false).await
}
// Admission is checked before installing signals, opening the registry or launching Tor.
fn qualification_policy(m: &Manifest, allow: bool) -> Result<(bool, bool)> {
    m.validate()?;
    let inputs = m.inputs(true);
    inputs.validate_mode()?;
    let managed = !inputs.start.pools.is_empty();
    ensure!(
        m.limits.new_funding_jobs == 0 || allow,
        "positive Tor funding requires --allow-funding"
    );

    Ok((managed, inputs.outage))
}
fn qualification_scope(managed: bool, outage_qualified: bool) -> &'static str {
    if managed {
        "confined managed MCP, canonical debit evidence and Tor credential/destination separation; no claim of complete unlinkability"
    } else if outage_qualified {
        "unsigned discovery identities, confined MCP and stopped-Tor help cache; no payment or wallet isolation claim"
    } else {
        "unsigned discovery identities and confined MCP; no outage, payment or wallet isolation claim"
    }
}
enum Task {
    Prepare(Box<preparation::Inputs>),
    Run(preparation::VerifiedBundle),
}
impl Task {
    async fn execute_run(
        bundle: preparation::VerifiedBundle,
        runtime: &mut Runtime,
        registry: &mut Registry,
        m: &Manifest,
        state: &Path,
        allow: bool,
        expected: &mut Option<Expected>,
    ) -> Result<u8> {
        runtime
            .tor
            .as_mut()
            .context("owned Tor missing")?
            .healthy()?;
        let snapshot = bundle.snapshot.clone();
        let interval_scope = super::scope::Sessions::default();
        let map = identities::for_interval(
            m,
            &snapshot,
            state,
            |name| std::env::var(name).ok(),
            &[],
            false,
        )?;
        runtime.publish("identities.json", &map)?;
        runtime
            .tor
            .as_mut()
            .context("owned Tor missing")?
            .healthy()?;
        let execution =
            execution::run_owned_with_funding(registry, &m.run_id, runtime, bundle, allow).await;
        let report = registry.network_evidence(&m.run_id)?;
        let projection = interval_scope.project(m, &report)?;
        let map = identities::for_interval(
            &projection.manifest,
            &snapshot,
            state,
            |name| std::env::var(name).ok(),
            &projection.payments,
            false,
        )?;
        let scopes = super::http_scopes::from_report(&report, &projection.sessions)?;
        runtime.publish("identities-final.json", &map)?;
        runtime.publish("http-scopes.json", &scopes)?;
        *expected = Some(Expected {
            map,
            scopes,
            sessions: projection.sessions,
        });
        execution
    }

    async fn load(
        state: &Path,
        m: &Manifest,
        registry: &Registry,
        prepare_only: bool,
    ) -> Result<Self> {
        if !prepare_only {
            registry.require_unstarted(&m.run_id)?;
            ensure!(
                serde_json::to_value(registry.manifest(&m.run_id)?)? == serde_json::to_value(m)?,
                "registered manifest changed"
            );
        }
        if prepare_only {
            Ok(Self::Prepare(Box::new(
                preparation::collect(m, state).await?,
            )))
        } else {
            let (pins, digest) = registry.pins_with_digest(&m.run_id)?;
            let bundle = pins
                .catalogs
                .as_ref()
                .context("run requires prepare")?
                .verify_with_digest(m, &pins, digest)?;
            ensure!(
                bundle
                    .config
                    .treasury
                    .as_ref()
                    .context("missing treasury")?
                    .state_dir
                    .canonicalize()?
                    == state.canonicalize()?,
                "frozen treasury state mismatch"
            );
            Ok(Self::Run(bundle))
        }
    }
}
struct Expected {
    map: audit::Identities,
    scopes: Vec<x402_treazury::network::ScopeObservation>,
    sessions: std::collections::BTreeSet<String>,
}
impl Runtime {
    fn publish(&mut self, name: &'static str, value: &impl serde::Serialize) -> Result<()> {
        let raw = serde_json::to_vec_pretty(value)?;
        files::publish(&self.evidence.join(name), &raw)?;
        self.digests.insert(name, files::hash(raw));
        Ok(())
    }
    fn verify(&self, m: &Manifest, expected: Option<Expected>) -> Result<serde_json::Value> {
        let events = self.events.as_ref().context("Tor events missing")?;
        let expected = expected.context("Tor session evidence missing")?;
        ensure!(
            !expected.sessions.is_empty(),
            "Tor interval recorded no application sessions"
        );
        super::seal::publish(
            &self.evidence,
            &m.run_id,
            &expected.sessions,
            events,
            &self.digests,
        )?;
        audit::verify_with_scopes(&expected.map, &expected.scopes, &events.lines)
    }
}
pub(crate) fn open_interval(
    registry: &Registry,
    m: &Manifest,
    prepare_only: bool,
) -> Result<Option<(String, std::path::PathBuf)>> {
    if !prepare_only && !crate::execution::has_eligible_cases(registry, m)? {
        return Ok(None);
    }
    files::directory(&m.evidence_dir)
        .context("Tor evidence root must already exist and be owner-only")?;
    let interval = format!(
        "{}-tor-{}",
        m.run_id,
        if prepare_only { "prepare" } else { "run" }
    );
    let evidence = m.evidence_dir.join(&interval);
    files::create_dir(&evidence)?;
    Ok(Some((interval, evidence)))
}

fn supervise_exit_code(
    outcome: Option<u8>,
    isolation_ok: bool,
    outage_satisfied: bool,
    cancelled: bool,
) -> u8 {
    match outcome {
        Some(code @ (0 | 2 | 3)) if isolation_ok => {
            if cancelled || !outage_satisfied {
                3
            } else {
                code
            }
        }
        _ => 4,
    }
}

pub(crate) struct ConfinedTorLaunch<'a> {
    pub runner: &'a Path,
    pub tor_binary: &'a Path,
    pub state: &'a Path,
    pub evidence: &'a Path,
    pub policy: &'a x402_treazury::network::NetworkPolicy,
    pub socks_port: u16,
    pub mcp_ports: &'a [u16],
}

pub(crate) async fn launch_confined_tor(
    launch: ConfinedTorLaunch<'_>,
    stop: tokio_util::sync::CancellationToken,
) -> Result<(String, serde_json::Value, Tor)> {
    let profile = confinement::profile(launch.socks_port, launch.mcp_ports)?;
    files::publish(&launch.evidence.join("client.sb"), profile.as_bytes())?;
    let confine = confinement::qualify_with_cancel(
        launch.runner,
        &profile,
        launch.evidence,
        stop.clone(),
        None,
    )
    .await?;
    let data = launch.state.join("live-integration/tor-state");
    let tor = Tor::start_with_cancel(
        launch.tor_binary,
        &data,
        launch.evidence,
        launch.policy,
        stop,
    )
    .await?;
    Ok((profile, confine, tor))
}

async fn supervise(state: &Path, m: &Manifest, allow: bool, prepare_only: bool) -> Result<u8> {
    // Preparation never allocates or spends, regardless of declared future authority.
    let (managed, outage_required) = qualification_policy(m, allow || prepare_only)?;
    let signals = crate::process::StopSignals::install()?;
    let mut registry = Registry::open(state, false)?;
    let task = Task::load(state, m, &registry, prepare_only).await?;
    let deployment = match &task {
        Task::Prepare(i) => &i.deployment,
        Task::Run(b) => b.config.as_ref(),
    };
    let policy = deployment.network.clone();
    let socks =
        x402_treazury::qualification::contract::owned_socks(policy.socks_endpoint.as_ref())?;
    let ports: Vec<_> = deployment
        .servers
        .values()
        .map(|s| s.listen.port())
        .collect();
    let Some((interval, evidence)) = open_interval(&registry, m, prepare_only)? else {
        return crate::execution::summarize(&registry, m);
    };
    let runner = std::env::current_exe()?.canonicalize()?;
    let (profile, confine, tor) = launch_confined_tor(
        ConfinedTorLaunch {
            runner: &runner,
            tor_binary: m
                .network
                .tor_binary
                .as_deref()
                .context("Tor binary missing")?,
            state,
            evidence: &evidence,
            policy: &policy,
            socks_port: socks.port(),
            mcp_ports: &ports,
        },
        signals.stop.clone(),
    )
    .await?;
    let mut runtime = Runtime {
        digests: std::collections::BTreeMap::from([
            ("client.sb", files::hash(profile.as_bytes())),
            (
                "confinement.json",
                files::hash(serde_json::to_vec_pretty(&confine)?),
            ),
            ("tor-binary.sha256", files::hash(tor.binary.as_bytes())),
        ]),
        tor: Some(tor),
        events: None,
        evidence: evidence.clone(),
        profile,
        socks,
        outage_completed: false,
        stop: signals.stop.clone(),
    };
    let bundle = match task {
        Task::Run(bundle) => bundle,
        Task::Prepare(inputs) => {
            runtime.prepare(m, *inputs, &mut registry).await?;
            return Ok(0);
        }
    };
    let mut expected = None;
    let outcome = Task::execute_run(
        bundle, &mut runtime, &mut registry, m, state, allow, &mut expected,
    )
    .await;
    let stopped = runtime.stop().await;
    let isolation = stopped.and_then(|_| runtime.verify(m, expected));
    let exit_code = supervise_exit_code(
        outcome.as_ref().ok().copied(),
        isolation.is_ok(),
        !outage_required || runtime.outage_completed,
        signals.stop.is_cancelled(),
    );
    let qualification = qualification_label(exit_code);
    let result = json!({"version":1,"run":m.run_id,"tor_interval":interval,"resumed":false,"confinement":confine,
        "mcp_exit_code":outcome.as_ref().ok(),"isolation":isolation.as_ref().ok(),
        "outage":if runtime.outage_completed {"qualified"}else if outage_required {"incomplete"}else{"not_requested"},
        "qualification":qualification,
        "scope":qualification_scope(managed, outage_required && runtime.outage_completed)});
    files::publish(
        &evidence.join("qualification.json"),
        &serde_json::to_vec_pretty(&result)?,
    )?;
    if let Err(error) = outcome {
        diagnostic!(
            "Tor qualification execution failed: {}",
            crate::terminal_error(&error)
        );
    }
    if let Err(error) = isolation {
        diagnostic!(
            "Tor isolation evidence failed: {}",
            crate::terminal_error(&error)
        );
    }
    output!("{}", serde_json::to_string_pretty(&result)?);
    Ok(exit_code)
}

fn qualification_label(exit_code: u8) -> &'static str {
    match exit_code {
        0 => "qualified",
        2 => "failed",
        3 => "incomplete",
        _ => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Confinement, Scenario, TorMode};
    fn unsigned() -> Manifest {
        let mut m = crate::tests::manifest();
        m.start.pools.clear();
        m.phases[0].pools.clear();
        m.phases[0].scenario = Scenario::Unsigned {};
        m.cases[0].unsigned = true;
        m.cases[0].reserve_usdc = "0".into();
        m.network.tor_mode = TorMode::Owned;
        m.network.tor_binary = Some("/unused/tor".into());
        m.network.confinement = Confinement::MacosSandbox;
        m.network.require_isolation_evidence = true;
        m
    }
    #[test]
    fn supervise_exit_codes_distinguish_pass_semantic_failure_incomplete_and_fatal() {
        assert_eq!(supervise_exit_code(Some(0), true, true, false), 0);
        assert_eq!(supervise_exit_code(Some(2), true, true, false), 2);
        assert_eq!(supervise_exit_code(Some(3), true, true, false), 3);
        assert_eq!(supervise_exit_code(Some(0), true, false, false), 3);
        assert_eq!(supervise_exit_code(Some(2), true, false, false), 3);
        assert_eq!(supervise_exit_code(Some(2), true, true, true), 3);
        assert_eq!(supervise_exit_code(Some(0), false, true, false), 4);
        assert_eq!(supervise_exit_code(Some(2), false, true, false), 4);
        assert_eq!(supervise_exit_code(None, true, true, false), 4);
        assert_eq!(supervise_exit_code(None, true, true, true), 4);
        assert_eq!(supervise_exit_code(Some(4), true, true, true), 4);
        assert_eq!(supervise_exit_code(Some(4), true, false, false), 4);
    }

    #[test]
    fn unsigned_owned_tor_admits_without_forcing_outage() {
        let m = unsigned();
        assert_eq!(qualification_policy(&m, false).unwrap(), (false, false));
        let scope = qualification_scope(false, false);
        assert!(scope.contains("no outage, payment or wallet isolation claim"));
        assert!(!scope.contains("stopped-Tor help cache"));
        assert!(qualification_scope(false, true).contains("stopped-Tor help cache"));
    }
    #[test]
    fn optional_outage_does_not_relax_payment_or_confinement_admission() {
        let mut m = unsigned();
        m.cases[0].unsigned = false;
        m.cases[0].reserve_usdc = "0.02".into();
        assert!(qualification_policy(&m, false).is_err());
        let mut m = unsigned();
        m.network.confinement = Confinement::None;
        assert!(qualification_policy(&m, false).is_err());
        let mut m = unsigned();
        m.network.require_isolation_evidence = false;
        assert!(qualification_policy(&m, false).is_err());
        let mut m = unsigned();
        m.start.pools.push("pool".into());
        m.phases[0].scenario = Scenario::TorOutage {
            warm_case: "warm".into(),
            cached_case: "cached".into(),
            uncached_case: "uncached".into(),
        };
        assert!(
            qualification_policy(&m, false)
                .unwrap_err()
                .to_string()
                .contains("separate keyless deployment")
        );
        m.phases[0].scenario = Scenario::Unsigned {};
        m.limits.new_funding_jobs = 1;
        assert!(qualification_policy(&m, false).is_err());
        assert_eq!(qualification_policy(&m, true).unwrap(), (true, false));
    }

    #[test]
    fn qualification_label_maps_all_supervisor_exit_codes() {
        assert_eq!(qualification_label(0), "qualified");
        assert_eq!(qualification_label(2), "failed");
        assert_eq!(qualification_label(3), "incomplete");
        assert_eq!(qualification_label(4), "error");
        assert_eq!(qualification_label(1), "error");
    }
}
