//! Read-only recovery of already recorded payments. Never starts the application.
use crate::{
    files,
    process::{Process, StopSignals},
    registry::Registry,
    tor,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, time::Duration};
use x402_treazury::{
    network::{self, IsolationId, NetworkContext, NetworkPolicy},
    qualification::{receipt_expectation, state::QualificationState},
    rotation::{base::BaseRpc, config::FundingConfig, store},
};

/// Only verified archive fields needed for read-only chain observation. Retired
/// catalog/relay settings neither select RPC destinations nor grant authority.
#[derive(Deserialize)]
struct ObservationConfig {
    network: NetworkPolicy,
    funding: ArchivedBaseSettings,
}

#[derive(Serialize, Deserialize)]
struct ArchivedBaseSettings {
    #[serde(
        default,
        deserialize_with = "present_rpc_env",
        skip_serializing_if = "Option::is_none"
    )]
    base_rpc_url_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_rpc_fallback_url_envs: Option<Vec<String>>,
}
fn present_rpc_env<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}
impl ArchivedBaseSettings {
    fn config(self) -> Result<FundingConfig> {
        Ok(x402_treazury::config_io::decode_json(&serde_json::to_value(self)?)?)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    version: u32,
    policy: NetworkPolicy,
    rpc_digest: String,

    snapshot: QualificationState,
    candidates: Vec<Candidate>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    payment: Value,
    receipt: Value,
}

fn select(report: &Value, snapshot: &QualificationState) -> Result<Vec<Candidate>> {
    let events = report["runtime_events"]
        .as_array()
        .context("runtime evidence missing")?;
    let verified=crate::registry::by_attempt(events,"application_debit_verified")?;
    let receipts=crate::registry::by_attempt(events,"application_receipt")?;
    let mut candidates = Vec::new();
    for event in events.iter().filter(|e| e["kind"] == "application_payment") {
        let payment = &event["detail"];
        let id=payment["attempt_id"].as_str().context("payment attempt missing")?;
        if verified.contains_key(id){continue;}
        let Some(&receipt)=receipts.get(id) else{continue};
        if receipt["receipt"]["classification"] != "seller_success" {
            continue;
        }
        receipt_expectation(payment, receipt, snapshot)?;
        candidates.push(Candidate {
            payment: payment.clone(),
            receipt: receipt.clone(),
        });
    }
    ensure!(
        candidates.len() <= 10000,
        "receipt recovery exceeds 10000-candidate limit; no observations dispatched"
    );
    Ok(candidates)
}
// Only the confined child receives this packet. A fresh private nonce keeps
// the public digest from serving as a verifier for guessed endpoint tokens.
fn rpc_input(urls: &[String]) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&(uuid::Uuid::new_v4().to_string(), urls))?;
    ensure!(bytes.len() <= files::DOCUMENT_BYTES, "RPC input exceeds the 16 MiB document limit");
    Ok(bytes)
}

fn read_rpc_input(input: impl std::io::Read, digest: &str) -> Result<Vec<String>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    input.take(files::DOCUMENT_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= files::DOCUMENT_BYTES, "RPC input exceeds the 16 MiB document limit");
    ensure!(files::hash(&bytes) == digest, "receipt RPC input mismatch");
    let (_, urls): (String, Vec<String>) = x402_treazury::config_io::parse_json(&bytes)?;
    Ok(urls)
}

