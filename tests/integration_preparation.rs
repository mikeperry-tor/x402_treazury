//! Real executable, frozen offline catalogs, synthetic registry, no wallet credentials.
#![allow(dead_code, unused_imports)]
#[path = "support/tls.rs"]
mod tls;
use axum::serve::Listener as _;
use x402_treazury::network;
#[path = "support/capacity.rs"]
mod capacity_fixture;
#[path = "support/consume_reserve.rs"]
mod consume_reserve;
include!("live/runner/driver.rs");
#[path = "support/rpc_evidence.rs"]
mod rpc_evidence;
use serde_json::json;
use std::path::Path;
fn fixture(dir: &Path) -> (manifest::Manifest, std::path::PathBuf) {
    tls::install_trust();
    let state = dir.join("state");
    let store =
        x402_treazury::rotation::store::Store::create(&state, &dir.join("key"), 1, b"synthetic")
            .unwrap();
    let id = store.id().to_owned();
    drop(store);
    files::create_dir(&dir.join("evidence")).unwrap();
    std::fs::write(dir.join("spec.json"), json!({"paths":{"/read":{"get":{"parameters":[{"in":"query","name":"n","required":true,"schema":{"type":"integer","minimum":1}}]}}}}).to_string()).unwrap();
    std::fs::write(
        dir.join("deployment.toml"),
        format!(
            r#"version=1
[network]
trusted_ca_files=[{fixture_ca:?}]
[treasury]
id="{id}"
state_dir="state"
key_file="nonexistent-key"
indexer_url_env="ABSENT_INDEXER"
submission_url_env="ABSENT_SUBMISSION"
[wallets.test]
mode="static"
private_key_env="ABSENT_KEY"
[sources.api]
spec="spec.json"
base_url="https://example.invalid"
prefix="api"
[servers.main]
listen="127.0.0.1:18777"
sources=["api"]
wallet="test"
bearer_token_env="TOKEN"
"#,
            fixture_ca = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/ca.pem")
        ),
    )
    .unwrap();
    let m = serde_json::from_value(json!({
        "version":1,"run_id":"prepared","treasury_id":id,"deployment":dir.join("deployment.toml"),
        "binary":env!("CARGO_BIN_EXE_x402_treazury"),"evidence_dir":dir.join("evidence"),"registry_authorization":"reviewed",
        "start":{"mode":"funded_pools","pools":[]},
        "network":{"tor_mode":"direct","confinement":"none","require_isolation_evidence":false},
        "limits":{"total_test_budget_usdc":"0","new_funding_jobs":0,"max_in_flight":1,"run_seconds":60,"phase_seconds":30,"call_seconds":10,"cleanup_seconds":10,"result_bytes":10000},
        "catalog":{"execution":"frozen","record_live_discovery":true},
        "windows":[{"id":"now","not_before":1,"not_after":4102444800u64}],
        "cases":[{"id":"read","server":"main","source":"api","tool":"api_read","arguments":{"n":1},"reserve_usdc":"0","reviewed_read_only":true,"unsigned":true}],
        "phases":[{"id":"unsigned","window":"now","cases":["read"],"pools":[],"required":true,"scenario":{"kind":"unsigned"}}]
    })).unwrap();
    (m, state)
}
fn add_relay_fixture(m: &manifest::Manifest) -> std::io::Result<()> {
    let root = m.deployment.parent().unwrap();
    std::fs::write(
        root.join("relay.json"),
        r#"{"paths":{"/curl":{"post":{}}}}"#,
    )?;
    std::fs::write(
        root.join("base.toml"),
        "relay_format='curl'\nspec='relay.json'\nbase_url='https://relay.example.com'\n",
    )?;
    std::fs::write(root.join("relay.toml"), "extends='base.toml'")?;
    let mut config = std::fs::read_to_string(&m.deployment)?;
    config.push_str("\n[relay_fallback]\nprovider_metadata=false\napi_requests=true\nrelays.GET=['relay.toml']\nrelays.POST=['relay.toml']\n");
    std::fs::write(&m.deployment, config)
}

