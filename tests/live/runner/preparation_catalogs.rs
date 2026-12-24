//! Catalog preparation through the same pinned executable used for serving.
use super::{Manifest, Pins, Plan, collect, files};
use crate::{
    manifest::{CatalogMode, Confinement, TorMode},
    process::Process,
    schema,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use x402_treazury::{
    build_identity::{self, BuildIdentity},
    catalog::Config,
    deployment::MetaConfig,
    discovery_relay::Policy,
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogPins {
    pub build: BuildIdentity,
    pub directory: PathBuf,
    pub files: BTreeMap<String, String>,
}
impl CatalogPins {
    pub fn verify(&self, m: &Manifest, pins: &Pins) -> Result<Value> {
        execution_contract(
            m,
            &pins.resolved_config,
            self.files.contains_key("client.sb"),
        )?;
        let (snapshot, _) = self.verify_catalogs(m, CaseUse::Execution)?;
        ensure!(
            files::hash_file(&m.binary)? == pins.binary_sha256,
            "prepared executable changed"
        );
        verify_build(&self.build, pins)?;
        Ok(snapshot)
    }
    /// Validate immutable retained evidence without granting permission to run a
    /// changed executable. Post-run observers may use a newer implementation.
    pub fn verify_archive(&self, m: &Manifest) -> Result<(Value, Value)> {
        self.verify_catalogs(m, CaseUse::Archive)
    }
    fn verify_catalogs(&self, m: &Manifest, usage: CaseUse) -> Result<(Value, Value)> {
        files::directory(&self.directory)?;
        ensure!(
            self.directory == m.evidence_dir.join(&m.run_id),
            "catalog evidence directory mismatch"
        );
        for required in [
            "snapshot.json",
            "deployment.toml",
            "build.json",
            "frozen-snapshot.json",
        ] {
            ensure!(
                self.files.contains_key(required),
                "missing prepared artifact {required}"
            );
        }
        for (name, hash) in &self.files {
            ensure!(
                !name.contains(['/', '\\']) && name != "." && name != "..",
                "invalid artifact name"
            );
            if !matches!(name.as_str(), "snapshot.json" | "frozen-snapshot.json") {
                ensure!(
                    files::hash_private(&self.directory.join(name))? == *hash,
                    "prepared artifact changed: {name}"
                );
            }
        }
        let snapshot = self.snapshot("snapshot.json")?;
        validate_cases(m, &snapshot, usage)?;
        let frozen = self.snapshot("frozen-snapshot.json")?;
        validate_cases(m, &frozen, usage)?;
        ensure!(
            snapshot["inventory"] == frozen["inventory"],
            "frozen catalog inventory changed"
        );
        Ok((snapshot, frozen))
    }
    pub fn snapshot(&self, name: &str) -> Result<Value> {
        Ok(x402_treazury::config_io::parse_json(&self.read(name, files::CATALOG_BYTES)?)?)
    }
    pub fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>> {
        let digest = self.files.get(name).context("missing prepared artifact")?;
        x402_treazury::qualification::read_prepared(&self.directory.join(name), digest, limit)
    }
}
// Mirror rmcp's private host_is_allowed for the numeric HTTP URL used by
// the runner. URL serialization omits port 80, even when explicitly set.
fn validate_listener(listener: x402_treazury::deployment::ListenerConfig) -> Result<()> {
    use axum::http::uri::Authority;
    use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;

    let listen = listener.listen;
    ensure!(
        listen.ip().is_loopback() && listen.port() != 0,
        "prepared listeners require fixed literal loopback addresses"
    );
    let hosts = listener
        .allowed_hosts
        .unwrap_or_else(|| StreamableHttpServerConfig::default().allowed_hosts);
    let ip = listen.ip().to_string();
    let port = (listen.port() != 80).then_some(listen.port());
    ensure!(
        listener.disable_host_check || hosts.is_empty() || hosts.iter().any(|entry| {
            let Ok(authority) = entry.parse::<Authority>() else {
                return entry == &ip;
            };
            authority.host().trim_matches(['[', ']']) == ip
                && (authority.port_u16().is_none() || authority.port_u16() == port)
        }),
        "listener Host policy excludes the runner's numeric loopback address"
    );
    Ok(())
}

fn execution_contract(m: &Manifest, config: &Value, confined: bool) -> Result<()> {
    ensure!(
        m.limits.result_bytes <= files::DOCUMENT_BYTES,
        "runner result_bytes exceeds supported {}-byte evidence limit",
        files::DOCUMENT_BYTES
    );
    ensure!(
        matches!(m.catalog.execution, CatalogMode::Frozen),
        "catalog runner requires frozen execution"
    );
    ensure!(
        (confined
            && m.network.tor_mode == TorMode::Owned
            && m.network.confinement == Confinement::MacosSandbox)
            || (!confined
                && m.network.tor_mode != TorMode::Owned
                && m.network.confinement == Confinement::None
                && !m.network.require_isolation_evidence),
        "owned Tor qualification requires the supervised confined command; cannot downgrade to proxy-only"
    );
    let managed = !m.start.pools.is_empty();
    ensure!(
        config["resolved_wallets"]
            .as_object()
            .context("missing wallets")?
            .values()
            .all(|w| w["mode"] == if managed { "zcash_rotation" } else { "static" }),
        "qualification cannot mix static and managed profiles"
    );
    ensure!(
        managed || (m.cases.iter().all(|c| c.unsigned) && config["funding"]["auto_fund"] != true),
        "unsigned preparation refuses payments/automatic funding"
    );
    let servers = config["servers"].as_object().context("missing servers")?;
    for server in servers.values() {
        ensure!(
            server["swap_control"].is_null(),
            "omit swap_control from qualification listeners"
        );
        ensure!(
            server["provider_management_local"] != true
                && server["provider_management_remote"] != true
                && server["raw_url_calls"] != true,
            "qualification refuses provider management and raw URL calls"
        );
        validate_listener(x402_treazury::config_io::decode_json(server)?)?;
    }
    if managed {
        let relay = x402_treazury::config_io::decode_json::<Option<Policy>>(&config["relay_fallback"])?;
        ensure!(
            !relay.is_some_and(|p| p.provider_metadata && p.has_method("GET")),
            "managed qualification with GET relays requires relay_fallback.provider_metadata=false"
        );
        ensure!(
            m.limits.new_funding_jobs == 0 || config["funding"]["auto_fund"] == true,
            "positive funding plan requires auto_fund=true"
        );
        ensure!(
            config["treasury"]["id"] == m.treasury_id,
            "managed qualification treasury differs"
        );
        ensure!(
            config["funding"]["confidentiality"] == "public",
            "managed qualification requires public swaps"
        );
    }
    Ok(())
}
fn verify_build(build: &BuildIdentity, pins: &Pins) -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let runner = build_identity::current();
    ensure!(
        build.version == 1 && build.qualification_protocol == 1,
        "unsupported executable qualification contract"
    );
    ensure!(
        build.source_sha256 == build_identity::inputs::source_hash(root)?
            && build.source_sha256 == runner.source_sha256,
        "executable or runner is stale against current compilation inputs; rebuild both"
    );
    ensure!(
        build.cargo_lock_sha256 == pins.cargo_lock_sha256
            && build.cargo_lock_sha256 == runner.cargo_lock_sha256,
        "executable/runner Cargo.lock mismatch"
    );
    ensure!(
        build.features == runner.features
            && build.target == runner.target
            && build.compiler == runner.compiler,
        "executable and runner features/target/compiler differ; rebuild together"
    );
    Ok(())
}
#[derive(Clone, Copy)]
enum CaseUse {
    Execution,
    Archive,
}
fn validate_cases(m: &Manifest, snapshot: &Value, usage: CaseUse) -> Result<()> {
    if snapshot.get("catalog_stages").is_some() {
        let sources = snapshot["sources"]
            .as_object()
            .context("missing catalog sources")?
            .keys()
            .cloned()
            .collect();
        crate::catalog_stages::project(snapshot, &sources, "inspection")?;
    }
    crate::tor::outage::validate(m, snapshot)?;
    ensure!(
        snapshot["version"] == 1,
        "unsupported catalog snapshot contract"
    );
    let inventory = snapshot["inventory"]
        .as_array()
        .context("missing inventory")?;
    for case in &m.cases {
        let listener = inventory
            .iter()
            .find(|s| s["server"] == case.server)
            .context("case listener missing from catalog")?;
        let tool = listener["tools"]
            .as_array()
            .context("missing tools")?
            .iter()
            .find(|t| t["source"] == case.source && t["name"] == case.tool)
            .with_context(|| {
                format!(
                    "case {} is not in its selected source/listener inventory",
                    case.id
                )
            })?;
        schema::validate(
            &tool["input_schema"],
            &Value::Object(case.arguments.clone()),
        )
        .with_context(|| format!("case {} arguments cannot be certified", case.id))?;
        if matches!(usage, CaseUse::Execution) && tool["help_url"].is_string() {
            ensure!(case.unsigned, "case {} must request help unsigned", case.id);
        }
        if case.help_cache.is_some() {
            ensure!(
                case.unsigned && tool["help_url"].as_str().is_some(),
                "help_cache requires an unsigned help-tool case"
            );
        }
    }
    Ok(())
}
async fn inspect(
    m: &Manifest,
    directory: &Path,
    label: &str,
    args: Vec<String>,
    deadline: Instant,
    profile: Option<&str>,
    stop: CancellationToken,
) -> Result<Vec<u8>> {
    ensure!(
        !stop.is_cancelled(),
        "catalog preparation cancelled before {label}"
    );
    eprintln!("qualification inspecting {label} through the pinned executable");
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .context("catalog preparation deadline exceeded")?;
    let child = Process::launch_confined(
        &m.binary,
        &args,
        &BTreeMap::new(),
        directory,
        files::CATALOG_BYTES,
        profile,
    )?;
    let evidence = child
        .wait(
            remaining,
            Duration::from_secs(m.limits.cleanup_seconds),
            stop.clone(),
        )
        .await?;
    files::publish_catalog(
        &directory.join(format!("{label}.stdout")),
        &evidence.stdout.bytes,
    )?;
    files::publish_catalog(
        &directory.join(format!("{label}.stderr")),
        &evidence.stderr.bytes,
    )?;
    let record = serde_json::json!({"pid":evidence.pid,"exit_code":evidence.exit_code,"success":evidence.success,
        "forced_kill":evidence.forced_kill,"reason":evidence.reason,"valid_output":evidence.valid_output(),
        "stdout_bytes":evidence.stdout.bytes.len(),"stderr_bytes":evidence.stderr.bytes.len(),
        "stdout_limit_exceeded":evidence.stdout.limit_exceeded,"stderr_limit_exceeded":evidence.stderr.limit_exceeded,
        "stdout_read_error":evidence.stdout.read_error,"stderr_read_error":evidence.stderr.read_error,
        "stdout_pipe_incomplete":evidence.stdout.pipe_incomplete,"stderr_pipe_incomplete":evidence.stderr.pipe_incomplete});
    files::publish(
        &directory.join(format!("{label}.process.json")),
        &serde_json::to_vec_pretty(&record)?,
    )?;
    ensure!(
        evidence.success
            && evidence.valid_output()
            && !evidence.forced_kill
            && evidence.reason == "exited",
        "{label} inspection failed; private process evidence retained"
    );
    Ok(evidence.stdout.bytes)
}
async fn freeze_relays(
    config: &mut MetaConfig,
    original: &Path,
    directory: &Path,
    save: &mut impl FnMut(String, &[u8]) -> Result<()>,
) -> Result<()> {
    let Some(policy) = &mut config.relay_fallback else {
        return Ok(());
    };
    policy.resolve_paths(original)?;
    // One provider can occupy several positions or methods. Keep its shared identity.
    let mut saved = BTreeMap::<PathBuf, PathBuf>::new();
    for path in policy.relays.values_mut().flatten() {
        if let Some(existing) = saved.get(path) {
            *path = existing.clone();
            continue;
        }
        let (mut settings, schema) =
            x402_treazury::discovery_relay::qualification_bootstrap(path).await?;
        let index = saved.len();
        let catalog = format!("relay-{index}.json");
        let provider = format!("relay-{index}.toml");
        save(catalog.clone(), &schema)?;
        settings.spec = directory.join(catalog).to_string_lossy().into_owned();
        save(provider.clone(), toml::to_string(&settings)?.as_bytes())?;
        let frozen = directory.join(provider);
        saved.insert(path.clone(), frozen.clone());
        *path = frozen;
    }
    Ok(())
}

pub async fn collect_catalogs(m: &Manifest, state: &Path) -> Result<(Plan, Pins)> {
    collect_catalogs_confined(m, collect(m, state).await?, None, CancellationToken::new()).await
}
fn publish_artifact(directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = directory.join(name);
    if name == "deployment.toml" {
        files::publish(&path, bytes)
    } else {
        files::publish_catalog(&path, bytes)
    }
}

pub async fn collect_catalogs_confined(
    m: &Manifest,
    inputs: super::Inputs,
    profile: Option<&str>,
    stop: CancellationToken,
) -> Result<(Plan, Pins)> {
    eprintln!("qualification preparing binary/configuration provenance and frozen catalogs");
    let super::Inputs {
        plan,
        mut pins,
        mut deployment,
    } = inputs;
    execution_contract(m, &pins.resolved_config, profile.is_some())?;
    files::directory(&m.evidence_dir)?;
    let directory = m.evidence_dir.join(&m.run_id);
    files::create_dir(&directory)?; // Failed preparation evidence is never overwritten.
    let deadline = Instant::now() + Duration::from_secs(m.limits.run_seconds);
    let build: BuildIdentity = x402_treazury::config_io::parse_json(
        &inspect(
            m,
            &directory,
            "build",
            vec!["build-info".into()],
            deadline,
            profile,
            stop.clone(),
        )
        .await?,
    )?;
    verify_build(&build, &pins)?;
    // Preserve the original declaring paths and consume the settings already
    // resolved for planning, including inherited providers.
    for (id, source) in &mut deployment.sources {
        let settings: Config =
            x402_treazury::config_io::decode_json(&pins.resolved_config["sources"][id]["settings"])?;
        source.provider = toml::Table::try_from(settings)?;
    }
    let mut artifacts = BTreeMap::new();
    let mut save = |name: String, bytes: &[u8]| -> Result<()> {
        publish_artifact(&directory, &name, bytes)?;
        artifacts.insert(name, files::hash(bytes));
        Ok(())
    };
    freeze_relays(&mut deployment, &m.deployment, &directory, &mut save).await?;
    let inspection = toml::to_string(&deployment)?;
    save("inspection.toml".into(), inspection.as_bytes())?;
    let snapshot_args = |name: &str, text: &str| vec![
        "config".into(),
        "check".into(),
        "--config".into(),
        directory.join(name).to_string_lossy().into_owned(),
        "--qualification-snapshot".into(),
        "--qualification-config-sha256".into(),
        files::hash(text),
    ];
    let bytes = inspect(
        m,
        &directory,
        "catalog",
        snapshot_args("inspection.toml", &inspection),
        deadline,
        profile,
        stop.clone(),
    )
    .await?;
    let snapshot: Value = x402_treazury::config_io::parse_json(&bytes)?;
    validate_cases(m, &snapshot, CaseUse::Execution)?;
    let mut config: MetaConfig = x402_treazury::config_io::decode_json(&snapshot["deployment"])?;
    ensure!(
        config.servers.values().all(|s| !x402_treazury::discovery::policy::EndpointPolicy::from(s).any()),
        "qualification refuses provider management and raw URL calls"
    );
    if let Some(profile) = profile {
        save("client.sb".into(), profile.as_bytes())?;
    }
    save("build.json".into(), &serde_json::to_vec(&build)?)?;
    save("snapshot.json".into(), &bytes)?;
    for (name, source) in &mut config.sources {
        let recorded = &snapshot["sources"][name];
        let mut settings: Config = x402_treazury::config_io::decode_json(&recorded["settings"])?;
        let filename = format!("source-{name}.json");
        save(
            filename.clone(),
            &serde_json::to_vec(&recorded["document"])?,
        )?;
        settings.spec = directory.join(filename).to_string_lossy().into_owned();
        settings.base_url = Some(
            recorded["base_url"]
                .as_str()
                .context("missing resolved base URL")?
                .into(),
        );
        // Preserve authored descriptions and policy. No startup price probe
        // or runtime reconstruction changes the frozen expected inventory.
        source.provider = toml::Table::try_from(settings)?;
    }
    let text = toml::to_string(&config)?;
    save("deployment.toml".into(), text.as_bytes())?;
    let frozen = inspect(
        m,
        &directory,
        "frozen-catalog",
        snapshot_args("deployment.toml", &text),
        deadline,
        profile,
        stop.clone(),
    )
    .await?;
    let frozen_value: Value = x402_treazury::config_io::parse_json(&frozen)?;
    ensure!(
        snapshot["inventory"] == frozen_value["inventory"],
        "frozen catalog changed tool inventory"
    );
    for id in config.sources.keys() {
        ensure!(
            snapshot["sources"][id]["document"] == frozen_value["sources"][id]["document"],
            "frozen catalog changed source document"
        );
    }
    save("frozen-snapshot.json".into(), &frozen)?;
    ensure!(
        x402_treazury::deployment::Deployment::show_config(&m.deployment).await?
            == pins.resolved_config,
        "deployment configuration changed during catalog preparation"
    );
    pins.catalogs = Some(CatalogPins {
        build,
        directory,
        files: artifacts,
    });
    pins.qualification = "catalogs_prepared".into();
    pins.catalogs.as_ref().expect("just set").verify(m, &pins)?;
    Ok((plan, pins))
}

#[cfg(test)]
mod help_contract_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn cache_assertions_require_a_reviewed_unsigned_help_tool() {
        let mut m = crate::tests::manifest();
        m.cases[0].help_cache = Some(crate::help::ExpectedCache::Hit);
        let case = &m.cases[0];
        let mut snapshot = json!({"version":1,"inventory":[{"server":case.server,"tools":[{"source":case.source,"name":case.tool,"input_schema":{"type":"object"}}]}]});
        assert!(validate_cases(&m, &snapshot, CaseUse::Execution).is_err());
        snapshot["inventory"][0]["tools"][0]["help_url"] =
            json!("https://example.invalid/llms.txt");
        assert!(validate_cases(&m, &snapshot, CaseUse::Execution).is_err());
        m.cases[0].help_cache = None;
        validate_cases(&m, &snapshot, CaseUse::Archive).unwrap();
        assert!(validate_cases(&m, &snapshot, CaseUse::Execution).is_err());
        m.cases[0].unsigned = true;
        validate_cases(&m, &snapshot, CaseUse::Execution).unwrap();
        m.cases[0].help_cache = Some(crate::help::ExpectedCache::Hit);
        validate_cases(&m, &snapshot, CaseUse::Execution).unwrap();
    }
}