fn identities(task: &Task, urls: &[String]) -> Result<tor::audit::Identities> {
    let context = NetworkContext::new(task.policy.clone())?;
    let targets: std::collections::BTreeSet<String> = urls
        .iter()
        .map(|url| {
            let url = reqwest::Url::parse(url)?;
            Ok(format!(
                "{}:{}",
                url.host_str().context("RPC host missing")?,
                url.port_or_known_default().context("RPC port missing")?
            )
            .to_ascii_lowercase())
        })
        .collect::<Result<_>>()?;
    let mut map = tor::audit::Identities::new();
    for candidate in &task.candidates {
        let expected = receipt_expectation(&candidate.payment, &candidate.receipt, &task.snapshot)?;
        let address = expected.payer.to_string();
        let (user, password) = context.credentials(&IsolationId::evm(&address)?);
        map.insert(
            format!("payer_{}", files::hash(&address)),
            tor::audit::Identity {
                user,
                password,
                kind: "evm".into(),
                targets: targets.clone(),
                required: true,
                required_targets: Default::default(),
                permitted: true,
            },
        );
    }
    Ok(map)
}
/// Hidden subprocess entry point: receives public journal facts, no wallet key or registry handle.
pub async fn observe(path: &Path, digest: &str) -> Result<u8> {
    observe_with_input(path, digest, std::io::stdin()).await
}

async fn observe_with_input(path: &Path, digest: &str, input: impl std::io::Read) -> Result<u8> {
    let bytes = files::read_private(path)?;
    ensure!(files::hash(&bytes) == digest, "receipt task hash mismatch");
    let task: Task = x402_treazury::qualification::records::parse(&bytes)?;
    ensure!(
        task.version == 2 && task.candidates.len() <= 10000,
        "invalid receipt task version or 10000-candidate limit exceeded"
    );
    ensure!(
        task.policy.mode == network::Mode::Tor,
        "receipt observer requires Tor"
    );
    let urls = read_rpc_input(input, &task.rpc_digest)?;
    let expected = task
        .candidates
        .iter()
        .map(|c| receipt_expectation(&c.payment, &c.receipt, &task.snapshot))
        .collect::<Result<Vec<_>>>()?;
    let scopes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = scopes.clone();
    network::install_http_scope_observer(move |observation| {
        observed
            .lock()
            .expect("receipt scopes poisoned")
            .push(observation.clone());
        Ok(())
    })?;
    network::install(task.policy)?;
    let rpc = BaseRpc::with_fallbacks(&urls)?;
    let mut results = Vec::new();
    for (index, expected) in expected.iter().enumerate() {
        diagnostic!(
            "Read-only receipt observation {}/{}; no signing or paid requests",
            index + 1,
            task.candidates.len()
        );
        let result = match rpc.verify_transfer(expected).await {
            Ok(Some(proof)) => json!({"status":"verified","proof":proof}),
            Ok(None) => json!({"status":"pending"}),
            Err(error) => {
                json!({"status":"unavailable","reason":x402_treazury::rotation::base::safe_diagnostic(&error)})
            }
        };
        results.push(result);
    }
    output!(
        "{}",
        json!({"version":1,"task_sha256":digest,"results":results,"http_scopes":*scopes.lock().expect("receipt scopes poisoned")})
    );
    Ok(0)
}
fn validate_results(
    task: &Task,
    digest: &str,
    output: &Value,
    observation: &str,
) -> Result<Vec<Value>> {
    ensure!(
        output["version"] == 1 && output["task_sha256"] == digest,
        "receipt observation task mismatch"
    );
    let rows = output["results"]
        .as_array()
        .context("receipt results missing")?;
    ensure!(
        rows.len() == task.candidates.len(),
        "receipt observation incomplete"
    );
    let mut result = Vec::new();
    for (candidate, row) in task.candidates.iter().zip(rows) {
        let expected = receipt_expectation(&candidate.payment, &candidate.receipt, &task.snapshot)?;
        ensure!(
            matches!(
                row["status"].as_str(),
                Some("verified" | "pending" | "unavailable")
            ),
            "unknown receipt observation status"
        );
        if row["status"] == "verified" {
            let proof = &row["proof"];
            for (field, value) in [
                ("transaction", expected.transaction.to_string()),
                ("payer", expected.payer.to_string()),
                ("payee", expected.payee.to_string()),
                ("amount_atomic", expected.amount.to_string()),
                ("nonce", expected.nonce.to_string()),
            ] {
                ensure!(
                    proof[field] == value,
                    "receipt proof differs from journal: {field}"
                );
            }
            let _: alloy_primitives::B256 = proof["block_hash"]
                .as_str()
                .context("receipt proof block hash missing")?
                .parse()?;
            ensure!(
                proof["block_height"].as_u64().is_some(),
                "receipt proof block height missing"
            );
        } else {
            ensure!(
                row.get("proof").is_none(),
                "unverified result contains a proof"
            );
        }
        let mut event = row.clone();
        for field in ["case", "session", "attempt_id"] {
            event[field] = candidate.payment[field].clone();
        }
        event["producer"] = json!("read_only_receipt_observer");
        event["observation"] = json!(observation);
        result.push(event);
    }
    Ok(result)
}