#[tokio::test]
async fn production_startup_preserves_inventory_without_endpoint_pricing_probes() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let price = Arc::new(AtomicBool::new(false));
    let offer = price.clone();
    let handler = axum::routing::get(move |request: axum::extract::Request| {
        let offer = offer.clone();
        let seen = seen.clone();
        async move {
            assert!(!request.headers().contains_key("payment-signature"));
            seen.fetch_add(1, Ordering::SeqCst);
            use axum::response::IntoResponse;
            use base64::Engine;
            if offer.load(Ordering::SeqCst) && request.uri().query().is_none() {
                let challenge=base64::engine::general_purpose::STANDARD.encode(json!({"accepts":[{"scheme":"exact","amount":"14000","asset":"USDC","network":"eip155:8453"}]}).to_string());
                (
                    axum::http::StatusCode::PAYMENT_REQUIRED,
                    [("payment-required", challenge)],
                    "unpaid",
                )
                    .into_response()
            } else {
                "free result".into_response()
            }
        }
    });
    let app = axum::Router::new()
        .route("/read", handler.clone())
        .route("/price", handler);
    let vendor = tls::listener().await;
    let base = format!("https://{}", vendor.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(vendor, app).await.unwrap() });
    for nonempty in [false, true] {
        price.store(nonempty, Ordering::SeqCst);
        let before = count.load(Ordering::SeqCst);
        let tmp = tempfile::tempdir().unwrap();
        let (m, state) = fixture(tmp.path());
        // Keep /read's required argument intact: startup must never probe it.
        // Even a free or challenge-returning argument-free route is never probed.
        let spec_path = tmp.path().join("spec.json");
        let mut spec: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&spec_path).unwrap()).unwrap();
        spec["paths"]["/price"] = json!({"get":{}});
        std::fs::write(spec_path, spec.to_string()).unwrap();
        let addr = ports::non_ephemeral_address().await;
        let text = std::fs::read_to_string(&m.deployment)
            .unwrap()
            .replace("https://example.invalid", &base)
            .replace("127.0.0.1:18777", &addr.to_string());
        std::fs::write(&m.deployment, text).unwrap();
        add_relay_fixture(&m).unwrap();
        let (plan, pins) = preparation::collect_catalogs(&m, &state).await.unwrap();
        // The registered application must have no dependency on the original relay files.
        std::fs::write(tmp.path().join("base.toml"), "invalid").unwrap();
        std::fs::write(tmp.path().join("relay.json"), "invalid").unwrap();
        let auth = registry::Authorization {
            version: 1,
            id: "reviewed".into(),
            treasury_id: m.treasury_id.clone(),
            cumulative_test_budget_usdc: "0".into(),
            cumulative_new_jobs: 0,
        };
        let mut r = registry::Registry::authorize(&state, &auth, 2).unwrap();
        r.prepare(&plan, &pins, 2).unwrap();
        drop(r);
        assert_eq!(execution::run(&state, &m.run_id).await.unwrap(), 0);
        let r = registry::Registry::open(&state, true).unwrap();
        let report = r.report(Some(&m.run_id), 3).unwrap();
        assert_eq!(report["catalog_stages"][0]["phase"], "initial_inspection");
        assert_eq!(report["catalog_stages"][0]["status"], "completed");
        assert_eq!(report["catalog_stages"][1]["phase"], "frozen_reload");
        assert_eq!(
            report["catalog_stages"][1]["sources"][0]["state"],
            "completed"
        );
        assert!(report.get("pricing_stages").is_none());
        assert_eq!(
            count.load(Ordering::SeqCst) - before,
            1,
            "only the reviewed argument-bearing API case may dispatch"
        );
        assert_eq!(report["api_reserved_atomic"], 0);
    }
    server.abort();
    let _ = server.await;
}
#[tokio::test]
async fn production_catalogs_are_frozen_validated_and_bound_to_registry() {
    let tmp = tempfile::tempdir().unwrap();
    let (m, state) = fixture(tmp.path());
    let (plan, pins) = preparation::collect_catalogs(&m, &state).await.unwrap();
    assert_eq!(pins.qualification, "catalogs_prepared");
    let artifacts = pins.catalogs.as_ref().unwrap();
    artifacts.verify(&m, &pins).unwrap();
    let mut observation_only = m.clone();
    observation_only.binary = tmp.path().join("old-executable-no-longer-installed");
    artifacts.verify_archive(&observation_only).unwrap();
    assert!(artifacts.verify(&observation_only, &pins).is_err());
    assert!(!tmp.path().join("nonexistent-key").exists());
    let auth = registry::Authorization {
        version: 1,
        id: "reviewed".into(),
        treasury_id: m.treasury_id.clone(),
        cumulative_test_budget_usdc: "0".into(),
        cumulative_new_jobs: 0,
    };
    let mut r = registry::Registry::authorize(&state, &auth, 2).unwrap();
    r.prepare(&plan, &pins, 2).unwrap();
    assert_eq!(
        r.report(Some(&m.run_id), 3).unwrap()["execution_available"],
        true
    );
    let deployment = artifacts.directory.join("deployment.toml");
    let original = files::read_private(&deployment).unwrap();
    std::fs::write(
        &deployment,
        [original.as_slice(), b"\n# changed\n"].concat(),
    )
    .unwrap();
    assert!(
        r.application_binding(
            &m.run_id,
            "changed",
            files::hash_private(&deployment).unwrap(),
            100
        )
        .is_err()
    );
    assert!(
        artifacts
            .read("deployment.toml", files::DOCUMENT_BYTES)
            .is_err()
    );
    r.require_unstarted(&m.run_id).unwrap();
    std::fs::write(deployment, original).unwrap();
    // Vendor changes after preparation do not change the frozen documents.
    std::fs::write(tmp.path().join("spec.json"), "{}").unwrap();
    artifacts.verify(&m, &pins).unwrap();
    std::fs::write(artifacts.directory.join("source-api.json"), "{}").unwrap();
    assert!(
        artifacts
            .verify(&m, &pins)
            .err()
            .expect("changed artifact accepted")
            .to_string()
            .contains("artifact changed")
    );
}
#[tokio::test]
async fn registered_child_rejects_changed_frozen_source_before_serving() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let (m, state) = fixture(tmp.path());
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let config = std::fs::read_to_string(&m.deployment)?
        .replace("127.0.0.1:18777", &listener.local_addr()?.to_string());
    std::fs::write(&m.deployment, config)?;
    add_relay_fixture(&m)?;
    let (mut registry, pins) = prepare_unsigned(&m, &state).await;
    let catalogs = pins.catalogs.unwrap();
    let now = i64::try_from(x402_treazury::rotation::base::now()?)?;
    let end = registry.begin_execution(&m.run_id, now)?;
    let binding = registry.application_binding(
        &m.run_id,
        "child",
        catalogs.files["deployment.toml"].clone(),
        end,
    )?;
    registry.event(&m.run_id, "application_session", &json!(binding), now)?;
    let directory = &catalogs.directory;
    files::publish(
        &directory.join("binding.json"),
        &serde_json::to_vec(&binding)?,
    )?;
    let snapshot = catalogs.snapshot("snapshot.json")?;
    let relays = &snapshot["deployment"]["relay_fallback"]["relays"];
    assert_eq!(relays["GET"], relays["POST"]);
    drop(listener);
    for name in ["source-api.json", "relay-0.toml", "relay-0.json"] {
        let path = directory.join(name);
        let original = catalogs.read(name, files::CATALOG_BYTES)?;
        let changed = if name.ends_with(".toml") {
            std::str::from_utf8(&original)?
                .replace("relay.example.com", "changed.example.com")
                .into_bytes()
        } else {
            [original.as_slice(), b" "].concat()
        };
        assert_ne!(changed, original);
        std::fs::write(&path, changed)?;
        let child = process::Process::launch(
            &m.binary,
            &[
                "serve",
                "--config",
                directory.join("deployment.toml").to_str().unwrap(),
                "--qualification-unsigned",
                "--qualification-parent-stdin",
                "--qualification-binding",
                "binding.json",
                "--qualification-no-new-funding",
            ]
            .map(String::from),
            &std::collections::BTreeMap::from([("TOKEN".into(), "fixture".into())]),
            directory,
            files::DOCUMENT_BYTES,
            (&tokio_util::sync::CancellationToken::new(), None),
        )?;
        let result = child
            .wait(
                std::time::Duration::from_secs(m.limits.call_seconds),
                std::time::Duration::from_secs(m.limits.cleanup_seconds),
                tokio_util::sync::CancellationToken::new(),
            )
            .await?;
        assert_eq!(result.reason, "exited");
        assert!(!result.success && result.valid_output() && !result.forced_kill);
        assert_eq!(registry.execution_state(&m.run_id, "read")?, "UNATTEMPTED");
        std::fs::write(&path, original)?;
    }
    Ok(())
}

#[tokio::test]
async fn catalog_inspection_uses_the_planned_provider_and_checks_the_private_copy()
-> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let (m, state) = fixture(tmp.path());
    let dir = tmp.path().join("provider");
    std::fs::create_dir(&dir)?;
    let provider = dir.join("source.toml");
    std::fs::write(&provider, "spec = '../spec.json'")?;
    let text = std::fs::read_to_string(&m.deployment)?
        .replace("spec=\"spec.json\"", "extends='provider/source.toml'");
    std::fs::write(&m.deployment, text)?;
    let inputs = preparation::collect(&m, &state).await?;
    // Change an inherited setting between planning and the first child.
    std::fs::write(&provider, "spec = 'missing.json'")?;
    let result = preparation::collect_catalogs_confined(
        &m,
        inputs,
        None,
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(result.is_err());
    let evidence = m.evidence_dir.join(&m.run_id);
    let snapshot: serde_json::Value =
        serde_json::from_slice(&files::read_private(&evidence.join("catalog.stdout"))?)?;
    assert!(snapshot["sources"]["api"]["document"]["paths"]["/read"].is_object());

    let copy = evidence.join("inspection.toml");
    let original = files::read_private(&copy)?;
    let changed = std::str::from_utf8(&original)?
        .replace("https://example.invalid", "https://changed.invalid");
    assert_ne!(original, changed.as_bytes());
    std::fs::write(&copy, changed)?;
    for (digest, success) in [
        (files::hash(&original), false),
        (files::hash_private(&copy)?, true),
    ] {
        let output = tokio::process::Command::new(&m.binary)
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
            .args(["config", "check", "--config"])
            .arg(&copy)
            .args([
                "--qualification-snapshot",
                "--qualification-config-sha256",
                &digest,
            ])
            .output()
            .await?;
        assert_eq!(output.status.success(), success);
        let snapshot: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        if !success {
            assert_eq!(snapshot["catalog_stages"], json!([]));
        }
    }
    Ok(())
}

#[tokio::test]
async fn filtered_tool_and_invalid_arguments_never_prepare() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut m, state) = fixture(tmp.path());
    m.cases[0].arguments.insert("n".into(), json!(0));
    assert!(
        format!(
            "{:#}",
            preparation::collect_catalogs(&m, &state)
                .await
                .err()
                .unwrap()
        )
        .contains("arguments cannot be certified")
    );
    m.run_id = "unknown".into();
    m.cases[0].tool = "api_missing".into();
    assert!(
        format!(
            "{:#}",
            preparation::collect_catalogs(&m, &state)
                .await
                .err()
                .unwrap()
        )
        .contains("not in its selected")
    );
}
#[tokio::test]
async fn build_info_is_credential_free_and_matches_compiled_library() {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .arg("build-info")
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    let identity: x402_treazury::build_identity::BuildIdentity =
        serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(identity, x402_treazury::build_identity::current());
    assert_eq!(identity.features.first().map(String::as_str), Some("zcash"));
}