#[cfg(test)]
mod execution_contract_tests {
    use super::*;
    use serde_json::json;

    fn inputs(managed: bool) -> (Manifest, Value) {
        let mut m = crate::tests::manifest();
        if !managed {
            m.start.pools.clear();
            m.cases[0].unsigned = true;
        }
        let mode = if managed { "zcash_rotation" } else { "static" };
        let disabled = json!({
            "listen":"127.0.0.1:8765",
            "provider_management_local":false, "provider_management_remote":false,
            "raw_url_calls":false, "swap_control":null
        });
        let config = json!({
            "resolved_wallets":{"pool":{"mode":mode}},
            "treasury":{"id":m.treasury_id},
            "funding":{"confidentiality":"public"},
            "servers":{"main":disabled,"other":disabled}
        });
        (m, config)
    }

    #[test]
    fn preparation_respects_execution_document_limit() {
        let (mut m, config) = inputs(true);
        m.limits.result_bytes = files::DOCUMENT_BYTES;
        execution_contract(&m, &config, false).unwrap();
        m.limits.result_bytes += 1;
        assert!(execution_contract(&m, &config, false).is_err());
    }

    #[test]
    fn frozen_deployment_uses_the_execution_document_limit() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("artifacts");
        files::create_dir(&dir).unwrap();
        let bytes = vec![b' '; files::DOCUMENT_BYTES + 1];
        assert!(publish_artifact(&dir, "deployment.toml", &bytes).is_err());
        assert!(!dir.join("deployment.toml").exists());
        publish_artifact(&dir, "deployment.toml", &bytes[1..]).unwrap();
        publish_artifact(&dir, "snapshot.json", &bytes).unwrap();
    }

    #[test]
    fn managed_qualification_requires_metadata_get_relays_off() {
        let (m, mut config) = inputs(true);
        config["relay_fallback"] = json!({"relays":{"GET":[],"POST":["relay.toml"]}});
        execution_contract(&m, &config, false).unwrap();
        config["relay_fallback"]["relays"]["GET"] = json!(["relay.toml"]);
        assert!(execution_contract(&m, &config, false).is_err());

        let (unsigned, mut keyless) = inputs(false);
        keyless["relay_fallback"] = config["relay_fallback"].clone();
        execution_contract(&unsigned, &keyless, false).unwrap();
        config["relay_fallback"]["provider_metadata"] = json!(false);
        execution_contract(&m, &config, false).unwrap();
    }

    #[test]
    fn listener_must_accept_the_runners_numeric_host() {
        let (m, mut config) = inputs(true);
        for (listen, hosts, disabled, accepted) in [
            ("127.0.0.1:8765", json!(["localhost"]), false, false),
            ("127.0.0.1:8765", json!(["127.0.0.1:8764"]), false, false),
            ("127.0.0.1:8765", json!(["127.0.0.1:8765"]), false, true),
            ("127.0.0.1:80", json!(["127.0.0.1:80"]), false, false),
            ("127.0.0.2:8765", Value::Null, false, false),
            ("127.0.0.2:8765", Value::Null, true, true),
            ("127.0.0.2:8765", json!([]), false, true),
            ("127.0.0.2:8765", json!(["127.0.0.2"]), false, true),
            ("[::1]:8765", Value::Null, false, true),
            ("[::1]:8765", json!(["[::1]:8765"]), false, true),
            ("[::1]:8765", json!(["[::1]:8764"]), false, false),
            ("127.0.0.1:0", Value::Null, false, false),
            ("0.0.0.0:8765", Value::Null, true, false),
        ] {
            config["servers"]["other"] = json!({
                "listen":listen, "allowed_hosts":hosts, "disable_host_check":disabled
            });
            assert_eq!(execution_contract(&m, &config, false).is_ok(), accepted, "{listen} {hosts}");
        }
    }

    #[test]
    fn qualification_refuses_even_status_only_swap_control() {
        for managed in [false, true] {
            let (m, mut config) = inputs(managed);
            execution_contract(&m, &config, false).unwrap();
            for receive in [false, true] {
                config["servers"]["other"]["swap_control"] = json!({"receive":receive,"send":false});
                assert!(execution_contract(&m, &config, false).is_err());
            }
        }
    }

    #[test]
    fn qualification_requires_servers_and_rejects_each_execution_capability() {
        let (m, config) = inputs(true);
        execution_contract(&m, &config, false).unwrap();
        for listener in ["main", "other"] {
            for permission in ["provider_management_local", "provider_management_remote", "raw_url_calls"] {
                let mut changed = config.clone();
                changed["servers"][listener][permission] = json!(true);
                assert_eq!(execution_contract(&m, &changed, false).unwrap_err().to_string(),
                    "qualification refuses provider management and raw URL calls");
            }
        }
        let mut missing = config;
        missing.as_object_mut().unwrap().remove("servers");
        assert_eq!(execution_contract(&m, &missing, false).unwrap_err().to_string(), "missing servers");
    }
}