fn publish_task(evidence: &Path, runner: &Path, run: &str, snapshot_hash: &str,
    task: &Task, expected: &tor::audit::Identities) -> Result<(String, [String; 5])> {
    let bytes = serde_json::to_vec(&task)?;
    let digest = files::hash(&bytes);
    let task_path = evidence.join("task.json");
    files::publish(&task_path, &bytes)?;
    files::publish(
        &evidence.join("identities.json"),
        &serde_json::to_vec_pretty(&expected)?,
    )?;
    files::publish(
        &evidence.join("observer.json"),
        &serde_json::to_vec_pretty(
            &json!({"version":1,"run":run,"binary_sha256":files::hash_file(runner)?,"catalog_snapshot_sha256":snapshot_hash,"task_sha256":digest,"read_only":true}),
        )?,
    )?;
    let args = [
                "observe-receipts".into(),
                "--task".into(),
                task_path.to_str().context("task path must be UTF8")?.into(),
                "--digest".into(),
                digest.clone(),
            ];
    Ok((digest, args))
}

pub async fn reconcile(state: &Path, run: &str, evidence: &Path) -> Result<u8> {
    let signals = StopSignals::install()?;
    let registry = Registry::open(state, false)?;
    let owner = files::lock(&state.join("owner.lock"))?;
    let manifest = registry.manifest(run)?;
    ensure!(
        manifest.network.tor_mode == crate::manifest::TorMode::Owned,
        "receipt recovery requires an owned-Tor run"
    );
    let pins = registry.pins(run)?;
    let catalogs = pins.catalogs.as_ref().context("catalog pins missing")?;
    let (archive, _) = catalogs.verify_archive(&manifest)?;
    let snapshot = store::qualification_state_owned(
        state,
        &owner,
        x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&manifest.treasury_id),
    )?;

    let config: ObservationConfig =
        x402_treazury::qualification::records::decode(&archive["deployment"])?;
    let funding = config.funding.config()?;
    let candidates = select(&registry.receipt_evidence_for_recovery(run)?, &snapshot)?;
    if candidates.is_empty() {
        output!("No unverified successful seller receipts to observe; no requests sent");
        return Ok(0);
    }
    let urls = funding.base_rpc_urls(|name| std::env::var(name).ok())?;
    let input = rpc_input(&urls)?;
    let task = Task {
        version: 2,
        policy: config.network,
        rpc_digest: files::hash(&input),

        snapshot,
        candidates,
    };
    ensure!(
        task.policy.mode == network::Mode::Tor,
        "receipt recovery requires Tor policy"
    );
    let expected = identities(&task, &urls)?;
    files::create_dir(evidence)?;
    let evidence = evidence.canonicalize()?;
    let runner = std::env::current_exe()?.canonicalize()?;
    let (digest, args) = publish_task(&evidence, &runner, run, &catalogs.files["snapshot.json"], &task, &expected)?;
    let profile = tor::confinement::profile(
        task.policy
            .socks_endpoint
            .as_ref()
            .context("SOCKS endpoint missing")?
            .tcp()
            .context("owned Tor requires a TCP SOCKS endpoint")?
            .1,
        &[],
    )?;
    files::publish(&evidence.join("client.sb"), profile.as_bytes())?;
    tor::confinement::qualify_with_cancel(&runner, &profile, &evidence, signals.stop.clone(), None)
        .await?;
    let tor = tor::owned::Tor::start_with_cancel(
        manifest
            .network
            .tor_binary
            .as_deref()
            .context("Tor binary missing")?,
        &state.join("live-integration/tor-state"),
        &evidence,
        &task.policy,
        signals.stop.clone(),
    )
    .await?;
    let outcome = async {
        let child = Process::launch_confined(
            &runner,
            &args,
            &BTreeMap::new(),
            &evidence,
            files::DOCUMENT_BYTES,
            Some(&profile),
            (&signals.stop,None),
        )?;
        let result = child
            .wait_with_input(
                &input,
                Duration::from_secs(900),
                Duration::from_secs(10),
                signals.stop.clone(),
            )
            .await?;
        files::publish(&evidence.join("observer.stdout"), &result.stdout.bytes)?;
        files::publish(&evidence.join("observer.stderr"), &result.stderr.bytes)?;
        files::publish(
            &evidence.join("observer.process.json"),
            &serde_json::to_vec_pretty(&result)?,
        )?;
        ensure!(
            result.completed_in_time()
                && !signals.stop.is_cancelled(),
            "receipt observer incomplete; no proofs imported, paid cases never replayed"
        );
        let output: Value = x402_treazury::config_io::parse_json(&result.stdout.bytes)?;
        let scopes: Vec<network::ScopeObservation> =
            x402_treazury::qualification::records::decode(&output["http_scopes"])?;
        let observations = validate_results(&task, &digest, &output, &digest)?;
        files::publish(
            &evidence.join("http-scopes.json"),
            &serde_json::to_vec_pretty(&scopes)?,
        )?;
        Ok((observations, scopes))
    }
    .await;
    // Always reap the owned Tor, including launch/parse/cancellation failures.
    let events = tor.stop(&evidence).await?;
    let (observations, scopes) = outcome?;
    let audit = tor::audit::verify_with_scopes(&expected, &scopes, &events)?;
    files::publish(
        &evidence.join("stream-audit.json"),
        &serde_json::to_vec_pretty(&audit)?,
    )?;
    ensure!(
        !signals.stop.is_cancelled(),
        "receipt observation cancelled; no proofs imported"
    );
    registry.record_receipt_observations(run, &observations, now()?)?;
    let verified = observations
        .iter()
        .filter(|e| e["status"] == "verified")
        .count();
    output!(
        "Read-only Tor receipt recovery: {verified}/{} canonical debits verified; no payments replayed or reservations released",
        observations.len()
    );
    Ok(if verified == observations.len() { 0 } else { 3 })
}
fn now() -> Result<i64> {
    Ok(i64::try_from(x402_treazury::rotation::base::now()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn receipt_task_rejection_drops_policy_input_after_digest_verification() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.json");
        let bytes = br#"{"version":1,"policy":{"mode":"PRIVATE_VALUE"},"urls":[],"snapshot":{},"candidates":[]}"#;
        std::io::Write::write_all(&mut files::create_file(&path).unwrap(), bytes).unwrap();
        let error = observe(&path, &files::hash(bytes)).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<x402_treazury::config_io::ParseError>(),
            Some(x402_treazury::config_io::ParseError::Json(_))
        ));
        assert!(!format!("{error:?} {}", x402_treazury::terminal_error(&error)).contains("PRIVATE_VALUE"));
        let positional = br#"[2,{"mode":"tor"},"digest",{},[]]"#;
        let positional_path = dir.path().join("positional.json");
        std::io::Write::write_all(&mut files::create_file(&positional_path).unwrap(), positional)
            .unwrap();
        let error = observe(&positional_path, &files::hash(positional))
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<x402_treazury::config_io::ParseError>(),
            Some(x402_treazury::config_io::ParseError::Json(_))
        ));
    }

    #[test]
    fn private_rpc_packet_binds_order_and_paths_without_saving_credentials() {
        let urls = vec!["https://a.example/PATH_MARKER?token=QUERY_MARKER".to_owned(),
                        "https://b.example/".to_owned()];
        let bytes = rpc_input(&urls).unwrap();
        let task = Task { version: 2, policy: NetworkPolicy::default(), rpc_digest: files::hash(&bytes),
                          candidates: vec![], snapshot: empty_snapshot(vec![]) };
        let public = serde_json::to_string(&task).unwrap();
        assert!(!public.contains("MARKER") && !public.contains("https://"));
        assert_ne!(rpc_input(&urls).unwrap(), bytes);
        assert_eq!(read_rpc_input(bytes.as_slice(), &task.rpc_digest).unwrap(), urls);
        let mut wrong = bytes;
        let start = wrong.iter().position(|byte| *byte == b'?').unwrap();
        wrong[start - 1] = b'X';
        let error = read_rpc_input(wrong.as_slice(), &task.rpc_digest).unwrap_err();
        assert!(!format!("{error:#}").contains("MARKER"));
        assert!(read_rpc_input(&[][..], &task.rpc_digest).is_err());
    }

    #[tokio::test]
    async fn rpc_evidence_excludes_secrets_on_launch_and_observer_failure() -> Result<()> {
        let urls = vec!["https://rpc.example/PATH_MARKER?key=QUERY_MARKER".to_owned()];
        let input = rpc_input(&urls)?;
        let (report, snapshot) = fixture();
        let task = Task { version: 2, policy: NetworkPolicy::default(), rpc_digest: files::hash(&input),
                          candidates: select(&report,&snapshot)?, snapshot };
        let expected = identities(&task, &urls)?;
        assert_eq!(expected.len(), 1);
        let payer = expected.values().next().unwrap();
        assert_eq!(payer.targets, ["rpc.example:443".to_owned()].into());
        assert_eq!(payer.kind, "evm");
        let other = rpc_input(&["https://wrong.example/PATH_MARKER?token=QUERY_MARKER".into()])?;
        assert!(read_rpc_input(other.as_slice(),&task.rpc_digest).is_err());
        let mut confined = task;
        confined.policy.mode = network::Mode::Tor;
        for exit in [None, Some(1), Some(0)] {
            let dir = tempfile::tempdir()?;
            let root = &dir.path().join("private"); files::create_dir(root)?;
            let (_, args) = publish_task(root, Path::new("/bin/sh"), "fixture", "snapshot", &confined, &expected)?;
            assert!(args.iter().all(|s| !s.contains("MARKER")));
            let error = observe_with_input(Path::new(&args[2]), &args[4], other.as_slice()).await.unwrap_err();
            assert_eq!(error.to_string(), "receipt RPC input mismatch");
            assert!(!x402_treazury::terminal_error(&error).contains("MARKER"));
            let stop = tokio_util::sync::CancellationToken::new();
            let binary = if exit.is_none() { root.join("missing") } else { "/bin/sh".into() };
            let child = Process::launch(&binary, &["-c".into(), format!("cat >/dev/null && exit {}", exit.unwrap_or(1))],
                &BTreeMap::new(), root, 1024, (&stop,None));
            match child {
                Ok(child) => {
                    let evidence = child.wait_with_input(&input,Duration::from_secs(5),Duration::from_secs(1),stop).await?;
                    assert_eq!(evidence.exit_code,exit);
                    files::publish(&root.join("observer.stdout"), &evidence.stdout.bytes)?;
                    files::publish(&root.join("observer.stderr"), &evidence.stderr.bytes)?;
                    files::publish(&root.join("observer.process.json"), &serde_json::to_vec(&evidence)?)?;
                }
                Err(error) => assert!(exit.is_none() && !format!("{error:#}").contains("MARKER")),
            }
            for entry in std::fs::read_dir(root)? {
                assert!(!std::fs::read_to_string(entry?.path())?.contains("MARKER"));
            }
        }
        Ok(())
    }

    #[test]
    fn archived_observation_reads_only_network_and_funding_without_live_config_aliases() {
        let network: NetworkPolicy = serde_json::from_value(json!({
            "mode":"tor", "socks_endpoint":"127.0.0.1:19050"
        }))
        .unwrap();
        let mut deployment = json!({"version":1,"servers":{},
            "network":network,"funding":{
                "base_rpc_url_env":"RECOVERY_RPC", "base_rpc_fallback_url_envs":[]
            }});
        assert!(
            serde_json::from_value::<x402_treazury::deployment::MetaConfig>(deployment.clone())
                .is_ok()
        );
        deployment["funding"]["base_confirmations"] = json!(19);
        for retired in [
            json!({"provider":"missing-provider.toml","serve":true}),
            json!({"fallbacks":{"GET":["missing-provider.toml"]},"api_requests":true}),
        ] {
            deployment["discovery_relay"] = retired;
            let original = deployment.clone();
            assert!(
                serde_json::from_value::<x402_treazury::deployment::MetaConfig>(deployment.clone())
                    .is_err()
            );
            let observed: ObservationConfig = serde_json::from_value(deployment.clone()).unwrap();
            assert_eq!(serde_json::to_value(observed.network).unwrap(), deployment["network"]);
            let funding = observed.funding.config().unwrap();
            assert_eq!(funding.base_rpc_url_env, "RECOVERY_RPC");
            assert_eq!(funding.base_rpc_fallback_url_envs, Some(vec![]));
            assert_eq!(
                funding.base_rpc_urls(|_| Some("https://rpc.example.com".into())).unwrap(),
                ["https://rpc.example.com"]
            );
            assert_eq!(deployment, original);
        }
        for field in ["network", "funding"] {
            let mut invalid = deployment.clone();
            invalid[field] = json!(false);
            assert!(serde_json::from_value::<ObservationConfig>(invalid).is_err());
            let mut missing = deployment.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<ObservationConfig>(missing).is_err());
        }
        for settings in [
            json!({"base_rpc_url_env":null}),
            json!({"base_rpc_url_env":true}),
            json!({"base_rpc_fallback_url_envs":"invalid"}),
        ] {
            let mut invalid = deployment.clone();
            invalid["funding"] = settings;
            assert!(serde_json::from_value::<ObservationConfig>(invalid).is_err());
        }
        let invalid: ArchivedBaseSettings = serde_json::from_value(json!({
            "base_rpc_url_env":"invalid environment name"
        })).unwrap();
        let mut lookups = 0;
        assert!(invalid.config().unwrap().base_rpc_urls(|_| {
            lookups += 1;
            None
        }).is_err());
        assert_eq!(lookups, 0, "invalid settings fail before environment lookup");
        let defaults: ArchivedBaseSettings = serde_json::from_value(json!({})).unwrap();
        let defaults = defaults.config().unwrap();
        assert_eq!(defaults.base_rpc_url_env, "BASE_RPC_URL");
        assert_eq!(defaults.base_rpc_fallback_url_envs, None);
    }

    fn empty_snapshot(
        attempts: Vec<x402_treazury::qualification::state::PaymentAttempt>,
    ) -> QualificationState {
        QualificationState {
            wallet_observations: Vec::new(),
            lifecycle: x402_treazury::qualification::state::LifecycleSnapshot {
                schema_version: 2,
                state_schema_version: 23,
                treasury_id: "treasury".into(),
                pools: Vec::new(),
                funding_jobs: Vec::new(),
                source_operations: Vec::new(),
                reserve_releases: Vec::new(),
            },
            treasury_status: x402_treazury::rotation::store::Status {
                schema_version: 2,
                state_schema_version: 23,
                treasury_id: "treasury".into(),
                birthday: 0,
                snapshot_revision: 1,
                pools: Vec::new(),
                sync: None,
                outgoing_pending: false,
                sync_complete: false,
                treasury_operations: Vec::new(),
                funding_jobs: Vec::new(),
                reserve_releases: Vec::new(),
            },
            payment_attempts: attempts,
            payment_resolutions: Vec::new(),
            source_preparations: Vec::new(),
            pending_source_operations: Vec::new(),
            unprepared_archives: Vec::new(),
        }
    }

    fn fixture() -> (Value, QualificationState) {
        let payment = json!({"case":"case","session":"session","attempt_id":"attempt","pool":"pool","wallet":"wallet","generation":0,"amount":"7","requirements_hash":"hash","address":format!("0x{:040x}",1)});
        let receipt = json!({"case":"case","session":"session","attempt_id":"attempt","receipt":{"classification":"seller_success","network":"eip155:8453","transaction":format!("0x{:064x}",2)}});
        let snapshot = empty_snapshot(vec![x402_treazury::qualification::state::PaymentAttempt {
            id: "attempt".into(),
            pool: "pool".into(),
            wallet: "wallet".into(),
            generation: 0,
            amount: "7".into(),
            requirements_hash: Some("hash".into()),
            state: "RESOLVED".into(),
            payer: Some(format!("0x{:040x}", 1)),
            payee: Some(format!("0x{:040x}", 3)),
            nonce: Some(format!("0x{:064x}", 4)),
            valid_after: None,
            valid_before: None,
        }]);
        (
            json!({"runtime_events":[{"kind":"application_payment","detail":payment},{"kind":"application_receipt","detail":receipt}]}),
            snapshot,
        )
    }
    #[test]
    fn selection_never_replays_verified_or_unsuccessful_receipts() {
        let (mut report, snapshot) = fixture();
        assert_eq!(select(&report, &snapshot).unwrap().len(), 1);
        report["runtime_events"][1]["detail"]["receipt"]["classification"] =
            json!("seller_failure");
        assert!(select(&report, &snapshot).unwrap().is_empty());
        let (mut report, snapshot) = fixture();
        report["runtime_events"]
            .as_array_mut()
            .unwrap()
            .push(json!({"kind":"application_debit_verified","detail":{"attempt_id":"attempt"}}));
        assert!(select(&report, &snapshot).unwrap().is_empty());
        let (mut report, snapshot) = fixture();
        let duplicate = report["runtime_events"][1].clone();
        report["runtime_events"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        assert!(select(&report, &snapshot).is_err());
    }
    #[test]
    fn recovered_proofs_must_match_task_and_journal_in_full() {
        let (report, snapshot) = fixture();
        let task = Task {
            version: 2,
            policy: NetworkPolicy::default(),
            rpc_digest: String::new(),

            candidates: select(&report, &snapshot).unwrap(),
            snapshot,
        };
        let expected = receipt_expectation(
            &task.candidates[0].payment,
            &task.candidates[0].receipt,
            &task.snapshot,
        )
        .unwrap();
        let output = json!({"version":1,"task_sha256":"digest","results":[{"status":"verified","proof":{"transaction":expected.transaction.to_string(),"payer":expected.payer.to_string(),"payee":expected.payee.to_string(),"amount_atomic":"7","nonce":expected.nonce.to_string(),"block_height":1,"block_hash":format!("0x{:064x}",5)}}]});
        let result = validate_results(&task, "digest", &output, "observation").unwrap();
        assert_eq!(result[0]["session"], "session");
        assert_eq!(result[0]["attempt_id"], "attempt");
        assert!(validate_results(&task, "other", &output, "observation").is_err());
        for field in [
            "transaction",
            "payer",
            "payee",
            "amount_atomic",
            "nonce",
            "block_hash",
            "block_height",
        ] {
            let mut wrong = output.clone();
            wrong["results"][0]["proof"][field] = Value::Null;
            assert!(
                validate_results(&task, "digest", &wrong, "observation").is_err(),
                "{field}"
            );
        }
        let mut wrong = output.clone();
        wrong["results"][0]["status"] = json!("pending");
        assert!(validate_results(&task, "digest", &wrong, "observation").is_err());
        wrong["results"][0].as_object_mut().unwrap().remove("proof");
        validate_results(&task, "digest", &wrong, "observation").unwrap();
        wrong["results"] = json!([]);
        assert!(validate_results(&task, "digest", &wrong, "observation").is_err());
    }
}