#[tokio::test]
async fn runner_executes_concurrent_keyless_cases_once_and_retains_failures() {
    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::get,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let maximum = Arc::new(AtomicUsize::new(0));
    let prices = Arc::new(AtomicUsize::new(0));
    let seen = prices.clone();
    let mut app = Router::new()
        .route("/gone", get(|| async { StatusCode::GONE }))
        .route(
            "/prices",
            get(move || async move {
                seen.fetch_add(1, Ordering::SeqCst);
                "{}"
            }),
        );
    for (path, paid) in [("/read", false), ("/paid", true)] {
        let count = count.clone();
        let active = active.clone();
        let maximum = maximum.clone();
        app = app.route(
            path,
            get(move |headers: HeaderMap| {
                let count = count.clone();
                let active = active.clone();
                let maximum = maximum.clone();
                async move {
                    assert!(
                        !headers.contains_key("payment-signature")
                            && !headers.contains_key("x-payment")
                    );
                    count.fetch_add(1, Ordering::SeqCst);
                    let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(n, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    if paid {
                        (StatusCode::PAYMENT_REQUIRED, "payment needed").into_response()
                    } else {
                        "free response".into_response()
                    }
                }
            }),
        );
    }
    let vendor = tls::listener().await;
    let base = format!("https://{}", vendor.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(vendor, app).await.unwrap() });
    let cwd = std::env::current_dir().unwrap();
    let tmp = tempfile::tempdir_in(cwd.join("target")).unwrap();
    let (mut m, state) = fixture(tmp.path());
    let state = state.strip_prefix(&cwd).unwrap().to_path_buf();
    assert!(state.is_relative());
    let addr = ports::non_ephemeral_address().await;
    let text = std::fs::read_to_string(&m.deployment)
        .unwrap()
        .replace("https://example.invalid", &base)
        .replace("127.0.0.1:18777", &addr.to_string());
    let text =
        format!("{text}\n[sources.api.pricing]\nsource='{base}/prices'\nformat='x402-discovery'\n");
    std::fs::write(&m.deployment, text).unwrap();
    let spec_path = tmp.path().join("spec.json");
    let mut spec: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&spec_path).unwrap()).unwrap();
    spec["paths"]["/gone"] = json!({"get":{}});
    spec["paths"]["/paid"] = json!({"get":{}});
    std::fs::write(spec_path, spec.to_string()).unwrap();
    let mut case = m.cases[0].clone();
    case.id = "rejected".into();
    case.tool = "api_paid".into();
    case.arguments.clear();
    m.cases.push(case.clone());
    case.id = "removed".into();
    case.tool = "api_gone".into();
    m.cases.push(case);
    m.limits.max_in_flight = 3;
    m.phases[0].cases.push("removed".into());
    m.phases[0].cases.push("rejected".into());
    m.phases[0].scenario = manifest::Scenario::Concurrency {
        batches: vec![vec!["removed".into(), "read".into(), "rejected".into()]],
    };
    let (r, pins) = prepare_unsigned(&m, &state).await;
    let digest = pins.catalogs.unwrap().files["deployment.toml"].clone();
    let binding = r
        .application_binding(&m.run_id, "path_check", digest, 100)
        .unwrap();
    assert_eq!(
        binding.registry,
        state
            .join("live-integration/registry.sqlite")
            .canonicalize()
            .unwrap()
    );
    drop(r);
    assert_eq!(execution::run(&state, &m.run_id).await.unwrap(), 2);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(maximum.load(Ordering::SeqCst), 2);
    // A final unsigned 410 cannot refresh a frozen source or fetch new prices.
    assert_eq!(prices.load(Ordering::SeqCst), 0);
    assert!(
        execution::run(&state, &m.run_id)
            .await
            .unwrap_err()
            .to_string()
            .contains("observation only")
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let r = registry::Registry::open(&state, true).unwrap();
    let report = r.report(Some(&m.run_id), 3).unwrap();
    assert!(
        report["cases"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["execution"] == "COMPLETED" && c["settlement"] == "NOT_SIGNED")
    );
    assert_eq!(report["api_reserved_atomic"], 0);
    assert_eq!(r.application_evidence(&m.run_id).unwrap()["claims"], 3);
    // Simulate lost evidence between reports, outside the owner's snapshot.
    drop(r);
    let db = rusqlite::Connection::open(state.join("live-integration/registry.sqlite")).unwrap();
    db.execute("DELETE FROM events WHERE kind='application_finished'", [])
        .unwrap();
    drop(db);
    let r = registry::Registry::open(&state, true).unwrap();
    assert!(
        r.application_evidence(&m.run_id)
            .unwrap_err()
            .to_string()
            .contains("lacks application completion")
    );
    server.abort();
}

#[tokio::test]
async fn runner_response_limit_and_timeout_are_visible_and_never_replayed() {
    use axum::{Router, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let a = count.clone();
    let b = count.clone();
    let app = Router::new()
        .route(
            "/read",
            get(move || {
                let a = a.clone();
                async move {
                    a.fetch_add(1, Ordering::SeqCst);
                    "x".repeat(4000)
                }
            }),
        )
        .route(
            "/slow",
            get(move || {
                let b = b.clone();
                async move {
                    b.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    "slow"
                }
            }),
        );
    let vendor = tls::listener().await;
    let base = format!("https://{}", vendor.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(vendor, app).await.unwrap() });
    let tmp = tempfile::tempdir().unwrap();
    let (mut m, state) = fixture(tmp.path());
    let addr = ports::non_ephemeral_address().await;
    let text = std::fs::read_to_string(&m.deployment)
        .unwrap()
        .replace("https://example.invalid", &base)
        .replace("127.0.0.1:18777", &addr.to_string());
    std::fs::write(&m.deployment, text).unwrap();
    let spec_path = tmp.path().join("spec.json");
    let mut spec: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&spec_path).unwrap()).unwrap();
    spec["paths"]["/slow"] = json!({"get":{}});
    std::fs::write(spec_path, spec.to_string()).unwrap();
    let mut c = m.cases[0].clone();
    c.id = "slow".into();
    c.tool = "api_slow".into();
    c.arguments.clear();
    m.cases.push(c);
    m.phases[0].cases.push("slow".into());
    m.limits.result_bytes = 2000;
    m.limits.call_seconds = 1;
    let (registry, pins) = prepare_unsigned(&m, &state).await;
    drop(registry);
    assert_eq!(execution::run(&state, &m.run_id).await.unwrap(), 3);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let r = registry::Registry::open(&state, true).unwrap();
    let report = r.report(Some(&m.run_id), 3).unwrap();
    assert!(
        report["cases"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["execution"] == "TRANSPORT_UNCERTAIN" && c["settlement"] == "NOT_SIGNED")
    );
    let events = report["runtime_events"].to_string();
    assert!(events.contains("result_bytes=2000"));
    assert!(events.contains("mcp_transport_timeout") || events.contains("case_deadline"));
    drop(r);
    assert!(
        execution::run(&state, &m.run_id)
            .await
            .unwrap_err()
            .to_string()
            .contains("observation only")
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let sessions: Vec<_> = std::fs::read_dir(pins.catalogs.unwrap().directory)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("session-")
        })
        .collect();
    assert_eq!(sessions.len(), 1);
    assert!(sessions[0].join("results.json").exists());
    server.abort();
}

