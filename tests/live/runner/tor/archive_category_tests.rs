//! Offline audits require the same deployment fields for all archive scopes.
use super::*;
use crate::{
    planner,
    preparation::CatalogPins,
    registry::{Authorization, Pins},
};
use std::{collections::BTreeMap, io::Write};
use x402_treazury::{
    deployment::MetaConfig,
    network::{Mode, NetworkPolicy},
    rotation::{assignment, store::Store},
};

#[test]
fn offline_audit_rejects_retired_relay_fields_across_scopes() {
    const CHILD: &str = "TREAZURY_ARCHIVE_CATEGORY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .envs(std::env::var("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
            .env(CHILD, "1")
            .args(["--exact", "tor::archive::category_tests::offline_audit_rejects_retired_relay_fields_across_scopes", "--nocapture"])
            .output().unwrap();
        crate::exact::assert_passed(&output);
        return;
    }
    let temporary = tempfile::tempdir().unwrap();
    let state = temporary.path().join("state");
    let store = Store::create(
        &state,
        &temporary.path().join("key"),
        1,
        b"offline-archive-fixture",
    )
    .unwrap();
    let treasury_id = store.id().to_owned();
    drop(store);
    let mut manifest = crate::tests::manifest();
    manifest.treasury_id = treasury_id.clone();
    manifest.evidence_dir = temporary.path().join("evidence");
    manifest.network.tor_mode = crate::manifest::TorMode::Owned;
    manifest.network.require_isolation_evidence = true;
    manifest.network.confinement = crate::manifest::Confinement::MacosSandbox;
    manifest.network.tor_binary = Some("synthetic-tor-not-executed".into());
    let network = NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some("127.0.0.1:1".parse().unwrap()),
        ..Default::default()
    };
    let config: MetaConfig = serde_json::from_value(json!({
        "version":1,"network":network,
        "treasury":{"id":treasury_id,"state_dir":state,"indexer_url":"https://indexer.example.com","submission_url":"https://submit.example.com"},
        "funding":{"base_rpc_fallback_url_envs":[]},
        "wallets":{"pool":{"mode":"zcash_rotation","reserves":{"small":{"funding_amount_usdc":"2"}},"max_api_payment_usdc":"0.02"}},
        "sources":{"api":{"spec":"local.json"}},
        "servers":{"main":{"listen":"127.0.0.1:18481","bearer_token_env":"TOKEN","wallet":"pool","sources":["api"]}}
    })).unwrap();
    let resolution = assignment::resolve(&config).unwrap();
    let mut snapshot = json!({"version":1,"deployment":config,
        "sources":{"api":{"settings":{"spec":"local.json"},"base_url":"https://api.example.com"}},
        "inventory":[{"server":"main","wallet_bindings":resolution.bindings["main"],"tools":[{"source":"api","name":"api_read","path":"/read","input_schema":{"type":"object"}}]}]});
    // Derive current identity permissions before adding any obsolete fields.
    let expected =
        identities::for_interval(&manifest, &snapshot, &state, |_| None, &[], false).unwrap();
    let directory = manifest
        .evidence_dir
        .join(format!("{}-tor-run", manifest.run_id));
    files::create_dir(&manifest.evidence_dir).unwrap();
    files::create_dir(&directory).unwrap();
    let publish = |name: &str, value: &Value| {
        files::create_file(&directory.join(name))
            .unwrap()
            .write_all(&serde_json::to_vec(value).unwrap())
            .unwrap();
    };
    publish(
        "tor.process.json",
        &json!({"success":true,"valid_output":true,"forced_kill":false}),
    );
    publish("confinement.json", &json!({"status":"qualified"}));
    publish("identities.json", &serde_json::to_value(&expected).unwrap());
    let mut events = Vec::new();
    for (index, identity) in expected
        .values()
        .filter(|identity| identity.required)
        .enumerate()
    {
        let target = identity.targets.iter().next().unwrap();
        events.push(format!(
            "650 STREAM {} NEW 0 {} SOCKS_USERNAME=\"{}\" SOCKS_PASSWORD=\"{}\"",
            index + 1,
            target,
            identity.user,
            identity.password
        ));
        events.push(format!(
            "650 STREAM {} SUCCEEDED {} 192.0.2.1:443",
            index + 1,
            index + 1
        ));
    }
    let event_bytes = format!("{}\n", events.join("\n")).into_bytes();
    files::create_file(&directory.join("tor-events.log"))
        .unwrap()
        .write_all(&event_bytes)
        .unwrap();
    publish(
        "control-completion.json",
        &json!({"version":1,"complete":true,"event_count":events.len(),"events_sha256":files::hash(&event_bytes)}),
    );
    let artifact_directory = manifest.evidence_dir.join(&manifest.run_id);
    files::create_dir(&artifact_directory).unwrap();
    let mut artifact_hashes = BTreeMap::new();
    for (name, bytes) in [
        ("snapshot.json", serde_json::to_vec(&snapshot).unwrap()),
        (
            "frozen-snapshot.json",
            serde_json::to_vec(&snapshot).unwrap(),
        ),
        ("deployment.toml", b"retained offline fixture".to_vec()),
        ("build.json", b"{}".to_vec()),
    ] {
        files::create_file(&artifact_directory.join(name))
            .unwrap()
            .write_all(&bytes)
            .unwrap();
        artifact_hashes.insert(name.to_owned(), files::hash(&bytes));
    }
    let mut resolved = json!({"treasury":config.treasury,"funding":{"confidentiality":"public"},"network":config.network,
        "servers":config.servers,
        "resolved_wallets":{"pool":{"mode":"zcash_rotation","max_api_payment_usdc":"0.02"}},"wallet_bindings":{"main":{"api":{"wallet":"pool"}}}});
    resolved["sources"] = json!({"api":{}});
    let mut pins = Pins {
        binary_sha256: files::hash(b"fixture binary"),
        cargo_lock_sha256: files::hash(b"fixture lock"),
        source_revision: "archive fixture".into(),
        source_dirty: false,
        resolved_config: resolved,
        qualification: "configuration_only".into(),
        catalogs: None,
    };
    let authorization = Authorization {
        version: 1,
        id: manifest.registry_authorization.clone(),
        treasury_id: treasury_id.clone(),
        cumulative_test_budget_usdc: "0.04".into(),
        cumulative_new_jobs: 0,
    };
    let mut registry = Registry::authorize(&state, &authorization, 2).unwrap();
    registry
        .prepare(
            &planner::build(&manifest, &pins.resolved_config).unwrap(),
            &pins,
            2,
        )
        .unwrap();
    drop(registry);
    // Install synthetic retained artifacts after config-only preparation. No
    // executable, Tor daemon or funded runtime is started by this archive test.
    pins.qualification = "catalogs_prepared".into();
    pins.catalogs = Some(CatalogPins {
        build: x402_treazury::build_identity::current(),
        directory: artifact_directory.clone(),
        files: artifact_hashes,
    });
    let raw_pins = serde_json::to_string(&pins).unwrap();
    let database =
        rusqlite::Connection::open(state.join("live-integration/registry.sqlite")).unwrap();
    database
        .execute(
            "UPDATE pins SET payload=?1,digest=?2 WHERE run=?3",
            rusqlite::params![raw_pins, files::hash(raw_pins.as_bytes()), manifest.run_id],
        )
        .unwrap();
    drop(database);
    let baseline_output = manifest.evidence_dir.join("current-audit.json");
    assert_eq!(
        audit_run(&state, &manifest.run_id, &baseline_output).unwrap(),
        0
    );
    let baseline: Value = serde_json::from_slice(&std::fs::read(baseline_output).unwrap()).unwrap();

    assert_eq!(baseline["status"], "stream_evidence_verified");
    // An archive without a scope file must still bind claims to registered sessions.
    let database_path = state.join("live-integration/registry.sqlite");
    let db = rusqlite::Connection::open(&database_path).unwrap();
    db.execute(
        "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_claim',?2,1)",
        rusqlite::params![
            manifest.run_id,
            json!({"case":"call","session":"unknown"}).to_string()
        ],
    )
    .unwrap();
    let seq = db.last_insert_rowid();
    drop(db);
    let output = manifest.evidence_dir.join("unknown-session.json");
    assert!(audit_run(&state, &manifest.run_id, &output).is_err());
    assert!(!output.exists());
    rusqlite::Connection::open(&database_path)
        .unwrap()
        .execute("DELETE FROM events WHERE seq=?1", [seq])
        .unwrap();
    #[cfg(unix)]
    {
        let scope = directory.join("session-scope.json");
        std::os::unix::fs::symlink("absent", &scope).unwrap();
        let output = manifest.evidence_dir.join("dangling-scope.json");
        assert!(audit_run(&state, &manifest.run_id, &output).is_err());
        assert!(!output.exists());
        std::fs::remove_file(scope).unwrap();
    }
    let mut retired = vec![
        json!({"provider":"missing-legacy-provider.toml"}),
        json!({"fallbacks":{"GET":["missing-provider.toml"],"POST":[]}}),
        json!({"fallbacks":{},"source_discovery":false,"api_requests":true,"provider_metadata":false}),
    ];
    for old_key in ["serve", "warm", "on_demand", "search"] {
        let mut relay = json!({"fallbacks":{}});
        relay[old_key] = json!(true);
        retired.push(relay);
    }
    for (ordinal, relay) in retired.into_iter().enumerate() {
        snapshot["deployment"]["discovery_relay"] = relay;
        assert!(
            serde_json::from_value::<MetaConfig>(snapshot["deployment"].clone()).is_err(),
            "retired relay configuration {ordinal}"
        );
        assert!(
            identities::for_interval(&manifest, &snapshot, &state, |_| None, &[], false).is_err(),
            "live identity path must stay strict for retired relay configuration {ordinal}"
        );
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        std::fs::write(artifact_directory.join("snapshot.json"), &bytes).unwrap();
        pins.catalogs
            .as_mut()
            .unwrap()
            .files
            .insert("snapshot.json".into(), files::hash(&bytes));
        let raw_pins = serde_json::to_string(&pins).unwrap();
        let database =
            rusqlite::Connection::open(state.join("live-integration/registry.sqlite")).unwrap();
        database
            .execute(
                "UPDATE pins SET payload=?1,digest=?2 WHERE run=?3",
                rusqlite::params![raw_pins, files::hash(raw_pins.as_bytes()), manifest.run_id],
            )
            .unwrap();
        let mut archived = manifest.clone();
        if ordinal % 2 == 1 {
            archived.start.pools.clear();
        }
        let raw_manifest = serde_json::to_string(&archived).unwrap();
        database
            .execute(
                "UPDATE runs SET manifest=?1 WHERE id=?2",
                rusqlite::params![raw_manifest, manifest.run_id],
            )
            .unwrap();
        if ordinal == 2 {
            publish("session-scope.json", &json!({"version":1}));
        }
        let event_count: i64 = database
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap();
        let output = manifest
            .evidence_dir
            .join(format!("historical-audit-{ordinal}.json"));
        let error = audit_run(&state, &manifest.run_id, &output).unwrap_err();
        assert_eq!(error.to_string(), "unsupported archived deployment");
        assert!(!output.exists());
        assert_eq!(
            std::fs::read(artifact_directory.join("snapshot.json")).unwrap(),
            bytes
        );
        assert_eq!(
            database
                .query_row(
                    "SELECT manifest FROM runs WHERE id=?1",
                    [&manifest.run_id],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            raw_manifest
        );
        assert_eq!(
            database
                .query_row(
                    "SELECT payload FROM pins WHERE run=?1",
                    [&manifest.run_id],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            raw_pins
        );
        assert_eq!(
            database
                .query_row("SELECT COUNT(*) FROM events", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            event_count
        );
        assert_eq!(database.query_row("SELECT COUNT(*) FROM events WHERE kind IN ('execution_started','application_claim','application_payment','funding_execution')", [], |row| row.get::<_,i64>(0)).unwrap(), 0);
    }
}

#[test]
fn interval_requires_both_anchors_and_each_original_artifact() {
    use crate::tor::{control::Observed, seal};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("fixture-tor-run");
    files::create_dir(&dir).unwrap();
    let events = Observed {
        lines: Vec::new(),
        digest: files::hash(b""),
    };
    let artifacts = [
        ("identities.json", "{}"),
        ("identities-final.json", "{}"),
        ("http-scopes.json", "[]"),
        (
            "tor.process.json",
            r#"{"success":true,"valid_output":true,"forced_kill":false}"#,
        ),
        ("confinement.json", r#"{"status":"qualified"}"#),
        ("client.sb", "profile"),
        ("tor-events.log", ""),
        ("tor-binary.sha256", "fixture"),
    ];
    for (name, bytes) in artifacts {
        files::publish(&dir.join(name), bytes.as_bytes()).unwrap();
    }
    let sessions = std::collections::BTreeSet::from(["session".to_owned()]);
    let mut expected = BTreeMap::new();
    expected.insert("client.sb", files::hash("other"));
    assert!(seal::publish(&dir, "fixture", &sessions, &events, &expected).is_err());
    expected.clear();
    assert!(
        seal::publish(&dir, "fixture", &Default::default(), &events, &expected).is_err(),
        "empty-session intervals must never be sealed"
    );
    seal::publish(&dir, "fixture", &sessions, &events, &expected).unwrap();
    assert!(seal::verify(&dir, "another").is_err());
    for name in artifacts.into_iter().map(|(name, _)| name).chain([
        "control-completion.json",
        "session-scope.json",
        "interval-manifest.json",
    ]) {
        let path = dir.join(name);
        let saved = root.path().join("saved");
        std::fs::rename(&path, &saved).unwrap();
        assert!(seal::scoped(&dir).unwrap());
        assert!(seal::verify(&dir, "fixture").is_err(), "{name}");
        std::fs::rename(&saved, &path).unwrap();
        let original = files::read_private(&path).unwrap();
        let mut mixed = original.clone();
        if matches!(name, "control-completion.json" | "session-scope.json") {
            let mut value = document(&path).unwrap();
            value["interval_sha256"] = json!(files::hash("other"));
            mixed = serde_json::to_vec(&value).unwrap();
        } else {
            mixed.push(b' ');
        }
        std::fs::write(&path, mixed).unwrap();
        assert!(seal::verify(&dir, "fixture").is_err(), "{name}");
        std::fs::write(&path, original).unwrap();
        seal::verify(&dir, "fixture").unwrap();
    }
}