/// Explicit offline fixture materialization for the unsigned live-Tor acceptance.
/// This creates an empty synthetic treasury, not an address to fund or a wallet.
#[test]
#[ignore = "opt-in fixture writer; requires TREAZURY_M4_FIXTURE_DIR, performs no network calls"]
fn prepare_real_tor_qualification_fixture() {
    let root = std::path::PathBuf::from(
        std::env::var_os("TREAZURY_M4_FIXTURE_DIR").expect("set a new absolute fixture directory"),
    );
    assert!(root.is_absolute());
    files::create_dir(&root).unwrap();
    let (mut m, state) = fixture(&root);
    let deployment = format!(
        r#"version=1
[treasury]
id="{treasury_id}"
state_dir="state"
key_file="nonexistent-key"
indexer_url_env="ABSENT_INDEXER"
submission_url_env="ABSENT_SUBMISSION"
[network]
mode="tor"
socks_endpoint="127.0.0.1:19950"
isolation_namespace="m4_{}"
[wallets.test]
mode="static"
private_key_env="ABSENT_KEY"
[sources.trace]
spec="spec.json"
base_url="https://www.cloudflare.com"
prefix="trace"
help_url="https://www.cloudflare.com/cdn-cgi/trace"
[sources.tor]
spec="spec.json"
base_url="https://www.torproject.org"
prefix="tor"
allow_http1=true
help_url="https://www.torproject.org/"
[sources.fresh]
spec="spec.json"
base_url="https://www.cloudflare.com"
prefix="fresh"
help_url="https://www.cloudflare.com/cdn-cgi/trace?treazury_qualification=uncached"
[sources.catalog]
spec="https://api.exa.ai/openapi.json"
base_url="https://api.exa.ai"
prefix="exa"
[servers.main]
listen="127.0.0.1:19877"
sources=["trace","tor","fresh","catalog"]
wallet="test"
bearer_token_env="TOKEN"
"#,
        uuid::Uuid::new_v4().simple(),
        treasury_id = m.treasury_id
    );
    std::fs::write(&m.deployment, deployment).unwrap();
    m.run_id = "unsigned_tor".into();
    m.network.tor_mode = manifest::TorMode::Owned;
    m.network.confinement = manifest::Confinement::MacosSandbox;
    m.network.require_isolation_evidence = true;
    m.network.tor_binary = Some("/Applications/Tor Browser.app/Contents/MacOS/Tor/tor".into());
    m.limits.run_seconds = 600;
    m.limits.phase_seconds = 300;
    m.limits.call_seconds = 240;
    m.limits.result_bytes = 1024 * 1024;
    m.limits.cleanup_seconds = 20;
    let template = m.cases[0].clone();
    m.cases = [
        ("warm", "trace"),
        ("second", "tor"),
        ("cached", "trace"),
        ("uncached", "fresh"),
    ]
    .iter()
    .map(|(id, source)| {
        let mut c = template.clone();
        c.id = (*id).into();
        c.source = (*source).into();
        c.tool = format!("{source}_help");
        c.arguments.clear();
        c
    })
    .collect();
    m.phases[0].id = "connected".into();
    m.phases[0].cases = vec!["warm".into(), "second".into()];
    let mut outage = m.phases[0].clone();
    outage.id = "outage".into();
    outage.depends_on = vec!["connected".into()];
    outage.cases = vec!["cached".into(), "uncached".into()];
    outage.scenario = manifest::Scenario::TorOutage {
        warm_case: "warm".into(),
        cached_case: "cached".into(),
        uncached_case: "uncached".into(),
    };
    m.phases.push(outage);
    let auth = registry::Authorization {
        version: 1,
        id: "reviewed".into(),
        treasury_id: m.treasury_id.clone(),
        cumulative_test_budget_usdc: "0".into(),
        cumulative_new_jobs: 0,
    };
    drop(
        registry::Registry::authorize(
            &state,
            &auth,
            x402_treazury::rotation::base::now().unwrap() as i64,
        )
        .unwrap(),
    );
    files::publish(
        &root.join("run.toml"),
        toml::to_string_pretty(&m).unwrap().as_bytes(),
    )
    .unwrap();
    println!(
        "Unsigned fixture ready at {}; no live requests performed; never fund this synthetic state",
        root.display()
    );
}

#[test]
fn unsigned_identity_export_keeps_retained_and_replacement_wallets_unpermitted() {
    identity_fixture_child("unsigned_identity_child");
}
fn identity_fixture_child(name: &str) {
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .args(["--ignored", "--exact", name, "--nocapture"])
        .output()
        .unwrap();
    crate::exact::assert_passed(&result);
}
#[test]
#[ignore = "isolated network owner; invoked by parent"]
fn unsigned_identity_child() {
    let tmp = tempfile::tempdir().unwrap();
    let (m, state) = fixture(tmp.path());
    let mut store = x402_treazury::rotation::store::Store::open(
        &state,
        &tmp.path().join("key"),
        &m.treasury_id,
    )
    .unwrap();
    let pool = crate::capacity_fixture::declare_and_allocate!(
        store,
        "history",
        crate::capacity_fixture::two_reserves("1"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )
    .unwrap();
    for address in &store.status().unwrap().pools[0].addresses {
        rpc_evidence::credit(&mut store, &address.id, "1000000", 13).unwrap();
    }
    store = consume_reserve::consume_and_replace(store, &state, &tmp.path().join("key"), &pool);
    drop(store);
    std::fs::remove_file(tmp.path().join("key")).unwrap();
    let snapshot = json!({"deployment":{"network":{"mode":"tor","socks_endpoint":"127.0.0.1:19950","isolation_namespace":"identity-test"}},"sources":{"api":{"settings":{"spec":"https://catalog.example/openapi.json","help_url":"https://docs.example/llms.txt","base_url":"https://api.example"},"base_url":"https://api.example"}},"inventory":[{"server":"main","tools":[{"source":"api","name":"api_read","path":"/read"}]}]});
    let map = tor::identities::unsigned_map(&m, &snapshot, &state).unwrap();
    assert_eq!(map.values().filter(|v| v.kind == "evm").count(), 3);
    assert_eq!(map.values().filter(|v| v.kind == "discovery").count(), 3);
    assert!(
        map.values()
            .any(|v| v.targets.contains("docs.example:443") && !v.required)
    );
    assert!(
        map.values()
            .any(|v| v.targets.contains("catalog.example:443") && v.required)
    );
    let (label, wallet) = map.iter().find(|(_, v)| v.kind == "evm").unwrap();
    assert!(!wallet.permitted && !wallet.required);
    let subset = std::collections::BTreeMap::from([(label.clone(), wallet.clone())]);
    assert_eq!(
        tor::audit::verify(&subset, &[]).unwrap()["identities"][label]["status"],
        "not_observed"
    );
    let event = format!(
        "650 STREAM 1 NEW 0 api.example:443 SOCKS_USERNAME={} SOCKS_PASSWORD={}",
        wallet.user, wallet.password
    );
    assert!(
        tor::audit::verify(&subset, &[event])
            .unwrap_err()
            .to_string()
            .contains("not permitted")
    );
    let mut with_rpc = snapshot.clone();
    with_rpc["deployment"]["funding"] = json!({});
    let rpc_map = tor::identities::unsigned_map(&m, &with_rpc, &state).unwrap();
    assert_eq!(
        rpc_map
            .values()
            .filter(|v| v.kind == "discovery" && !v.permitted && !v.required)
            .count(),
        3
    );
    with_rpc["deployment"]["funding"]["base_rpc_url_env"] = json!("CUSTOM_RPC_NOT_IN_CHILD_ENV");
    assert!(tor::identities::unsigned_map(&m, &with_rpc, &state).is_err());
    let mut wrong = m.clone();
    wrong.treasury_id = uuid::Uuid::new_v4().to_string();
    assert!(tor::identities::unsigned_map(&wrong, &snapshot, &state).is_err());
}

#[test]
fn tor_audit_allows_multiple_circuits_per_identity_without_requiring_unused_history() {
    use std::collections::{BTreeMap, BTreeSet};
    let ids = BTreeMap::from([
        (
            "wallet".into(),
            tor::audit::Identity {
                user: "u".into(),
                password: "w".into(),
                kind: "evm".into(),
                targets: BTreeSet::new(),
                required: true,
                required_targets: Default::default(),
                permitted: true,
            },
        ),
        (
            "historical".into(),
            tor::audit::Identity {
                user: "u".into(),
                password: "old".into(),
                kind: "evm".into(),
                targets: BTreeSet::new(),
                required: false,
                required_targets: Default::default(),
                permitted: false,
            },
        ),
    ]);
    let events = vec![
        "650 STREAM 1 NEW 0 one.example:443 SOCKS_USERNAME=u SOCKS_PASSWORD=w".into(),
        "650 STREAM 1 SUCCEEDED 8 192.0.2.1:443".into(),
        "650 STREAM 2 NEW 0 two.example:443 SOCKS_USERNAME=u SOCKS_PASSWORD=w".into(),
        "650 STREAM 2 SUCCEEDED 9 192.0.2.2:443".into(),
    ];
    let result = tor::audit::verify(&ids, &events).unwrap();
    assert_eq!(result["identities"]["wallet"]["circuits"], 2);
    assert_eq!(result["identities"]["historical"]["status"], "not_observed");
}

#[test]
fn outage_catalog_validation_rejects_different_caches_and_prewarmed_fresh_urls() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut m, _state) = fixture(tmp.path());
    for id in ["cached", "fresh"] {
        let mut case = m.cases[0].clone();
        case.id = id.into();
        if id == "fresh" {
            case.tool = "api_fresh".into();
        }
        m.cases.push(case);
    }
    let mut phase = m.phases[0].clone();
    phase.scenario = manifest::Scenario::TorOutage {
        warm_case: "read".into(),
        cached_case: "cached".into(),
        uncached_case: "fresh".into(),
    };
    m.phases.push(phase);
    let snapshot = json!({"inventory":[{"server":"main","tools":[{"source":"api","name":"api_read","help_url":"https://docs.example/warm"},{"source":"api","name":"api_fresh","help_url":"https://docs.example/fresh"}]}]});
    tor::outage::validate(&m, &snapshot).unwrap();
    let mut bad = m.clone();
    bad.cases[1].server = "another_listener".into();
    assert!(tor::outage::validate(&bad, &snapshot).is_err());
    let mut bad = snapshot.clone();
    bad["inventory"][0]["tools"][1]["help_url"] = json!("https://docs.example/warm");
    assert!(tor::outage::validate(&m, &bad).is_err());
    let mut bad = snapshot.clone();
    bad["inventory"][0]["tools"][1]["help_url"] = json!(null);
    assert!(tor::outage::validate(&m, &bad).is_err());
    let mut bad = m.clone();
    let mut extra = bad.cases[2].clone();
    extra.id = "earlier_fresh".into();
    bad.cases.push(extra);
    assert!(tor::outage::validate(&bad, &snapshot).is_err());
}

#[tokio::test]
async fn managed_tor_map_preserves_wallet_scope_and_requires_paid_provider_destination() {
    identity_fixture_child("managed_identity_child");
}
#[tokio::test]
#[ignore = "isolated network owner; invoked by parent"]
async fn managed_identity_child() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut m, state) = fixture(tmp.path());
    m.start.pools = vec!["alpha".into()];
    m.cases[0].unsigned = false;
    let mut store = x402_treazury::rotation::store::Store::open(
        &state,
        &tmp.path().join("key"),
        &m.treasury_id,
    )
    .unwrap();
    let alpha = crate::capacity_fixture::declare_and_allocate!(
        store,
        "alpha",
        crate::capacity_fixture::two_reserves("1"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )
    .unwrap();
    crate::capacity_fixture::declare_and_allocate!(
        store,
        "beta",
        crate::capacity_fixture::two_reserves("1"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )
    .unwrap();
    let wallets = store
        .status()
        .unwrap()
        .pools
        .into_iter()
        .find(|p| p.name == "alpha")
        .unwrap()
        .addresses;
    for wallet in &wallets {
        rpc_evidence::credit(&mut store, &wallet.id, "1000000", 13).unwrap();
    }
    // Exercise the real snapshot shape. `config show` has extra resolved fields
    // which are intentionally absent from the configuration used for execution.
    let deployment = format!(
        r#"version=1
[network]
mode="tor"
socks_endpoint="127.0.0.1:19950"
isolation_namespace="managed-map"
[treasury]
id="{}"
state_dir="state"
key_file="key"
indexer_url_env="INDEXER"
submission_url_env="SUBMISSION"
[funding]
auto_fund=false
confidentiality="public"
[wallets.alpha]
mode="zcash_rotation"
reserves={{small={{funding_amount_usdc="1"}}}}
max_api_payment_usdc="1"
[wallets.beta]
mode="zcash_rotation"
reserves={{small={{funding_amount_usdc="1"}}}}
max_api_payment_usdc="1"
[sources.api]
spec="spec.json"
base_url="https://api.example"
prefix="api"
wallet="alpha"
[sources.other]
spec="spec.json"
base_url="https://other.example"
prefix="other"
wallet="beta"
[servers.main]
listen="127.0.0.1:18777"
sources=["api","other"]
bearer_token_env="TOKEN"
"#,
        m.treasury_id
    );
    std::fs::write(&m.deployment, deployment).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .args(["config", "check"])
        .arg("--config")
        .arg(&m.deployment)
        .arg("--qualification-snapshot")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshot: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(snapshot["deployment"].get("resolved_wallets").is_none());
    assert!(snapshot["deployment"].get("wallet_bindings").is_none());
    let lookup = |name: &str| match name {
        "INDEXER" => Some("https://indexer.example".into()),
        "SUBMISSION" => Some("https://submission.example".into()),
        _ => None,
    };
    let before = tor::identities::managed_map(&m, &snapshot, &state, lookup, &[]).unwrap();
    let mut wrong_bindings = snapshot.clone();
    wrong_bindings["inventory"][0]["wallet_bindings"]["api"]["wallet"] = json!("beta");
    assert!(tor::identities::managed_map(&m, &wrong_bindings, &state, lookup, &[]).is_err());
    assert_eq!(before.values().filter(|i| i.kind == "evm").count(), 4);
    store = consume_reserve::consume_and_replace(store, &state, &tmp.path().join("key"), &alpha);
    drop(store);
    std::fs::remove_file(tmp.path().join("key")).unwrap();
    let payment =
        json!({"case":"read","pool":alpha,"wallet":wallets[0].id,"address":wallets[0].address});
    let after = tor::identities::managed_map(
        &m,
        &snapshot,
        &state,
        lookup,
        std::slice::from_ref(&payment),
    )
    .unwrap();
    assert_eq!(after.values().filter(|i| i.kind == "evm").count(), 5);
    for (label, old) in &before {
        assert_eq!(
            (&old.user, &old.password),
            (&after[label].user, &after[label].password)
        );
    }
    for (label, identity) in after.iter().filter(|(_, i)| i.kind == "evm") {
        assert!(identity.permitted);
        if label.starts_with("evm_alpha_") {
            assert!(identity.targets.contains("api.example:443"));
            assert!(!identity.targets.contains("other.example:443"));
        } else {
            assert!(identity.targets.contains("other.example:443"));
            assert!(!identity.targets.contains("api.example:443"));
        }
    }
    let (label, wallet) = after
        .iter()
        .find(|(_, i)| i.kind == "evm" && i.required)
        .unwrap();
    assert!(wallet.required_targets.contains("api.example:443"));
    let subset = std::collections::BTreeMap::from([(label.clone(), wallet.clone())]);
    let events = |host: &str| {
        vec![
            format!(
                "650 STREAM 1 NEW 0 {host} SOCKS_USERNAME={} SOCKS_PASSWORD={}",
                wallet.user, wallet.password
            ),
            "650 STREAM 1 SUCCEEDED 1 192.0.2.1:443".into(),
        ]
    };
    assert!(tor::audit::verify(&subset, &events("indexer.example:443")).is_err());
    tor::audit::verify(&subset, &events("api.example:443")).unwrap();
    assert!(tor::audit::verify(&subset, &events("other.example:443")).is_err());
    let mut wrong = payment;
    wrong["address"] = json!("0x0000000000000000000000000000000000000000");
    assert!(tor::identities::managed_map(&m, &snapshot, &state, lookup, &[wrong]).is_err());
}

#[tokio::test]
async fn large_catalog_evidence_preserves_full_documents_without_raising_result_limits() {
    let tmp = tempfile::tempdir().unwrap();
    let (m, state) = fixture(tmp.path());
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(tmp.path().join("spec.json")).unwrap()).unwrap();
    document["paths"]["/read"]["get"]["responses"] = json!({
        "200":{"description":"x".repeat(files::DOCUMENT_BYTES + 1)}
    });
    std::fs::write(
        tmp.path().join("spec.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    let (_, pins) = preparation::collect_catalogs(&m, &state).await.unwrap();
    let artifacts = pins.catalogs.as_ref().unwrap();
    artifacts.verify(&m, &pins).unwrap();
    for name in ["snapshot.json", "frozen-snapshot.json"] {
        let path = artifacts.directory.join(name);
        // Normal result/document reads retain their smaller explicit bound.
        let error = files::read(&path).unwrap_err().to_string();
        assert!(error.contains("16777216 byte limit"));
        let snapshot = artifacts.snapshot(name).unwrap();
        assert_eq!(snapshot["sources"]["api"]["document"], document);
    }
    let frozen: serde_json::Value = serde_json::from_slice(
        &artifacts
            .read("source-api.json", files::CATALOG_BYTES)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(frozen, document);
    assert_eq!(m.limits.result_bytes, 10000);
}

#[tokio::test]
async fn production_wallet_sync_failure_is_not_reported_as_absent_funds() {
    let dir = tempfile::tempdir().unwrap();
    let treasury = x402_treazury::treasury::Treasury::create(
        dir.path().join("state"),
        dir.path().join("key"),
        2_000_000,
        None,
    )
    .await
    .unwrap();
    let id = treasury.status().await.unwrap().treasury_id;
    treasury.close().await.unwrap();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    let app = axum::Router::new().fallback(move || {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async { axum::http::StatusCode::SERVICE_UNAVAILABLE }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let config = dir.path().join("readiness.toml");
    std::fs::write(
        &config,
        format!(
            r#"version=1
servers={{}}
[treasury]
id="{id}"
state_dir="state"
key_file="key"
indexer_url_env="INDEXER"
submission_url_env="ABSENT_SUBMISSION"
[sources.unused]
spec="missing.json"
"#
        ),
    )
    .unwrap();
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
            .kill_on_drop(true)
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
            .env("INDEXER", &endpoint)
            .args(["wallet", "sync", "--json", "--config"])
            .arg(&config)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!output.status.success());
    let reported: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        reported["observations"]["zec"],
        serde_json::json!({
            "status":"failed", "attempted":1, "completed":0, "failed":1,
            "error":"indexer_tip_failed",
        })
    );
    assert_eq!(
        reported["observations"]["usdc"],
        serde_json::json!({
            "status":"inapplicable", "attempted":0, "completed":0, "failed":0,
        })
    );
    let state = &reported["state"];
    assert_eq!(state["treasury_id"], id);
    assert_eq!(state["sync_complete"], false);
    assert!(state["sync"]["checked_at"].is_null());
    assert!(
        state["sync"]["last_error"]
            .as_str()
            .unwrap()
            .contains("indexer_request_failed")
    );
    assert!(
        reported["receive_addresses"]
            .as_array()
            .is_some_and(|addresses| !addresses.is_empty())
    );
    for field in ["pools", "funding_jobs", "treasury_operations"] {
        assert!(state[field].as_array().unwrap().is_empty(), "{field}");
    }
    assert_eq!(state["outgoing_pending"], false);
    assert!(!output.stderr.is_empty());
    assert!(calls.load(std::sync::atomic::Ordering::SeqCst) > 0);
    let reopened = x402_treazury::treasury::Treasury::open(
        dir.path().join("state"),
        dir.path().join("key"),
        id,
    )
    .await
    .unwrap();
    let saved = reopened.status().await.unwrap();
    assert!(saved.pools.is_empty());
    assert!(saved.funding_jobs.is_empty() && saved.treasury_operations.is_empty());
    assert!(!saved.sync_complete && !saved.outgoing_pending);
    reopened.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn runner_skips_closed_windows_and_failed_dependencies_but_runs_independent_phase() {
    use std::sync::{Arc, Mutex};
    let tmp = tempfile::tempdir().unwrap();
    let (mut m, state) = fixture(tmp.path());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = seen.clone();
    let registry_path = state.join("live-integration/registry.sqlite");
    let app = axum::Router::new().route("/read", axum::routing::get(move |axum::extract::Query(query): axum::extract::Query<std::collections::BTreeMap<String, String>>| {
        let seen = requests.clone();
        let registry_path = registry_path.clone();
        async move {
            let n: usize = query["n"].parse().unwrap();
            let case = match n { 1 => "read", 5 => "independent", other => panic!("forbidden case reached provider: {other}") };
            let db = rusqlite::Connection::open_with_flags(registry_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let execution: String = db.query_row("SELECT execution FROM cases WHERE run='prepared' AND id=?1", [case], |r| r.get(0)).unwrap();
            assert_eq!(execution, "DISPATCHING", "durable claim must precede provider I/O");
            for kind in ["mcp_dispatch_intent", "application_claim"] {
                let count: i64 = db.query_row("SELECT count(*) FROM events WHERE run='prepared' AND kind=?1 AND json_extract(CASE WHEN json_valid(detail) THEN detail END,'$.case')=?2", rusqlite::params![kind, case], |r| r.get(0)).unwrap();
                assert_eq!(count, 1, "{kind} must exist exactly once at request arrival");
            }
            seen.lock().unwrap().push(case.to_owned());
            axum::Json(json!({"degraded":true}))
        }
    }));
    let vendor = tls::listener().await;
    let base = format!("https://{}", vendor.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(vendor, app).await.unwrap() });
    let addr = ports::non_ephemeral_address().await;
    let text = std::fs::read_to_string(&m.deployment)
        .unwrap()
        .replace("https://example.invalid", &base)
        .replace("127.0.0.1:18777", &addr.to_string());
    std::fs::write(&m.deployment, text).unwrap();
    let original = m.cases[0].clone();
    for (id, n) in [
        ("expired", 2),
        ("future", 3),
        ("dependent", 4),
        ("independent", 5),
    ] {
        let mut case = original.clone();
        case.id = id.into();
        case.arguments.insert("n".into(), json!(n));
        m.cases.push(case);
    }
    m.cases[0].checks = vec![semantics::Check::JsonEquals {
        pointer: "/degraded".into(),
        value: json!(false),
    }];
    m.windows.push(
        serde_json::from_value(json!({"id":"expired","not_before":1,"not_after":3})).unwrap(),
    );
    m.windows.push(
        serde_json::from_value(
            json!({"id":"future","not_before":4000000000u64,"not_after":4102444800u64}),
        )
        .unwrap(),
    );
    let template = m.phases[0].clone();
    m.phases.clear();
    for (id, window, case, dependencies) in [
        ("expired", "expired", "expired", vec![]),
        ("future", "future", "future", vec![]),
        ("prerequisite", "now", "read", vec![]),
        (
            "dependent",
            "now",
            "dependent",
            vec!["prerequisite".to_owned()],
        ),
        ("independent", "now", "independent", vec![]),
    ] {
        let mut phase = template.clone();
        phase.id = id.into();
        phase.window = window.into();
        phase.cases = vec![case.into()];
        phase.depends_on = dependencies;
        m.phases.push(phase);
    }
    drop(prepare_unsigned(&m, &state).await);
    assert_eq!(execution::run(&state, &m.run_id).await.unwrap(), 3);
    assert_eq!(*seen.lock().unwrap(), ["read", "independent"]);
    let registry = registry::Registry::open(&state, true).unwrap();
    let report = registry.report(Some(&m.run_id), 3).unwrap();
    for case in report["cases"].as_array().unwrap() {
        let expected = match case["case"].as_str().unwrap() {
            "read" | "independent" => "COMPLETED",
            "expired" | "future" | "dependent" => "UNATTEMPTED",
            other => panic!("unexpected case {other}"),
        };
        assert_eq!(case["execution"], expected);
    }
    assert_eq!(
        registry.application_evidence(&m.run_id).unwrap()["claims"],
        2
    );
    assert_eq!(report["api_reserved_atomic"], 0);
    drop(registry);
    assert!(
        execution::run(&state, &m.run_id)
            .await
            .unwrap_err()
            .to_string()
            .contains("observation only")
    );
    assert_eq!(*seen.lock().unwrap(), ["read", "independent"]);
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "isolated preparation supervisor invoked by parent"]
async fn preparation_signal_helper() {
    let Some(root) = std::env::var_os("X402_TEST_PREPARE_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    assert!(
        execute(Command::Prepare {
            state_dir: root.join("state"),
            manifest: root.join("manifest.toml"),
        })
        .await
        .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn direct_preparation_signal_drains_inspector_without_admitting_run() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (mut m, state) = fixture(root);
    m.binary = root.join("inspector");
    std::fs::write(&m.binary, "#!/bin/sh\n: > started\nread line || exit 0\n")?;
    std::fs::set_permissions(&m.binary, std::fs::Permissions::from_mode(0o700))?;
    std::fs::write(root.join("manifest.toml"), toml::to_string(&m)?)?;
    let auth = registry::Authorization {
        version: 1,
        id: m.registry_authorization.clone(),
        treasury_id: m.treasury_id.clone(),
        cumulative_test_budget_usdc: "0".into(),
        cumulative_new_jobs: 0,
    };
    drop(registry::Registry::authorize(&state, &auth, 2)?);
    let mut supervisor = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "preparation_signal_helper",
            "--ignored",
            "--nocapture",
        ])
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .env("X402_TEST_PREPARE_ROOT", root)
        .kill_on_drop(true)
        .spawn()?;
    let dir = m.evidence_dir.join(&m.run_id);
    tokio::time::timeout(
        std::time::Duration::from_secs(m.limits.run_seconds),
        async {
            while !dir.join("started").exists() {
                assert!(supervisor.try_wait().unwrap().is_none());
                tokio::task::yield_now().await;
            }
        },
    )
    .await?;
    // Only signal the supervisor. The inspector exits on EOF during cleanup.
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &supervisor.id().unwrap().to_string()])
            .status()?
            .success()
    );
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(m.limits.run_seconds),
        supervisor.wait(),
    )
    .await??;
    assert!(status.success());
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("build.process.json"))?)?;
    assert_eq!(record["reason"], "cancelled");
    assert_eq!(record["success"], true);
    assert_eq!(record["forced_kill"], false);
    let registry = registry::Registry::open(&state, false)?;
    assert!(registry.manifest(&m.run_id).is_err());
    assert!(registry.pins(&m.run_id).is_err());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "owned subprocess helper for runner cancellation characterization"]
async fn runner_cancellation_subprocess_helper() {
    let Some(state) = std::env::var_os("X402_TEST_CANCELLATION_STATE") else {
        return;
    };
    let result = execution::run(Path::new(&state), "prepared").await;
    if std::env::var_os("X402_TEST_DISCONNECTED").is_some() {
        let error = result.unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        // The test harness would itself write to the closed stdout pipe.
        std::process::exit(0);
    }
    assert_eq!(result.unwrap(), 3);
}

#[cfg(unix)]
#[tokio::test]
async fn runner_cancellation_retains_completed_peer_and_pending_claim_while_draining_child() {
    cancellation_with_output(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn runner_cancellation_drains_after_output_disconnects() {
    cancellation_with_output(true).await;
}

#[cfg(unix)]
async fn cancellation_with_output(disconnected: bool) {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::AsyncBufReadExt;
    let tmp = tempfile::tempdir().unwrap();
    let (mut m, state) = fixture(tmp.path());
    let count = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let requests = count.clone();
    let pending_entered = entered.clone();
    let pending_release = release.clone();
    let app = axum::Router::new()
        .route(
            "/read",
            axum::routing::get(move || {
                let count = requests.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    "completed"
                }
            }),
        )
        .route(
            "/pending",
            axum::routing::get({
                let count = count.clone();
                move || {
                    let (count, entered, release) = (
                        count.clone(),
                        pending_entered.clone(),
                        pending_release.clone(),
                    );
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        "accepted before cancellation"
                    }
                }
            }),
        );
    let vendor = tls::listener().await;
    let base = format!("https://{}", vendor.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(vendor, app).await.unwrap() });
    let addr = ports::non_ephemeral_address().await;
    let text = std::fs::read_to_string(&m.deployment)
        .unwrap()
        .replace("https://example.invalid", &base)
        .replace("127.0.0.1:18777", &addr.to_string());
    std::fs::write(&m.deployment, text).unwrap();
    let spec_path = tmp.path().join("spec.json");
    let mut spec: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&spec_path).unwrap()).unwrap();
    spec["paths"]["/pending"] = json!({"get":{}});
    std::fs::write(spec_path, spec.to_string()).unwrap();
    let mut pending = m.cases[0].clone();
    pending.id = "pending".into();
    pending.tool = "api_pending".into();
    pending.arguments.clear();
    m.cases.push(pending);
    m.limits.max_in_flight = 2;
    m.phases[0].cases.push("pending".into());
    m.phases[0].scenario = manifest::Scenario::Concurrency {
        batches: vec![vec!["read".into(), "pending".into()]],
    };
    drop(prepare_unsigned(&m, &state).await);
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    if disconnected {
        command.env("X402_TEST_DISCONNECTED", "1");
    }
    let mut child = command
        .args([
            "--exact",
            "runner_cancellation_subprocess_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("X402_TEST_CANCELLATION_STATE", &state)
        .stdout(if disconnected {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let child_id = child.id().unwrap();
    let stopping = Arc::new(tokio::sync::Notify::new());
    let notify = stopping.clone();
    let stderr = child.stderr.take().unwrap();
    let drain = tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        let mut text = String::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("X402_TEST_CANCEL_OBSERVED") {
                notify.notify_one();
            }
            assert!(
                text.len() + line.len() < 128 * 1024,
                "bounded test child diagnostics"
            );
            text.push_str(&line);
            text.push('\n');
        }
        text
    });
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        entered.notified().await;
        let db = rusqlite::Connection::open_with_flags(
            state.join("live-integration/registry.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        loop {
            let completed: bool = db
                .query_row(
                    "SELECT execution='COMPLETED' FROM cases WHERE run='prepared' AND id='read'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if completed {
                break;
            }
            tokio::task::yield_now().await;
        }
        let pending: String = db
            .query_row(
                "SELECT execution FROM cases WHERE run='prepared' AND id='pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending, "DISPATCHING");
    })
    .await
    .unwrap();
    if disconnected {
        drain.abort();
        while !drain.is_finished() {
            tokio::task::yield_now().await;
        }
        drop(child.stdout.take());
    }
    // Signal only the helper whose process handle we still own. Its production
    // signal handler cancels execution and drains the separately owned app.
    assert!(
        std::process::Command::new("kill")
            .args(["-INT", &child_id.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        if !disconnected {
            return stopping.notified().await;
        }
        let db = rusqlite::Connection::open_with_flags(
            state.join("live-integration/registry.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ).unwrap();
        while !db.query_row::<bool,_,_>(
            "SELECT execution='TRANSPORT_UNCERTAIN' FROM cases WHERE run='prepared' AND id='pending'",
            [], |r| r.get(0),
        ).unwrap() {
            tokio::task::yield_now().await;
        }
    }).await;
    release.notify_one();
    let status = tokio::time::timeout(std::time::Duration::from_secs(20), child.wait())
        .await
        .unwrap()
        .unwrap();
    let diagnostics = if disconnected {
        String::new()
    } else {
        tokio::time::timeout(std::time::Duration::from_secs(10), drain)
            .await
            .unwrap()
            .unwrap()
    };
    assert!(status.success(), "{diagnostics}");
    assert!(cancelled.is_ok(), "{diagnostics}");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let registry = registry::Registry::open(&state, true).unwrap();
    let report = registry.report(Some(&m.run_id), 3).unwrap();
    let cases = report["cases"].as_array().unwrap();
    assert_eq!(
        cases.iter().find(|c| c["case"] == "read").unwrap()["execution"],
        "COMPLETED"
    );
    let pending = cases.iter().find(|c| c["case"] == "pending").unwrap();
    assert_eq!(pending["execution"], "TRANSPORT_UNCERTAIN");
    for kind in ["mcp_failure", "mcp_finished"] {
        assert_eq!(
            report["runtime_events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["kind"] == kind && e["detail"]["case"] == "pending")
                .count(),
            1
        );
    }
    assert_eq!(pending["reservation_atomic"], 0);
    assert!(
        pending["result_hash"].is_null(),
        "server completion cannot invent an unreceived runner result"
    );
    assert_eq!(
        registry.application_evidence(&m.run_id).unwrap()["claims"],
        2
    );
    let finished = report["runtime_events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "child_finished")
        .unwrap();
    assert_eq!(finished["detail"]["success"], true);
    assert_eq!(finished["detail"]["forced_kill"], false);
    drop(registry);
    assert!(
        execution::run(&state, &m.run_id)
            .await
            .unwrap_err()
            .to_string()
            .contains("observation only")
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
    server.abort();
}

#[cfg(test)]
#[path = "support/exact.rs"]
mod exact;

async fn prepare_unsigned(
    m: &manifest::Manifest,
    state: &Path,
) -> (registry::Registry, registry::Pins) {
    let (plan, pins) = preparation::collect_catalogs(m, state).await.unwrap();
    let auth = registry::Authorization {
        version: 1,
        id: "reviewed".into(),
        treasury_id: m.treasury_id.clone(),
        cumulative_test_budget_usdc: "0".into(),
        cumulative_new_jobs: 0,
    };
    let mut r = registry::Registry::authorize(state, &auth, 2).unwrap();
    r.prepare(&plan, &pins, 2).unwrap();
    (r, pins)
}

#[test]
fn restart_and_refill_follow_serialized_store_evidence() -> anyhow::Result<()> {
    use x402_treazury::qualification::lifecycle::restart::{self, Checkpoint::*};
    use x402_treazury::rotation::store::Store;
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let mut store = Store::create(&state, &tmp.path().join("key"), 1, b"fixture")?;
    let pool = capacity_fixture::declare_and_allocate!(
        store,
        "pool",
        capacity_fixture::two_reserves("1"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )?;
    let job = store.funding_jobs()?.remove(0);
    let snapshot = store.qualification_lifecycle()?;
    assert!(restart::observed(&snapshot, &pool, &job.id, QueuedRefill)?);
    assert!(!rotation_report::refill_ready(
        &snapshot, &pool, &job.id, 0
    )?);
    let db = rusqlite::Connection::open(state.join("state.sqlite"))?;
    db.execute(
        "UPDATE funding_progress SET quote=x'01' WHERE job_id=?1",
        [&job.id],
    )?;
    db.execute(
        "INSERT INTO outgoing VALUES (?1,'RESOLVED',x'01',1,x'02')",
        [&job.operation_id],
    )?;
    let facts = json!({"txid":"a".repeat(64),"expiry_height":100,"amount_zatoshis":8,"fee_zatoshis":2,"deadline":1000});
    db.execute(
        "INSERT INTO treasury_operations VALUES (?1,?2,'CONFIRMED',1)",
        rusqlite::params![job.operation_id, facts.to_string()],
    )?;
    for status in ["BROADCAST_REQUESTED", "UNKNOWN", "BROADCAST", "CONFIRMED"] {
        db.execute("UPDATE treasury_operations SET submission=?1", [status])?;
        let snapshot = store.qualification_lifecycle()?;
        assert!(!restart::missed(
            &snapshot["funding_jobs"][0],
            SubmittedDeposit
        ));
        assert_eq!(
            restart::observed(&snapshot, &pool, &job.id, SubmittedDeposit)?,
            matches!(status, "BROADCAST" | "CONFIRMED")
        );
    }
    let confirmed = store.qualification_lifecycle()?;
    assert!(restart::observed(
        &confirmed,
        &pool,
        &job.id,
        SubmittedDeposit
    )?);
    // Real serialized expired operations project submission='EXPIRED' with 0 or 1 attempts.
    db.execute(
        "INSERT INTO expired_operations VALUES (?1,101,1)",
        [&job.operation_id],
    )?;
    for (submission, attempts) in [("PREPARED", 0), ("UNKNOWN", 1)] {
        db.execute(
            "UPDATE treasury_operations SET submission=?1,attempts=?2",
            rusqlite::params![submission, attempts],
        )?;
        let expired = store.qualification_lifecycle()?;
        assert_eq!(expired["funding_jobs"][0]["source_status"], "EXPIRED");
        assert_eq!(expired["source_operations"][0]["submission"], "EXPIRED");
        assert!(restart::missed(
            &expired["funding_jobs"][0],
            SubmittedDeposit
        ));
        assert!(!restart::observed(
            &expired,
            &pool,
            &job.id,
            SubmittedDeposit
        )?);
    }
    db.execute(
        "DELETE FROM expired_operations WHERE id=?1",
        [&job.operation_id],
    )?;
    db.execute(
        "UPDATE treasury_operations SET submission='CONFIRMED',attempts=1",
        [],
    )?;
    db.execute(
        "UPDATE funding_progress SET provider_success=1 WHERE job_id=?1",
        [&job.id],
    )?;
    let advanced = store.qualification_lifecycle()?;
    assert!(!restart::observed(
        &advanced,
        &pool,
        &job.id,
        SubmittedDeposit
    )?);
    db.execute(
        "UPDATE wallets SET role='READY' WHERE id=?1",
        [&job.wallet_id],
    )?;
    db.execute("UPDATE funding_jobs SET state='COMPLETE',completion_outcome='SUCCESS',readiness_operation=?2,readiness_requirement='1' WHERE id=?1",rusqlite::params![job.id, job.operation_id])?;
    let ready = store.qualification_lifecycle()?;
    assert!(rotation_report::refill_ready(&ready, &pool, &job.id, 0)?);
    assert!(restart::missed(
        &advanced["funding_jobs"][0],
        SubmittedDeposit
    ));
    assert!(!restart::missed(&snapshot["funding_jobs"][0], QueuedRefill));
    assert!(!restart::missed(
        &confirmed["funding_jobs"][0],
        SubmittedDeposit
    ));
    Ok(())
}
