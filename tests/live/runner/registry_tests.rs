use super::{config, manifest};
use crate::{
    files, planner,
    registry::{Authorization, Outcome, Pins, Registry},
};
use serde_json::{Value, json};
use std::path::PathBuf;
struct Fixture {
    _dir: tempfile::TempDir,
    state: PathBuf,
    auth: Authorization,
    manifest: crate::manifest::Manifest,
    pins: Pins,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let store = x402_treazury::rotation::store::Store::create(
            &state,
            &dir.path().join("key"),
            1,
            b"offline-test-snapshot",
        )
        .unwrap();
        let id = store.id().to_owned();
        drop(store);
        let mut m = manifest();
        m.treasury_id = id.clone();
        let mut config = config();
        config["treasury"]["id"] = json!(id);
        let auth = Authorization {
            version: 1,
            id: m.registry_authorization.clone(),
            treasury_id: id,
            cumulative_test_budget_usdc: "0.04".into(),
            cumulative_new_jobs: 0,
        };
        let pins = Pins {
            binary_sha256: files::hash(b"fixture-binary"),
            cargo_lock_sha256: files::hash(b"fixture-lock"),
            source_revision: "fixture".into(),
            source_dirty: false,
            resolved_config: config,
            qualification: "configuration_only".into(),
            catalogs: None,
        };
        Self {
            _dir: dir,
            state,
            auth,
            manifest: m,
            pins,
        }
    }
    fn open(&self) -> Registry {
        Registry::authorize(&self.state, &self.auth, 2).unwrap()
    }
    fn prepare(&self, r: &mut Registry) {
        r.prepare(
            &planner::build(&self.manifest, &self.pins.resolved_config).unwrap(),
            &self.pins,
            2,
        )
        .unwrap();
    }
}
const EMPTY_MCP_SUCCESS: &[u8] = br#"{"result":{"content":[]}}"#;

fn reserved(r: &Registry) -> Value {
    r.report(None, 10).unwrap()["api_reserved_atomic"].clone()
}
#[test]
fn positional_pins_are_refused_before_execution() {
    let f = Fixture::new();
    let mut registry = f.open();
    f.prepare(&mut registry);
    let db = report_db(&f);
    let build = x402_treazury::build_identity::current();
    let mut named = serde_json::to_value(&f.pins).unwrap();
    named["catalogs"] = json!({"build":build,"directory":"fixture","files":{}});
    let mut positional = named.clone();
    positional["catalogs"] = json!([build, "fixture", {}]);
    let mut positional_build = named.clone();
    positional_build["catalogs"]["build"] = json!([
        build.version, build.package, build.source_sha256, build.cargo_lock_sha256,
        build.source_revision, build.source_dirty, build.target, build.profile,
        build.compiler, build.features, build.qualification_protocol
    ]);
    for invalid in [json!([f.pins.binary_sha256, f.pins.cargo_lock_sha256,
        f.pins.source_revision, f.pins.source_dirty, f.pins.resolved_config,
        f.pins.qualification, null]), positional, positional_build] {
        let raw = invalid.to_string();
        let digest = files::hash(&raw);
        assert_eq!(db.execute("UPDATE pins SET payload=?1,digest=?2 WHERE run=?3",
            rusqlite::params![raw, digest, f.manifest.run_id]).unwrap(), 1);
        assert!(registry.pins_with_digest(&f.manifest.run_id).is_err());
        registry.require_unstarted(&f.manifest.run_id).unwrap();
    }
}

#[test]
fn reservation_samples_the_clock_after_entering_the_transaction(){
    let f=Fixture::new();
    let mut r=f.open();
    f.prepare(&mut r);
    let observer=report_db(&f);
    observer.busy_timeout(std::time::Duration::ZERO).unwrap();
    let result=r.reserve_at("test_run","late",&["call".into()],||{
        assert!(observer.execute_batch("BEGIN IMMEDIATE").is_err());
        Ok(Some(i64::MAX))
    });
    assert!(matches!(result.unwrap(), crate::registry::Reservation::Refused(_)));
    assert_eq!(reserved(&r),0);
    assert_eq!(r.execution_state("test_run","call").unwrap(),"UNATTEMPTED");
}

#[test]
fn waiting_reservation_rechecks_provider_evidence_after_writer_commit() {
    thread_local! {
        static WRITER: std::cell::RefCell<Option<rusqlite::Connection>> = const {std::cell::RefCell::new(None)};
    }
    let mut f=unsigned_dependency();
    f.manifest.cases[0].checks=vec![crate::semantics::Check::JsonEquals{pointer:"/degraded".into(),value:json!(false)}];
    let mut r=dispatch_first(&f);
    let response=json!({"result":{"isError":false,"content":[{"type":"text","text":json!({"degraded":false}).to_string()}]}});
    r.finish_unsigned("test_run","call",&serde_json::to_vec(&response).unwrap(),true).unwrap();
    assert!(r.dependencies_ready("test_run","dependent").unwrap());
    let projection=r.projection(&f.manifest,true).unwrap();
    assert!(projection.dependencies(&["smoke".into()]));
    let before=reserved(&r);
    let writer=report_db(&f);
    writer.execute_batch("BEGIN IMMEDIATE; UPDATE cases SET result_hash='changed' WHERE id='call'").unwrap();
    WRITER.with(|slot|slot.replace(Some(writer)));
    // Release the competing write precisely when this reservation asks for its write lock.
    r.when_busy(|count|count==0 && WRITER.with(|slot|slot.borrow().as_ref().is_some_and(|db|db.execute_batch("COMMIT").is_ok())));
    let attempt=r.reserve_batch("test_run","second",&["next".into()],12);
    assert!(WRITER.with(|slot|slot.take().unwrap().is_autocommit()));
    assert!(attempt.is_err());
    assert!(!r.dependencies_ready("test_run","dependent").unwrap());
    assert_eq!(reserved(&r),before);
    assert_eq!(r.execution_state("test_run","next").unwrap(),"UNATTEMPTED");
}

#[test]
fn provider_assertions_gate_dependencies_without_rewriting_mcp_or_payment_evidence() {
    for degraded in [true, false] {
        let mut f = unsigned_dependency();
        f.manifest.cases[0].checks = vec![crate::semantics::Check::JsonEquals {
            pointer: "/degraded".into(),
            value: json!(false),
        }];
        let mut r = dispatch_first(&f);
        let bytes = serde_json::to_vec(&json!({"result":{"isError":false,"content":[{"type":"text","text":json!({"degraded":degraded}).to_string()}]}})).unwrap();
        r.finish_unsigned("test_run", "call", &bytes, true).unwrap();
        let report = r.report(Some("test_run"), 11).unwrap();
        assert_eq!(report["cases"][0]["semantic"], "PASSED");
        assert_eq!(report["cases"][0]["settlement"], "NOT_SIGNED");
        assert_eq!(
            report["provider_semantics"][0]["status"],
            if degraded { "failed" } else { "passed" }
        );
        assert_eq!(
            r.dependencies_ready("test_run", "dependent").unwrap(),
            !degraded
        );
        assert_eq!(
            r.reserve_batch("test_run", "two", &["next".into()], 12)
                .is_err(),
            degraded
        );
        assert_eq!(
            r.response("test_run", "call").unwrap(),
            serde_json::from_slice::<Value>(&bytes).unwrap()
        );
        let response = f
            .state
            .join("live-integration")
            .join(format!("response-{}.bin", files::hash("test_run:call")));
        let alias = response.with_extension("alias");
        std::fs::hard_link(&response, &alias).unwrap();
        assert!(r.response("test_run", "call").is_err());
        std::fs::remove_file(alias).unwrap();
        std::fs::write(response, b"changed evidence").unwrap();
        let report = r.report(Some("test_run"), 13).unwrap();
        assert_eq!(report["provider_semantics"][0]["status"], "invalid");
        assert_eq!(report["provider_semantics"][0]["required"], true);
        assert_eq!(report["cases"][0]["semantic"], "PASSED");
    }
}
#[test]
fn unchecked_prerequisites_need_a_complete_provider_scan() {
    let mut deep = Value::Null;
    for _ in 0..66 {
        deep = json!([deep]);
    }
    for (text, ready) in [
        ("ordinary text".to_owned(), true),
        (json!({"isError":true,"data":deep}).to_string(), false),
    ] {
        let f = unsigned_dependency();
        let mut r = dispatch_first(&f);
        let bytes = serde_json::to_vec(&json!({"result":{"content":[{"type":"text","text":text}]}})).unwrap();
        r.finish_unsigned("test_run", "call", &bytes, true).unwrap();
        let report = r.report(Some("test_run"), 11).unwrap();
        assert_eq!(report["provider_semantics"][0]["required"], !ready);
        assert_eq!(report["provider_semantics"][0]["status"], "manual_review_required");
        assert_eq!(r.dependencies_ready("test_run", "dependent").unwrap(), ready);
        assert_eq!(r.reserve_batch("test_run", "two", &["next".into()], 12).is_ok(), ready);
        assert_eq!(r.execution_state("test_run", "next").unwrap(), if ready { "RESERVED" } else { "UNATTEMPTED" });
    }
}

#[test]
fn duplicate_provider_flags_block_unchecked_dependencies() {
    let mut f = unsigned_dependency();
    f.manifest.cases[0].checks.clear();
    let mut r = dispatch_first(&f);
    let bytes = serde_json::to_vec(&json!({"result":{"isError":false,"content":[
        {"type":"text","text":r#"{"isError":true,"isError":false}"#}
    ]}})).unwrap();
    r.finish_unsigned("test_run", "call", &bytes, true).unwrap();
    let report = r.report(Some("test_run"), 11).unwrap();
    assert_eq!(report["cases"][0]["semantic"], "PASSED");
    assert_eq!(report["cases"][0]["settlement"], "NOT_SIGNED");
    assert_eq!(report["provider_semantics"][0]["status"], "invalid");
    assert_eq!(report["provider_semantics"][0]["required"], true);
    assert!(!r.dependencies_ready("test_run", "dependent").unwrap());
    let before = reserved(&r);
    assert!(r.reserve_batch("test_run", "two", &["next".into()], 12).is_err());
    assert_eq!(r.execution_state("test_run", "next").unwrap(), "UNATTEMPTED");
    assert_eq!(reserved(&r), before);
}

#[test]
fn help_cache_dependency_cannot_pass_from_mcp_success_alone() {
    let mut f = unsigned_dependency();
    f.manifest.cases[0].help_cache = Some(crate::help::ExpectedCache::Hit);
    let mut r = dispatch_first(&f);
    let bytes = serde_json::to_vec(
        &json!({"result":{"isError":false,"content":[{"type":"text","text":"docs"}]}}),
    )
    .unwrap();
    r.finish_unsigned("test_run", "call", &bytes, true).unwrap();
    let report = r.report(Some("test_run"), 11).unwrap();
    assert_eq!(report["cases"][0]["semantic"], "PASSED");
    assert_eq!(report["help_stages"][0]["status"], "incomplete");
    assert!(!r.dependencies_ready("test_run", "dependent").unwrap());
    assert!(r.reserve_batch("test_run", "two", &["next".into()], 12).is_err());
    assert_eq!(
        r.execution_state("test_run", "next").unwrap(),
        "UNATTEMPTED"
    );
}
#[test]
fn reservations_survive_errors_and_new_runs_do_not_reset_authority() {
    let mut f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    assert!(
        r.prepare(
            &planner::build(&f.manifest, &f.pins.resolved_config).unwrap(),
            &f.pins,
            2
        )
        .is_err()
    );
    r.reserve_batch("test_run", "one", &["call".into()], 10)
        .unwrap();
    assert!(
        r.reserve_batch("test_run", "again", &["call".into()], 10)
            .is_err()
    );
    r.dispatching("test_run", "call").unwrap();
    r.finish("test_run", "call", Outcome::TransportUncertain, None)
        .unwrap();
    assert_eq!(reserved(&r), 20000);
    drop(r);
    let mut r = Registry::open(&f.state, false).unwrap();
    assert_eq!(
        r.report(None, 90000).unwrap()["cases"][0]["eligibility"],
        "observe_only"
    );
    f.manifest.run_id = "second".into();
    f.prepare(&mut r);
    r.reserve_batch("second", "one", &["call".into()], 10)
        .unwrap();
    f.manifest.run_id = "third".into();
    f.prepare(&mut r);
    r.reserve_batch("third", "one", &["call".into()], 10).unwrap();
    assert_eq!(reserved(&r), 60000);
    assert_eq!(r.report(None, 10).unwrap()["test_budget_used_atomic"], 0,
        "dispatch reserves identities; only actual payment authorizations consume the running budget");
    assert!(
        r.report(None, 10)
            .unwrap()
            .to_string()
            .find(&f.auth.treasury_id)
            .is_none()
    );
}
#[test]
fn batch_is_all_or_none_and_windows_are_absolute() {
    let mut f = Fixture::new();
    let mut r = f.open();
    let mut c = f.manifest.cases[0].clone();
    c.id = "second".into();
    f.manifest.cases.push(c);
    f.manifest.phases[0].cases.push("second".into());
    f.manifest.phases[0].scenario = crate::manifest::Scenario::Concurrency {
        batches: vec![vec!["call".into(), "second".into()]],
    };
    f.prepare(&mut r);
    for ids in [
        vec!["call".into(), "unknown".into()],
        vec!["call".into(), "call".into()],
        vec!["call".into()],
    ] {
        assert!(r.reserve_batch("test_run", "bad", &ids, 10).is_err());
        assert_eq!(reserved(&r), 0);
    }
    let ids = vec!["call".into(), "second".into()];
    assert!(r.reserve_batch("test_run", "bad", &ids, 0).is_err());
    assert!(r.reserve_batch("test_run", "bad", &ids, 1000).is_err());
    // Abort on the second row after the first update, proving transactional rollback.
    let db = rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_second BEFORE UPDATE ON cases WHEN NEW.id='second' BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
    assert!(r.reserve_batch("test_run", "both", &ids, 1).is_err());
    assert_eq!(reserved(&r), 0);
    assert_eq!(
        db.query_row::<i64, _, _>("SELECT COUNT(*) FROM batches", [], |row| row.get(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER fail_second;").unwrap();
    r.reserve_batch("test_run", "both", &ids, 1).unwrap();
    assert_eq!(reserved(&r), 40000);
}
#[test]
fn authorization_revisions_preserve_baseline_and_charged_reservations() {
    let mut f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    // A changed run cannot replace existing pins, even before reservation.
    let mut changed = f.pins.clone();
    changed.binary_sha256 = files::hash(b"new");
    assert!(
        r.prepare(
            &planner::build(&f.manifest, &f.pins.resolved_config).unwrap(),
            &changed,
            10
        )
        .is_err()
    );
    r.reserve_batch("test_run", "one", &["call".into()], 10)
        .unwrap();
    r.seed_observation("test_run", "application_payment", &json!({"attempt_id":"held_authorization","amount":"20000"}), 10).unwrap();
    drop(r);
    // An explicit new authorization cannot erase consumption; duplicate authorization IDs fail.
    assert!(Registry::authorize(&f.state, &f.auth, 10).is_err());
    f.auth.id = "review_2".into();
    f.auth.cumulative_test_budget_usdc = "0.01".into();
    assert!(Registry::authorize(&f.state, &f.auth, 10).is_err());
    f.auth.cumulative_test_budget_usdc = "0.05".into();
    let r = Registry::authorize(&f.state, &f.auth, 10).unwrap();
    assert_eq!(reserved(&r), 20000);
}
#[test]
fn ownership_and_unsafe_aliases_are_refused_and_reports_never_overwrite() {
    let f = Fixture::new();
    let r = f.open();
    assert!(Registry::open(&f.state, true).is_err());
    drop(r);
    let path = f.state.join("live-integration/registry.sqlite");
    #[cfg(unix)]
    {
        let link = f.state.join("alias");
        std::fs::hard_link(&path, &link).unwrap();
        assert!(Registry::open(&f.state, false).is_err());
        std::fs::remove_file(link).unwrap();
        std::os::unix::fs::symlink(&path, f.state.join("live-integration/registry.sqlite-wal"))
            .unwrap();
        assert!(Registry::open(&f.state, false).is_err());
        std::fs::remove_file(f.state.join("live-integration/registry.sqlite-wal")).unwrap();
    }
    let output = f.state.join("report.json");
    files::publish(&output, b"one").unwrap();
    assert!(files::publish(&output, b"two").is_err());
    assert_eq!(std::fs::read(output).unwrap(), b"one");
    Registry::open(&f.state, true).unwrap();
}
#[test]
fn body_evidence_is_bounded_private_and_not_settlement_proof() {
    let f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    r.reserve_batch("test_run", "one", &["call".into()], 10)
        .unwrap();
    r.dispatching("test_run", "call").unwrap();
    assert!(
        r.finish(
            "test_run",
            "call",
            Outcome::ResponseSaved,
            Some(&vec![0; 1001])
        )
        .is_err()
    );
    r.finish("test_run", "call", Outcome::ResponseSaved, Some(b"body"))
        .unwrap();
    assert!(
        r.finish(
            "test_run",
            "call",
            Outcome::ResponseSaved,
            Some(b"replacement")
        )
        .is_err()
    );
    let report = r.report(None, 10).unwrap();
    assert_eq!(report["cases"][0]["result_hash"], files::hash(b"body"));
    assert_eq!(report["cases"][0]["settlement"], "PENDING");
    assert_eq!(reserved(&r), 20000);
}
#[test]
fn committed_reservation_survives_abrupt_process_exit() {
    let f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    drop(r);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::registry_tests::crash_child",
            "--ignored",
            "--nocapture",
        ])
        .env("TREAZURY_TEST_REGISTRY", &f.state)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(86),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut r = Registry::open(&f.state, false).unwrap();
    assert_eq!(reserved(&r), 20000);
    assert!(
        r.reserve_batch("test_run", "replay", &["call".into()], 10)
            .is_err()
    );
}
#[test]
#[ignore = "subprocess crash helper exercised by parent"]
fn crash_child() {
    let state = std::env::var_os("TREAZURY_TEST_REGISTRY").expect("parent fixture required");
    let mut r = Registry::open(std::path::Path::new(&state), false).unwrap();
    r.reserve_batch("test_run", "committed", &["call".into()], 10)
        .unwrap();
    std::process::exit(86);
}

#[test]
fn legacy_baseline_is_immutable_and_active_treasury_is_refused() {
    use std::io::Write;
    let f = Fixture::new();
    let legacy = f.state.join("qualification");
    files::create_dir(&legacy).unwrap();
    files::create_file(&legacy.join("owner.lock")).unwrap();
    let mut file = files::create_file(&legacy.join("run.sqlite")).unwrap();
    file.write_all(b"historic ledger bytes").unwrap();
    file.sync_all().unwrap();
    drop(file);
    let owner = files::lock(&f.state.join("owner.lock")).unwrap();
    assert!(Registry::authorize(&f.state, &f.auth, 2).is_err());
    drop(owner);
    let legacy_owner = files::lock(&legacy.join("owner.lock")).unwrap();
    assert!(Registry::authorize(&f.state, &f.auth, 2).is_err());
    drop(legacy_owner);
    let r = f.open();
    drop(r);
    assert_eq!(
        std::fs::read(legacy.join("run.sqlite")).unwrap(),
        b"historic ledger bytes"
    );
    let db = rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    let raw: String = db
        .query_row("SELECT baseline FROM identity", [], |r| r.get(0))
        .unwrap();
    let baseline: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        baseline["legacy_file_hashes"]["qualification/run.sqlite"],
        files::hash(b"historic ledger bytes")
    );
    assert!(baseline["payment_attempts"].is_array());
    assert!(baseline["source_preparations"].is_array());
    let mut auth = f.auth.clone();
    auth.id = "next".into();
    drop(db);
    let r = Registry::authorize(&f.state, &auth, 3).unwrap();
    drop(r);
    let db = rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    assert_eq!(
        raw,
        db.query_row::<String, _, _>("SELECT baseline FROM identity", [], |r| r.get(0))
            .unwrap()
    );
}

#[test]
fn draining_child_excludes_stopped_registry_snapshots() {
    let f = Fixture::new();
    let owner = f.open();
    let directory = f.state.join("live-integration");
    let child = std::fs::File::open(&directory).unwrap();
    fs2::FileExt::try_lock_shared(&child).unwrap();
    drop(owner);
    for read_only in [true, false] {
        assert!(Registry::open(&f.state, read_only).is_err());
    }
    drop(child);
    let report = Registry::open(&f.state, true).unwrap();
    let next = std::fs::File::open(directory).unwrap();
    assert!(fs2::FileExt::try_lock_shared(&next).is_err());
    drop(report);
    fs2::FileExt::try_lock_shared(&next).unwrap();
}

#[test]
fn competing_supervisor_cannot_prepare_or_reserve() {
    let f = Fixture::new();
    let mut owner = f.open();
    f.prepare(&mut owner);
    let state = f.state.clone();
    let thread = std::thread::spawn(move || {
        assert!(Registry::open(&state, false).is_err());
    });
    thread.join().unwrap();
    owner
        .reserve_batch("test_run", "only", &["call".into()], 10)
        .unwrap();
    drop(owner);
    let mut next = Registry::open(&f.state, false).unwrap();
    assert!(
        next.reserve_batch("test_run", "again", &["call".into()], 10)
            .is_err()
    );
    assert_eq!(reserved(&next), 20000);
}

#[tokio::test]
async fn commands_observe_historical_configuration_only_runs_without_network() {
    use clap::Parser;
    let mut f = Fixture::new();
    let dir = f._dir.path();
    let deployment = format!(
        r#"version=1
[treasury]
id="{}"
state_dir="state"
key_file="NEVER_READ_KEY"
indexer_url_env="UNSET_INDEXER"
submission_url_env="UNSET_SUBMISSION"
[funding]
confidentiality="public"
[wallets.pool]
mode="zcash_rotation"
reserves={{small={{funding_amount_usdc="2"}}}}
max_api_payment_usdc="0.02"
[sources.api]
spec="https://unreachable.invalid/openapi.json"
[servers.main]
listen="127.0.0.1:18481"
bearer_token_env="UNSET_TOKEN"
wallet="pool"
sources=["api"]
"#,
        f.auth.treasury_id
    );
    let now = x402_treazury::rotation::base::now().unwrap();
    f.manifest.windows[0].not_before = now + 60;
    f.manifest.windows[0].not_after = now + 3600;
    f.manifest.binary = dir.join("not-an-executable");
    std::fs::write(&f.manifest.binary, b"this must only be hashed").unwrap();
    f.manifest.deployment = dir.join("deployment.toml");
    std::fs::write(&f.manifest.deployment, deployment).unwrap();
    let auth = dir.join("authorization.toml");
    std::fs::write(&auth, toml::to_string(&f.auth).unwrap()).unwrap();
    let manifest = dir.join("manifest.toml");
    std::fs::write(&manifest, toml::to_string(&f.manifest).unwrap()).unwrap();
    let mut registry = Registry::authorize(&f.state, &f.auth, now as i64).unwrap();
    let crate::preparation::Inputs { plan, pins, .. } = crate::preparation::collect(&f.manifest, &f.state)
        .await
        .unwrap();
    registry.prepare(&plan, &pins, now as i64).unwrap();
    let mut future = f.manifest.clone();
    future.evidence_dir = dir.to_path_buf();
    let interval = dir.join(format!("{}-tor-run", future.run_id));
    assert!(
        crate::tor::session::open_interval(&registry, &future, false)
            .unwrap()
            .is_none()
    );
    assert!(!interval.exists());
    registry.require_unstarted(&future.run_id).unwrap();
    drop(registry);
    // Historical config-only records remain readable; only complete preparation can run.
    for obsolete in [
        "init",
        "funding-readiness",
        "prepare-catalogs",
        "revise-pins",
        "status",
        "resume",
    ] {
        assert!(crate::Args::try_parse_from(["live_integration", obsolete]).is_err());
    }
    for extra in [vec![], vec!["--run", "test_run", "--eligibility"]] {
        let mut args = vec![
            "live_integration",
            "report",
            "--state-dir",
            f.state.to_str().unwrap(),
        ];
        args.extend(extra);
        let command = crate::Args::try_parse_from(args).unwrap().command;
        assert_eq!(crate::execute(command).await.unwrap(), 0);
    }
    for extra in [
        vec!["--eligibility"],
        vec!["--run", "test_run", "--allow-funding"],
    ] {
        let mut args = vec!["live_integration", "report", "--state-dir", "unused"];
        args.extend(extra);
        assert!(crate::Args::try_parse_from(args).is_err());
    }
    // Reporting a started run retains window observations without suggesting replay.
    let mut r = Registry::open(&f.state, false).unwrap();
    r.begin_execution("test_run", now as i64).unwrap();
    drop(r);
    let output = f.state.join("eligibility.json");
    let command = crate::Args::try_parse_from([
        "live_integration",
        "report",
        "--state-dir",
        f.state.to_str().unwrap(),
        "--run",
        "test_run",
        "--eligibility",
        "--output",
        output.to_str().unwrap(),
    ])
    .unwrap()
    .command;
    assert_eq!(crate::execute(command).await.unwrap(), 0);
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
    assert_eq!(saved["eligibility"]["run_unstarted"], false);
    assert_eq!(saved["eligibility"]["execution_authorized"], false);
    assert_eq!(
        saved["eligibility"]["windows"]["waiting_window"],
        json!(["call"])
    );
    let r = Registry::open(&f.state, true).unwrap();
    assert_eq!(reserved(&r), 0);
    assert_eq!(
        r.report(None, now as i64).unwrap()["execution_available"],
        false
    );
    assert!(!dir.join("NEVER_READ_KEY").exists());
}

#[test]
fn exhausted_cumulative_budget_preserves_unstarted_paid_runs() {
    let mut f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    for id in ["partial", "exhausted"] {
        f.manifest.run_id = id.into();
        f.prepare(&mut r);
    }
    f.manifest.run_id = "unsigned".into();
    f.manifest.start.pools.clear();
    f.pins.resolved_config = crate::tests::planner_scenario("unsigned").1;
    f.manifest.phases[0].pools.clear();
    f.manifest.phases[0].scenario = crate::manifest::Scenario::Unsigned {};
    f.manifest.cases[0].unsigned = true;
    f.manifest.cases[0].reserve_usdc = "0".into();
    f.manifest.limits.total_test_budget_usdc = "0".into();
    f.prepare(&mut r);

    r.begin_execution("test_run", 3).unwrap();
    for (id, at) in [("test_run", 4), ("partial", 6)] {
        r.seed_observation(
            id,
            "application_payment",
            &json!({"case":"call","amount":"20000","attempt_id":id}),
            at,
        )
        .unwrap();
        if id == "test_run" {
            r.begin_execution("partial", 5).unwrap();
        }
    }
    assert!(r.begin_execution("exhausted", 7).is_err());
    r.require_unstarted("exhausted").unwrap();
    assert_eq!(
        r.execution_state("exhausted", "call").unwrap(),
        "UNATTEMPTED"
    );
    r.begin_execution("unsigned", 7).unwrap();
}

#[test]
fn cancellation_inside_admission_preserves_the_single_start(){
    use tokio_util::sync::CancellationToken;
    let f=Fixture::new();
    let mut r=f.open();
    f.prepare(&mut r);
    let run=&f.manifest.run_id;
    let stop=CancellationToken::new();
    let before=reserved(&r);
    assert!(r.admit_execution(run,&stop,||{stop.cancel();Ok(10)}).is_err());
    r.require_unstarted(run).unwrap();
    assert_eq!(reserved(&r),before);
    let fresh=CancellationToken::new();
    assert_eq!(r.admit_execution(run,&fresh,||Ok(11)).unwrap(),911);
    fresh.cancel();
    assert!(r.require_unstarted(run).is_err());
    assert!(r.begin_execution(run,12).is_err());
}

#[test]
fn execution_is_single_use_even_at_the_same_timestamp() {
    let f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    let end = r.begin_execution(&f.manifest.run_id, 10).unwrap();
    assert_eq!(end, 910);
    let snapshot=r.projection(&f.manifest,true).unwrap();
    let windows=crate::resumption::eligibility(&f.manifest,&snapshot,10).unwrap();
    assert_eq!(json!(windows)["original_deadline"],910);
    assert!(crate::resumption::eligibility(&f.manifest,&snapshot,9).is_err());
    assert!(r.begin_execution(&f.manifest.run_id, 10).is_err());
    assert!(r.require_unstarted(&f.manifest.run_id).is_err());
    let report = r.report(Some(&f.manifest.run_id), 10).unwrap();
    let starts = report["runtime_events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "execution_started")
        .count();
    assert_eq!(
        starts, 1,
        "same-second resume must not duplicate the initial boundary"
    );
    assert!(r.begin_execution(&f.manifest.run_id, 20).is_err());
    assert!(r.begin_execution(&f.manifest.run_id, 19).is_err());
    assert!(r.begin_execution(&f.manifest.run_id, end).is_err());
    drop(r);
    let mut replacement = f.auth.clone();
    replacement.id = "new_authority".into();
    let mut r = Registry::authorize(&f.state, &replacement, 30).unwrap();
    assert!(r.begin_execution(&f.manifest.run_id, 30).is_err());
    assert!(
        r.reserve_batch(&f.manifest.run_id, "revoked", &["call".into()], 30)
            .is_err()
    );
    assert_eq!(reserved(&r), 0);
}

#[test]
fn funding_reservations_survive_reopen_and_authority_cannot_erase_them() {
    use x402_treazury::qualification::funding::{self, Limits, Request};
    let mut f = Fixture::new();
    f.auth.cumulative_new_jobs = 2;
    let mut registry = f.open();
    f.prepare(&mut registry);
    // Exercise the ledger independently of execution, which remains disabled.
    let mut db =
        rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    let mut tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    funding::reserve(
        &mut tx,
        "test_run",
        &[Request {
            intent: "bootstrap_a".into(),
            pool: "pool".into(),

        }],
        Limits {
            jobs: 2,

        },
        Limits {
            jobs: 2,

        },
        3,
    )
    .unwrap();
    tx.commit().unwrap();
    drop(db);
    drop(registry);
    let registry = Registry::open(&f.state, true).unwrap();
    let report = registry.report(None, 10).unwrap();
    assert_eq!(report["funding_jobs_reserved"], 1);
    assert_eq!(report["test_budget_used_atomic"], 0);
    assert_eq!(report["funding_permits_available"], false);
    drop(registry);
    f.auth.id = "revoke".into();
    f.auth.cumulative_new_jobs = 0;
    assert!(Registry::authorize(&f.state, &f.auth, 11).is_err());
}

#[test]
fn managed_application_report_distinguishes_admission_from_settlement_and_refuses_duplicates() {
    for version in [0, 2, 3] {
        let f = Fixture::new();
        let mut registry = f.open();
        f.prepare(&mut registry);
        registry
            .reserve_batch("test_run", "batch", &["call".into()], 10)
            .unwrap();
        registry.dispatching("test_run", "call").unwrap();
        registry.seed_observation("test_run", "application_claim", &json!({"case":"call","session":"session","server":"main","source":"api","tool":"api_read","mode":"managed","started_micros":0}), 10).unwrap();
        let mut event = json!({"case":"call","session":"session","pool":"p","pool_name":"pool","wallet":"w","generation":0,"requirements_hash":"hash","address":format!("0x{:040x}",1),"admitted_micros":0,"lifecycle":{"available":false,"reason":"status_observation_unavailable"},"stage":"signed_admission_pending","admission_evidence_version":2,"ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":3,"estimate_atomic":null},"amount":"1","attempt_id":"attempt"});
        if version == 0 {
            event["stage"] = json!("admitted_before_signing");
            event
                .as_object_mut()
                .unwrap()
                .remove("admission_evidence_version");
        } else {
            event["admission_evidence_version"] = json!(version);
        }
        registry
            .seed_observation("test_run", "application_payment", &event, 10)
            .unwrap();
        if version != 2 {
            assert!(registry.application_evidence("test_run").is_err());
            continue;
        }
        let evidence = registry.application_evidence("test_run").unwrap();
        assert_eq!(evidence["payment_attempts_correlated"], 1);
        assert!(evidence["scope"].as_str().unwrap().contains("settlement"));
        registry
            .seed_observation("test_run", "application_payment", &event, 10)
            .unwrap();
        assert!(registry.application_evidence("test_run").is_err());
    }
}

#[test]
fn managed_response_never_establishes_settlement_or_refunds_reservation() {
    for body in [None, Some(b"{\"result\":{\"isError\":false}}".as_slice())] {
        let f = Fixture::new();
        let mut r = f.open();
        f.prepare(&mut r);
        r.reserve_batch("test_run", "batch", &["call".into()], 10)
            .unwrap();
        r.dispatching("test_run", "call").unwrap();
        r.finish_managed("test_run", "call", body, true).unwrap();
        let report = r.report(Some("test_run"), 11).unwrap();
        assert_eq!(report["cases"][0]["settlement"], "PENDING");
        assert_eq!(
            report["cases"][0]["execution"],
            if body.is_some() {
                "COMPLETED"
            } else {
                "TRANSPORT_UNCERTAIN"
            }
        );
        assert_eq!(reserved(&r), 20000);
        assert!(r.finish_managed("test_run", "call", body, true).is_err());
        drop(r);
        let r = Registry::open(&f.state, false).unwrap();
        assert_eq!(
            r.report(Some("test_run"), 12).unwrap()["cases"][0]["settlement"],
            "PENDING"
        );
    }
}

#[test]
fn settlement_observation_requires_canonical_reason_or_drained_unsigned_evidence() {
    for (state, reason, closed, expected) in [
        ("RESOLVED", Some("USED"), false, "USED"),
        ("RESOLVED", Some("EXPIRED_UNUSED"), false, "EXPIRED_UNUSED"),
        ("RESOLVED", None, true, "PENDING"),
        ("POSSIBLY_SUBMITTED", None, true, "PENDING"),
        ("MISSING", None, false, "PENDING"),
        ("MISSING", None, true, "NOT_SIGNED"),
    ] {
        let f = with_dependent_phase(Fixture::new());
        let mut r = f.open();
        f.prepare(&mut r);
        r.reserve_batch("test_run", "batch", &["call".into()], 10)
            .unwrap();
        r.dispatching("test_run", "call").unwrap();
        r.seed_observation("test_run", "application_claim", &json!({"case":"call","session":"session","server":"main","source":"api","tool":"api_read","mode":"managed","started_micros":0}), 10).unwrap();
        r.seed_observation(
            "test_run",
            "application_finished",
            &json!({"case":"call","session":"session","is_error":false,"elapsed_ms":0,"finished_micros":1}),
            10,
        )
        .unwrap();
        r.seed_observation("test_run", "application_payment", &json!({"case":"call","session":"session","admitted_micros":0,"pool_name":"pool","requirements_hash":"hash","lifecycle":{"available":false,"reason":"status_observation_unavailable"},"address":format!("0x{:040x}",1),"stage":"signed_admission_pending","admission_evidence_version":2,"ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":3,"estimate_atomic":null},"amount":"1","attempt_id":"attempt","pool":"p","wallet":"w","generation":0}), 10).unwrap();
        r.finish_managed("test_run", "call", Some(EMPTY_MCP_SUCCESS), true)
            .unwrap();
        let mut snapshot = json!({"treasury_status":{"treasury_id":f.manifest.treasury_id},"payment_attempts":[],"payment_resolutions":[]});
        if state != "MISSING" {
            snapshot["payment_attempts"] = json!([{"id":"attempt","pool":"p","wallet":"w","generation":0,"payer":format!("0x{:040x}",1),"requirements_hash":"hash","amount":"1","state":state}]);
        }
        if let Some(reason) = reason {
            snapshot["payment_resolutions"] = json!([{"attempt_id":"attempt","outcome":reason,"height":12,"hash":format!("0x{:064x}",2),"block_time":100}]);
            let mut wrong = snapshot.clone();
            wrong["payment_attempts"][0]["wallet"] = json!("different");
            assert!(r.apply_settlement("test_run", &wrong, closed).is_err());
        }
        r.apply_settlement("test_run", &snapshot, closed).unwrap();
        r.apply_settlement("test_run", &snapshot, closed).unwrap();
        let report = r.report(Some("test_run"), 12).unwrap();
        assert_eq!(
            report["cases"][0]["settlement"], expected,
            "{state}/{reason:?}/{closed}"
        );
        let events = report["runtime_events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "payment_observed")
            .count();
        assert_eq!(events, usize::from(expected != "PENDING"));
        assert_dependency_reservation(&mut r, false);
        assert_eq!(reserved(&r), 20000);
    }
}

#[test]
fn interrupted_cases_reconcile_exactly_once_without_replay() {
    for execution in ["DISPATCHING", "RESPONSE_SAVED", "TRANSPORT_UNCERTAIN"] {
        let mut f = Fixture::new();
        let mut peer = f.manifest.cases[0].clone();
        peer.id = "peer".into();
        f.manifest.cases.push(peer);
        let ids = vec!["call".into(), "peer".into()];
        f.manifest.phases[0].cases = ids.clone();
        f.manifest.phases[0].scenario = crate::manifest::Scenario::Concurrency {
            batches: vec![ids.clone()],
        };
        let mut r = f.open();
        f.prepare(&mut r);
        r.reserve_batch("test_run", "batch", &ids, 10)
            .unwrap();
        for (id, attempt) in [("call", "attempt"), ("peer", "healthy")] {
            r.dispatching("test_run", id).unwrap();
            r.seed_observation("test_run", "application_claim", &json!({"case":id,"session":"session","server":"main","source":"api","tool":"api_read","mode":"managed","started_micros":0}), 10).unwrap();
            r.seed_observation(
                "test_run",
                "application_finished",
                &json!({"case":id,"session":"session","is_error":false,"elapsed_ms":0,"finished_micros":1}),
                10,
            )
            .unwrap();
            r.seed_observation("test_run", "application_payment", &json!({"case":id,"session":"session","admitted_micros":0,"pool_name":"pool","requirements_hash":"hash","lifecycle":{"available":false,"reason":"status_observation_unavailable"},"address":format!("0x{:040x}",1),"stage":"signed_admission_pending","admission_evidence_version":2,"ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":3,"estimate_atomic":null},"amount":"1","attempt_id":attempt,"pool":"p","wallet":"w","generation":0}), 10).unwrap();
        }
        r.finish_managed("test_run", "peer", Some(EMPTY_MCP_SUCCESS), true).unwrap();
        if execution == "RESPONSE_SAVED" {
            r.finish("test_run","call", Outcome::ResponseSaved,Some(EMPTY_MCP_SUCCESS)).unwrap();
        } else if execution == "TRANSPORT_UNCERTAIN" {
            r.finish_managed("test_run","call",None,false).unwrap();
        }
        let run = "test_run";
        let owner = files::lock(&f.state.join("owner.lock")).unwrap();
        assert!(r.observe_settlement(run,true).is_err());
        drop(owner);
        r.seed_observation(run,"application_receipt",&json!({"case":"call","session":"session","attempt_id":"attempt","receipt":{
            "classification":"seller_success","network":"eip155:8453","transaction":format!("0x{:064x}",2),"payer":format!("0x{:040x}",3)}}),11).unwrap();
        assert!(r.application_evidence(run).is_err());
        let mut snapshot = json!({"treasury_status":{"treasury_id":f.manifest.treasury_id},
            "payment_attempts":[{"id":"attempt","pool":"p","wallet":"w","generation":0,
                "payer":format!("0x{:040x}",1),"requirements_hash":"hash","amount":"1","state":"POSSIBLY_SUBMITTED"}],
            "payment_resolutions":[]});
        let mut peer = snapshot["payment_attempts"][0].clone();
        peer["id"] = json!("healthy");
        snapshot["payment_attempts"].as_array_mut().unwrap().push(peer);
        let db = report_db(&f);
        db.execute("UPDATE cases SET execution='RESERVED' WHERE id='call'", []).unwrap();
        assert!(r.apply_settlement(run,&snapshot,true).is_err());
        db.execute("UPDATE cases SET execution=?1 WHERE id='call'", [execution]).unwrap();
        r.apply_settlement(run,&snapshot,true).unwrap();
        drop(r);
        let mut r = Registry::open(&f.state,false).unwrap();
        snapshot["payment_attempts"][0]["state"] = json!("RESOLVED");
        snapshot["payment_resolutions"] = json!([{"attempt_id":"attempt","outcome":"EXPIRED_UNUSED",
            "height":12,"hash":format!("0x{:064x}",2),"block_time":100}]);
        snapshot["payment_attempts"][1]["state"] = json!("RESOLVED");
        snapshot["payment_resolutions"].as_array_mut().unwrap().push(json!({
            "attempt_id":"healthy","outcome":"USED","height":13,
            "hash":format!("0x{:064x}",3),"block_time":101
        }));
        for field in ["payer","requirements_hash"] {
            let mut wrong = snapshot.clone();
            wrong["payment_attempts"][0][field] = json!(format!("0x{:040x}",8));
            assert!(r.apply_settlement(run,&wrong,true).is_err());
        }
        db.execute("INSERT INTO events(run,kind,detail,at) SELECT 'other',kind,detail,at FROM events WHERE kind='application_payment'", []).unwrap();
        assert!(r.apply_settlement(run,&snapshot,true).is_err());
        db.execute("DELETE FROM events WHERE run='other'", []).unwrap();
        r.apply_settlement(run,&snapshot,false).unwrap();
        if execution == "RESPONSE_SAVED" {
            assert_eq!(r.report(None,12).unwrap()["cases"][0]["settlement"], "EXPIRED_UNUSED");
        }
        r.apply_settlement(run,&snapshot,true).unwrap();
        r.apply_settlement(run,&snapshot,true).unwrap();
        snapshot["payment_resolutions"][0]["height"] = json!(13);
        assert!(r.apply_settlement(run,&snapshot,true).is_err());
        let report = r.report(None,12).unwrap();
        assert_eq!(report["cases"][0]["execution"],execution);
        assert_eq!(report["cases"][0]["semantic"],"UNOBSERVED");
        assert_eq!(report["cases"][0]["settlement"],"EXPIRED_UNUSED");
        assert_eq!(report["cases"][1]["settlement"],"USED");
        assert_eq!(report["test_budget_used_atomic"],2);
        assert_eq!(report["api_reserved_atomic"],40000);
        assert_eq!(report["runtime_events"].as_array().unwrap().iter().filter(|e| e["kind"]=="payment_observed").count(),2);
        assert!(r.reserve_batch(run,"replay",&["call".into()],12).is_err());
        assert!(r.application_evidence(run).is_err());
    }
}

#[test]
fn later_success_never_hides_an_earlier_pending_authorization() {
    for earlier in [None, Some("EXPIRED_UNUSED"), Some("USED")] {
        let f = with_dependent_phase(Fixture::new());
        let mut r = f.open();
        f.prepare(&mut r);
        r.reserve_batch("test_run", "batch", &["call".into()], 10)
            .unwrap();
        r.dispatching("test_run", "call").unwrap();
        r.seed_observation("test_run","application_claim",&json!({"case":"call","session":"s","server":"main","source":"api","tool":"api_read","mode":"managed","started_micros":0}),10).unwrap();
        r.seed_observation(
            "test_run",
            "application_finished",
            &json!({"case":"call","session":"s","is_error":false,"elapsed_ms":0,"finished_micros":1}),
            10,
        )
        .unwrap();
        let mut attempts = Vec::new();
        let mut resolutions = Vec::new();
        for (id, outcome) in [("a", earlier), ("b", Some("USED"))] {
            r.seed_observation("test_run","application_payment",&json!({"case":"call","session":"s","admitted_micros":0,"pool_name":"pool","requirements_hash":"hash","lifecycle":{"available":false,"reason":"status_observation_unavailable"},"stage":"signed_admission_pending","admission_evidence_version":2,"ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":3,"estimate_atomic":null},"amount":"1","address":format!("0x{:040x}",1),"attempt_id":id,"pool":"p","wallet":id,"generation":0}),10).unwrap();
            attempts.push(json!({"id":id,"pool":"p","wallet":id,"generation":0,"payer":format!("0x{:040x}",1),"requirements_hash":"hash","amount":"1","state":if outcome.is_some(){"RESOLVED"}else{"POSSIBLY_SUBMITTED"}}));
            if let Some(outcome) = outcome {
                resolutions.push(json!({"attempt_id":id,"outcome":outcome,"height":12,"hash":format!("0x{:064x}",2),"block_time":100}));
            }
        }
        r.finish_managed("test_run", "call", Some(EMPTY_MCP_SUCCESS), true)
            .unwrap();
        let snapshot = json!({"treasury_status":{"treasury_id":f.manifest.treasury_id},"payment_attempts":attempts,"payment_resolutions":resolutions});
        r.apply_settlement("test_run", &snapshot, true).unwrap();
        let report = r.report(Some("test_run"), 12).unwrap();
        assert_eq!(
            report["cases"][0]["settlement"],
            if earlier.is_some() { "USED" } else { "PENDING" }
        );
        assert_eq!(reserved(&r), 20000);
        assert_eq!(
            r.application_evidence("test_run").unwrap()["payment_attempts_correlated"],
            2
        );
        assert!(r.verified_debits("test_run").unwrap().is_empty());
        let payer = format!("0x{:040x}", 1);
        let transaction = format!("0x{:064x}", 2);
        let receipt = json!({"case":"call","session":"s","attempt_id":"b","receipt":{
            "classification":"seller_success","network":"eip155:8453","transaction":transaction,"payer":payer}});
        r.seed_observation("test_run", "application_receipt", &receipt, 12)
            .unwrap();
        let proof = json!({"case":"call","session":"s","attempt_id":"b","status":"verified","proof":{
            "transaction":transaction,"block_height":42,"block_hash":format!("0x{:064x}",4),
            "payer":payer,"payee":format!("0x{:040x}",5),"nonce":format!("0x{:064x}",6),"amount_atomic":"1"}});
        r.record_receipt_observations("test_run", std::slice::from_ref(&proof), 12)
            .unwrap();
        if earlier == Some("EXPIRED_UNUSED") {
            let db = report_db(&f);
            let old: String = db
                .query_row(
                    "SELECT detail FROM events WHERE kind='payment_observed'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let mut invalid: Value = serde_json::from_str(&old).unwrap();
            let row = invalid["attempts"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|r| r["attempt_id"] == "a")
                .unwrap();
            row["resolution"]["hash"] = json!("malformed");
            db.execute(
                "UPDATE events SET detail=?1 WHERE kind='payment_observed'",
                [invalid.to_string()],
            )
            .unwrap();
            assert!(r.verified_debits("test_run").is_err());
            db.execute(
                "UPDATE events SET detail=?1 WHERE kind='payment_observed'",
                [old],
            )
            .unwrap();
            for (kind, field, bad, original) in [
                (
                    "application_payment",
                    "stage",
                    "invalid",
                    "signed_admission_pending",
                ),
                ("application_claim", "session", "different", "s"),
            ] {
                let update = |value: &str| {
                    db.execute(
                        "UPDATE events SET detail=json_set(detail,?1,?2) WHERE kind=?3",
                        rusqlite::params![format!("$.{field}"), value, kind],
                    )
                    .unwrap()
                };
                update(bad);
                assert!(r.application_evidence("test_run").is_err());
                assert!(r.reserve_batch("test_run","invalid_admission",&["next".into()],12).is_err());
                assert_eq!(r.execution_state("test_run","next").unwrap(),"UNATTEMPTED");
                assert_eq!(reserved(&r),20000);
                update(original);
            }
            for (field,value) in [
                ("payer",format!("0x{:040x}",3)),
                ("network","eip155:1".into()),
            ] {
                db.execute("UPDATE events SET detail=json_set(detail,?1,?2) WHERE kind='application_receipt'",rusqlite::params![format!("$.receipt.{field}"),value]).unwrap();
                assert!(r.application_evidence("test_run").is_err());
                assert!(r.verified_debits("test_run").is_err());
                assert!(r.reserve_batch("test_run","invalid_receipt",&["next".into()],12).is_err());
                assert_eq!(r.execution_state("test_run","next").unwrap(),"UNATTEMPTED");
                assert_eq!(reserved(&r),20000);
                db.execute("UPDATE events SET detail=?1 WHERE kind='application_receipt'",[receipt.to_string()]).unwrap();
            }
            let mut positional = proof.clone();
            let p = &proof["proof"];
            positional["proof"] = json!([p["transaction"],p["block_height"],p["block_hash"],
                p["payer"],p["payee"],p["amount_atomic"],p["nonce"]]);
            db.execute("UPDATE events SET detail=?1 WHERE kind='application_debit_verified'",[positional.to_string()]).unwrap();
            assert!(r.verified_debits("test_run").is_err());
            assert!(r.reserve_batch("test_run", "positional", &["next".into()], 12).is_err());
            assert_eq!(r.execution_state("test_run", "next").unwrap(), "UNATTEMPTED");
            assert_eq!(reserved(&r), 20000);
            db.execute("UPDATE events SET detail=?1 WHERE kind='application_debit_verified'",[proof.to_string()]).unwrap();
            for field in ["$.extra", "$.proof.extra"] {
                db.execute("UPDATE events SET detail=json_set(detail,?1,1) WHERE kind='application_debit_verified'",[field]).unwrap();
                assert!(r.verified_debits("test_run").is_err());
                assert!(r.reserve_batch("test_run", "unknown", &["next".into()], 12).is_err());
                assert_eq!(r.execution_state("test_run", "next").unwrap(), "UNATTEMPTED");
                assert_eq!(reserved(&r), 20000);
                db.execute("UPDATE events SET detail=?1 WHERE kind='application_debit_verified'",[proof.to_string()]).unwrap();
            }
            let misplaced = json!({"case":"next","outcome":"EXPIRED_UNUSED","owner_closed":true,
                "attempts":[{"attempt_id":"b","resolution":{"attempt_id":"b","outcome":"EXPIRED_UNUSED","height":12,"hash":format!("0x{:064x}",2),"block_time":100}}]});
            db.execute("INSERT INTO events(run,kind,detail,at) VALUES('test_run','payment_observed',?1,12)",[misplaced.to_string()]).unwrap();
            assert!(r.verified_debits("test_run").is_err());
            assert!(r.reserve_batch("test_run", "misplaced", &["next".into()], 12).is_err());
            assert_eq!(r.execution_state("test_run", "next").unwrap(), "UNATTEMPTED");
            assert_eq!(reserved(&r), 20000);
            db.execute("DELETE FROM events WHERE seq=last_insert_rowid()", []).unwrap();
            for status in ["pending", "duplicate"] {
                if status == "pending" {
                    db.execute("UPDATE events SET detail=json_set(detail,'$.status','pending') WHERE kind='application_debit_verified'", []).unwrap();
                } else {
                    db.execute("INSERT INTO events(run,kind,detail,at) SELECT run,kind,json_set(detail,'$.proof.nonce',?1),at FROM events WHERE kind='application_debit_verified'", [format!("0x{:064x}", 99)]).unwrap();
                }
                assert!(r.verified_debits("test_run").is_err());
                assert!(r.reserve_batch("test_run", "conflict", &["next".into()], 12).is_err());
                assert_eq!(r.execution_state("test_run", "next").unwrap(), "UNATTEMPTED");
                assert_eq!(reserved(&r), 20000);
                if status == "pending" {
                    db.execute("UPDATE events SET detail=json_set(detail,'$.status','verified') WHERE kind='application_debit_verified'", []).unwrap();
                } else {
                    db.execute("DELETE FROM events WHERE seq=last_insert_rowid()", []).unwrap();
                }
            }
        }
        if earlier.is_some(){
            // A second transaction cannot revive an unused authorization or
            // provide two independent proofs for the same payer and nonce.
            let mut second=receipt.clone();
            second["attempt_id"]=json!("a");
            second["receipt"]["transaction"]=json!(format!("0x{:064x}",77));
            r.seed_observation("test_run","application_receipt",&second,12).unwrap();
            let mut conflict=proof.clone();
            conflict["attempt_id"]=json!("a");
            conflict["proof"]["transaction"]=second["receipt"]["transaction"].clone();
            if earlier==Some("EXPIRED_UNUSED") {
                conflict["proof"]["nonce"]=json!(format!("0x{:064x}",88));
            }
            let db=report_db(&f);
            db.execute("INSERT INTO events(run,kind,detail,at) VALUES('test_run','application_debit_verified',?1,12)",[conflict.to_string()]).unwrap();
            assert!(r.verified_debits("test_run").is_err());
            assert!(r.reserve_batch("test_run","invalid",&["next".into()],12).is_err());
            assert_eq!(r.execution_state("test_run","next").unwrap(),"UNATTEMPTED");
            assert_eq!(reserved(&r),20000);
            db.execute("DELETE FROM events WHERE seq=last_insert_rowid()",[]).unwrap();
        }
        // One verified debit covers the case only if the other attempt expired unused.
        assert_dependency_reservation(&mut r, earlier == Some("EXPIRED_UNUSED"));
    }
}
#[test]
fn seller_receipts_are_correlated_but_never_promoted_to_chain_evidence() {
    let f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    r.reserve_batch("test_run", "batch", &["call".into()], 10)
        .unwrap();
    r.dispatching("test_run", "call").unwrap();
    let payer = format!("0x{:040x}", 1);
    r.seed_observation("test_run","application_claim",&json!({"case":"call","session":"s","server":"main","source":"api","tool":"api_read","mode":"managed","started_micros":0}),10).unwrap();
    r.seed_observation("test_run","application_payment",&json!({"case":"call","session":"s","admitted_micros":0,"pool_name":"pool","requirements_hash":"hash","lifecycle":{"available":false,"reason":"status_observation_unavailable"},"pool":"fixture","wallet":"fixture","generation":0,"stage":"signed_admission_pending","admission_evidence_version":2,"ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":3,"estimate_atomic":null},"amount":"1","attempt_id":"a","address":payer}),10).unwrap();
    let receipt = json!({"case":"call","session":"s","attempt_id":"a","receipt":{"classification":"seller_success","network":"eip155:8453","transaction":format!("0x{:064x}",2),"payer":payer}});
    r.seed_observation("test_run", "application_receipt", &receipt, 10)
        .unwrap();
    let evidence = r.application_evidence("test_run").unwrap();
    assert_eq!(evidence["seller_receipts"]["recorded"], 1);
    assert_eq!(
        evidence["seller_receipts"]["classifications"]["seller_success"],
        1
    );
    let report = r.report(Some("test_run"), 10).unwrap();
    assert_ne!(report["cases"][0]["settlement"], "USED");
    assert!(r.verified_debits("test_run").unwrap().is_empty());
    let proof = json!({"case":"call","session":"s","attempt_id":"a","status":"verified","proof":{
        "transaction":format!("0x{:064x}",2),"block_height":42,"block_hash":format!("0x{:064x}",4),
        "payer":payer,"payee":format!("0x{:040x}",5),"nonce":format!("0x{:064x}",6),"amount_atomic":"1"}});
    let before = r.report(Some("test_run"), 10).unwrap();
    let mut wrong = proof.clone();
    wrong["proof"]["amount_atomic"] = json!("2");
    assert!(
        r.record_receipt_observations("test_run", &[wrong], 10)
            .is_err()
    );
    assert_eq!(r.report(Some("test_run"), 10).unwrap(), before);
    r.record_receipt_observations("test_run", &[proof.clone(),proof.clone()], 10)
        .unwrap();
    let after = r.report(Some("test_run"), 10).unwrap();
    r.record_receipt_observations("test_run", std::slice::from_ref(&proof), 11)
        .unwrap();
    assert_eq!(r.report(Some("test_run"), 10).unwrap(), after);
    assert_eq!(reserved(&r), 20000);
    assert_eq!(before["cases"], after["cases"]);
    assert_eq!(r.verified_debits("test_run").unwrap().len(), 1);
    let mut earlier = json!({"case":"call","session":"s","admitted_micros":0,"pool_name":"pool","requirements_hash":"hash","lifecycle":{"available":false,"reason":"status_observation_unavailable"},"pool":"fixture","wallet":"fixture","generation":0,"stage":"signed_admission_pending","admission_evidence_version":2,"ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":3,"estimate_atomic":null},"amount":"1","attempt_id":"earlier","address":payer});
    r.seed_observation("test_run", "application_payment", &earlier, 10)
        .unwrap();
    assert!(
        r.verified_debits("test_run").unwrap().is_empty(),
        "later debit cannot hide unresolved earlier charge"
    );
    let observed = json!({"case":"call","owner_closed":true,"outcome":"USED","attempts":[{"attempt_id":"earlier","resolution":{"attempt_id":"earlier","outcome":"EXPIRED_UNUSED","height":42,"hash":format!("0x{:064x}",4),"block_time":1000}}]});
    r.seed_observation("test_run", "payment_observed", &observed, 10)
        .unwrap();
    assert_eq!(r.verified_debits("test_run").unwrap().len(), 1);
    earlier["attempt_id"] = json!("unknown");
    r.seed_observation("test_run", "application_payment", &earlier, 10)
        .unwrap();
    assert!(r.verified_debits("test_run").unwrap().is_empty());
    let db = rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    db.execute("UPDATE events SET detail=json_set(detail,'$.proof.amount_atomic','2') WHERE kind='application_debit_verified'",[]).unwrap();
    assert!(r.verified_debits("test_run").is_err());
    db.execute(
        "UPDATE events SET detail=?1 WHERE kind='application_debit_verified'",
        [proof.to_string()],
    )
    .unwrap();
    db.execute("UPDATE events SET detail=json_set(detail,'$.receipt.payer',?1) WHERE kind='application_receipt'",
        [format!("0x{:040x}",3)]).unwrap();
    assert!(r.application_evidence("test_run").is_err());
    assert!(r.verified_debits("test_run").is_err());
    db.execute(
        "UPDATE events SET detail=?1 WHERE kind='application_receipt'",
        [receipt.to_string()],
    )
    .unwrap();
    r.seed_observation("test_run", "application_receipt", &receipt, 10)
        .unwrap();
    assert!(r.application_evidence("test_run").is_err());
}

fn rotation_fixture() -> Fixture {
    let mut f = Fixture::new();
    for id in ["extra", "service"] {
        let mut c = f.manifest.cases[0].clone();
        c.id = id.into();
        f.manifest.cases.push(c);
        f.manifest.phases[0].cases.push(id.into());
    }
    f.manifest.limits.total_test_budget_usdc = "0.06".into();
    f.manifest.limits.new_funding_jobs = 1;
    f.auth.cumulative_test_budget_usdc = "0.06".into();
    f.auth.cumulative_new_jobs = 1;
    f.manifest.phases[0].scenario = crate::manifest::Scenario::Rotation {
        refill_slots: 1,
        rounds: vec![crate::manifest::RotationRound {
            pool: "pool".into(),
            expected_price_usdc: "0.014".into(),
            depletion_cases: vec!["call".into(), "extra".into()],
            service_cases: vec!["service".into()],
        }],
    };
    f
}
fn rotation_states(treasury: &str) -> (Value, Value) {
    let wallet = |id, n, role| json!({"id":id,"address":format!("0x{n:040x}"),"balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"role":role,"target":"2000000","destination_recorded":role!="ALLOCATED"});
    let before = json!({"schema_version":2,"state_schema_version":23,"treasury_id":treasury,"pools":[{"id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":0,"addresses":[wallet("a",1,"ACTIVE"),wallet("b",2,"READY")],"reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":0,"wallet_id":"b","destination_ready":true}]}],"funding_jobs":[],"source_operations":[]});
    let after = json!({"schema_version":2,"state_schema_version":23,"treasury_id":treasury,"pools":[{"id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":0,"addresses":[wallet("a",1,"RETAINED"),wallet("b",2,"ACTIVE"),wallet("c",3,"ALLOCATED")],"reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":1,"wallet_id":"c","destination_ready":false}]}],"funding_jobs":[{"id":"job","pool_id":"p","pool_name":"pool","wallet_id":"c","recipient":format!("0x{:040x}",3),"target":"2000000","operation_id":"op","complete":false,"quoted":false,"source_status":null,"credit_recorded":false,"provider_outcome":null,"timed_out":false}],"source_operations":[]});
    (before, after)
}

#[test]
fn capacity_consumption_vacancy_durably_stops_depletion_before_refill_allocation() {
    let f = rotation_fixture();
    let mut r = f.open();
    f.prepare(&mut r);
    let run = &f.manifest.run_id;
    let (before, mut after) = rotation_states(&f.manifest.treasury_id);
    after["pools"][0]["addresses"].as_array_mut().unwrap().pop();
    after["pools"][0]["reserve_claims"] = json!([{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":1,"wallet_id":null,"destination_ready":false}]);
    after["funding_jobs"] = json!([]);
    r.reserve_batch(run, "first", &["call".into()], 10).unwrap();
    r.dispatching(run, "call").unwrap();
    r.finish_managed(run, "call", Some(EMPTY_MCP_SUCCESS), true).unwrap();
    assert_eq!(
        r.stop_depletion(run, "smoke", 0, &before, &after, 10)
            .unwrap(),
        vec!["extra"]
    );
    assert_eq!(reserved(&r), 20000);
    drop(r);
    let mut r = Registry::open(&f.state, false).unwrap();
    assert!(r.validated_skips(run).unwrap().contains("extra"));
    assert!(
        r.reserve_batch(run, "replay", &["extra".into()], 11)
            .is_err()
    );
    assert_eq!(r.execution_state(run, "service").unwrap(), "UNATTEMPTED");
}

#[test]
fn rotation_boundary_durably_skips_only_unused_tail_without_refunding_attempts() {
    let f = rotation_fixture();
    let mut r = f.open();
    f.prepare(&mut r);
    let run = &f.manifest.run_id;
    let (before, after) = rotation_states(&f.manifest.treasury_id);
    assert!(
        r.stop_depletion(run, "smoke", 0, &before, &after, 10)
            .is_err()
    );
    r.reserve_batch(run, "first", &["call".into()], 10).unwrap();
    assert!(
        r.stop_depletion(run, "smoke", 0, &before, &after, 10)
            .is_err()
    );
    r.dispatching(run, "call").unwrap();
    assert!(
        r.stop_depletion(run, "smoke", 0, &before, &after, 10)
            .is_err()
    );
    r.finish_managed(run, "call", Some(EMPTY_MCP_SUCCESS), true).unwrap();
    let mut bad = after.clone();
    bad["pools"][0]["generation"] = json!(2);
    assert!(
        r.stop_depletion(run, "smoke", 0, &before, &bad, 10)
            .is_err()
    );
    assert_eq!(r.execution_state(run, "extra").unwrap(), "UNATTEMPTED");
    assert_eq!(
        r.stop_depletion(run, "smoke", 0, &before, &after, 10)
            .unwrap(),
        vec!["extra"]
    );
    assert_eq!(reserved(&r), 20000);
    drop(r);
    let mut r = Registry::open(&f.state, false).unwrap();
    assert!(r.validated_skips(run).unwrap().contains("extra"));
    assert!(
        r.stop_depletion(run, "smoke", 0, &before, &after, 11)
            .is_err()
    );
    assert!(
        r.reserve_batch(run, "replay", &["extra".into()], 11)
            .is_err()
    );
    assert!(r.dispatching(run, "extra").is_err());
    let report = r.report(Some(run), 11).unwrap();
    let skipped = report["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["case"] == "extra")
        .unwrap();
    assert_eq!(skipped["reservation_atomic"], 20000);
    assert_eq!(skipped["charged_reservation_atomic"], 0);
    assert_eq!(skipped["semantic"], "NOT_EXECUTED");
    // A malformed saved promotion cannot authorize service or charge its budget.
    let db = report_db(&f);
    let original: String = db
        .query_row("SELECT detail FROM events WHERE kind='rotation_promotion'", [], |row| row.get(0))
        .unwrap();
    let mut malformed: Value = x402_treazury::config_io::parse_json(original.as_bytes()).unwrap();
    malformed["after"]["funding_jobs"][0] = json!([
        "job","p","c",format!("0x{:040x}",3),"2000000","pool","op",false,null,null,false,false,false
    ]);
    let replace = |detail: &str| {
        assert_eq!(db.execute("UPDATE events SET detail=?1 WHERE kind='rotation_promotion'", [detail]).unwrap(), 1);
    };
    replace(&malformed.to_string());
    assert!(r.reserve_batch(run, "service_batch", &["service".into()], 11).is_err());
    assert_eq!(r.execution_state(run, "service").unwrap(), "UNATTEMPTED");
    replace(&original);
    assert_eq!(reserved(&r), 20000);
    r.reserve_batch(run, "service_batch", &["service".into()], 11)
        .unwrap();
    assert_eq!(reserved(&r), 40000);
    let old = json!({"case":"call","attempt_id":"earlier","amount":"7"});
    r.seed_observation(run, "application_payment", &old, 12).unwrap();
    assert!(r.validated_skips(run).is_err());
    for selected in [Some(run.as_str()), None] {
        let report = r.report(selected,12).unwrap();
        assert_eq!(report["test_budget_used_atomic"], 7);
        assert!(report["runtime_events"].as_array().unwrap().iter().any(|e| e["detail"] == old));
    }
    r.seed_observation(run, "application_claim", &json!({"case":"extra"}), 12)
        .unwrap();
    assert!(r.validated_skips(run).is_err());
    assert!(r.report(None, 12).is_err());
    assert!(r.report(Some(run), 12).is_err());
    db.execute("UPDATE events SET detail=?1 WHERE kind='application_claim'", [r#"{"case":"extra","case":"call"}"#]).unwrap();
    assert!(r.report(None, 12).is_err());
    db.execute("DELETE FROM events WHERE kind='application_claim'", []).unwrap();
    assert!(r.report(None, 12).is_ok());
    db.execute("DELETE FROM cases WHERE id='extra'", []).unwrap();
    assert!(r.report(None, 12).is_err());
    db.execute("DELETE FROM cases WHERE run=?1", [run]).unwrap();
    assert!(r.report(None, 12).is_err());
    assert!(r.report(Some(run), 12).is_err());
}
#[test]
fn rotation_boundary_refuses_inflight_tail_and_premature_service_atomically() {
    for id in ["extra", "service"] {
        let f = rotation_fixture();
        let mut r = f.open();
        f.prepare(&mut r);
        let run = &f.manifest.run_id;
        r.reserve_batch(run, "first", &["call".into()], 10).unwrap();
        r.dispatching(run, "call").unwrap();
        r.finish_managed(run, "call", None, false).unwrap();
        r.reserve_batch(run, "next", &[id.into()], 10).unwrap();
        let (before, after) = rotation_states(&f.manifest.treasury_id);
        assert!(
            r.stop_depletion(run, "smoke", 0, &before, &after, 10)
                .is_err()
        );
        assert!(r.validated_skips(run).unwrap().is_empty());
        assert_eq!(reserved(&r), 40000);
        assert_eq!(r.execution_state(run, id).unwrap(), "RESERVED");
    }
}

#[test]
fn rotation_boundaries_require_new_jobs_and_consecutive_reserve_claims() {
    let mut f = rotation_fixture();
    let mut second = match &f.manifest.phases[0].scenario {
        crate::manifest::Scenario::Rotation { rounds, .. } => rounds[0].clone(),
        _ => unreachable!(),
    };
    second.depletion_cases = vec!["second".into()];
    second.service_cases = vec!["second_service".into()];
    for id in ["second", "second_service"] {
        let mut c = f.manifest.cases[0].clone();
        c.id = id.into();
        f.manifest.cases.push(c);
        f.manifest.phases[0].cases.push(id.into());
    }
    let first = match &f.manifest.phases[0].scenario {
        crate::manifest::Scenario::Rotation { rounds, .. } => rounds[0].clone(),
        _ => unreachable!(),
    };
    f.manifest.phases[0].scenario = crate::manifest::Scenario::Lifecycle {
        refill_slots: 2,
        restart: crate::manifest::Restart::QueuedRefill,
        rounds: vec![first, second],
    };
    f.auth.cumulative_test_budget_usdc = "0.1".into();
    f.auth.cumulative_new_jobs = 2;
    f.manifest.limits.total_test_budget_usdc = "0.1".into();
    f.manifest.limits.new_funding_jobs = 2;
    let mut r = f.open();
    f.prepare(&mut r);
    let run = &f.manifest.run_id;
    let (before, after) = rotation_states(&f.manifest.treasury_id);
    let finish = |r: &mut Registry, id: &str| {
        r.reserve_batch(run, id, &[id.into()], 10).unwrap();
        r.dispatching(run, id).unwrap();
        r.finish_managed(run, id, Some(EMPTY_MCP_SUCCESS), true).unwrap();
    };
    finish(&mut r, "call");
    r.stop_depletion(run, "smoke", 0, &before, &after, 10)
        .unwrap();
    finish(&mut r, "service");
    finish(&mut r, "second");
    let mut reused = after.clone();
    reused["funding_jobs"][0]["id"] = json!("different_job");
    assert!(
        r.stop_depletion(run, "smoke", 1, &before, &reused, 10)
            .is_err()
    );
    let mut ready = after;
    ready["pools"][0]["addresses"][2]["role"] = json!("READY");
    ready["pools"][0]["addresses"][2]["destination_recorded"] = json!(true);
    ready["pools"][0]["reserve_claims"][0]["destination_ready"] = json!(true);
    ready["funding_jobs"][0]["complete"] = json!(true);
    ready["funding_jobs"][0]["credit_recorded"] = json!(true);
    ready["funding_jobs"][0]["source_status"] = json!("CONFIRMED");
    ready["funding_jobs"][0]["quoted"] = json!(true);
    let mut rotated = ready.clone();
    rotated["pools"][0]["addresses"][1]["role"] = json!("RETAINED");
    rotated["pools"][0]["addresses"][2]["role"] = json!("ACTIVE");
    let address = format!("0x{:040x}", 4);
    rotated["pools"][0]["addresses"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"d","address":address,"balance_estimate_atomic":"0","low_balance":false,"destination_disputed":null,"role":"ALLOCATED","target":"2000000","destination_recorded":false}));
    rotated["pools"][0]["reserve_claims"] = json!([{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":2,"wallet_id":"d","destination_ready":false}]);
    rotated["funding_jobs"].as_array_mut().unwrap().push(json!({"id":"second_job","operation_id":"second_op","pool_id":"p","pool_name":"pool","wallet_id":"d","recipient":address,"target":"2000000","complete":false,"quoted":false,"source_status":null,"credit_recorded":false,"provider_outcome":null,"timed_out":false}));
    // A coherent boundary may consume the next slot, but cannot change the
    // existing group's identity between rounds.
    let mut changed_before = ready.clone();
    let mut changed_after = rotated.clone();
    changed_before["pools"][0]["generation"] = json!(2);
    changed_after["pools"][0]["generation"] = json!(2);
    assert_eq!(
        crate::lifecycle::consumed_reserve(
            &changed_before,
            &changed_after,
            "p"
        )
        .unwrap()
        .as_deref(),
        Some("second_job"),
    );
    assert_eq!(
        r.stop_depletion(run, "smoke", 1, &changed_before, &changed_after, 10)
            .unwrap_err()
            .to_string(),
        "rotation boundaries reused or skipped a generation",
    );
    assert_eq!(reserved(&r), 60000);
    let mut skipped_claim = rotated.clone();
    skipped_claim["pools"][0]["reserve_claims"][0]["generation"] = json!(3);
    assert!(
        r.stop_depletion(run, "smoke", 1, &ready, &skipped_claim, 10)
            .is_err()
    );
    assert_eq!(reserved(&r), 60000);
    assert!(
        r.stop_depletion(run, "smoke", 1, &ready, &rotated, 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(r.validated_skips(run).unwrap().len(), 1);
    assert_eq!(reserved(&r), 60000);
}

#[test]
fn pool_observation_requests_are_single_pending_and_responses_are_correlated() {
    let f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    let run = &f.manifest.run_id;
    let binding = x402_treazury::qualification::Binding {
        version: 1,
        run: run.clone(),
        session: "session".into(),
        registry: f.state.join("live-integration/registry.sqlite"),
        pin_digest: "fixture".into(),
        config_sha256: "fixture".into(),
        expires_at: 100,
    };
    r.seed_observation(
        run,
        "application_session",
        &serde_json::to_value(binding).unwrap(),
        3,
    )
    .unwrap();
    assert!(
        r.request_pool_observation(run, "p", "unselected", 10)
            .is_err()
    );
    assert!(r.request_pool_observation(run, "p", "pool", 100).is_err());
    let request = r.request_pool_observation(run, "p", "pool", 10).unwrap();
    assert!(r.pool_observation(run, &request).unwrap().is_none());
    assert!(r.request_pool_observation(run, "p", "pool", 11).is_err());
    let response = json!({"request":request,"pool":"p","pool_name":"pool","session":"session",
        "query_started_micros":10,"observed_micros":20,"balances":{},"state":{"treasury_id":f.manifest.treasury_id}});
    r.seed_observation(run, "application_pool_observation", &response, 12)
        .unwrap();
    assert_eq!(
        serde_json::to_value(r.pool_observation(run, &request).unwrap().unwrap()).unwrap(),
        response
    );
    let db = report_db(&f);
    for (kind, key) in [
        ("application_session", "session"),
        ("pool_observation_requested", "pool"),
        ("application_pool_observation", "treasury_id"),
    ] {
        let original: String = db.query_row(
            "SELECT detail FROM events WHERE kind=?1", [kind], |row| row.get(0)
        ).unwrap();
        let field = format!(r#""{key}":"#);
        let duplicate = if kind == "application_session" {
            r#"{"session":"session","session":"other"}"#.to_owned()
        } else {
            original.replacen(&field, &format!(r#"{field}"other",{field}"#), 1)
        };
        let update = |text: &str| db.execute(
            "UPDATE events SET detail=?1 WHERE kind=?2", rusqlite::params![text, kind]
        ).unwrap();
        assert_eq!(update(&duplicate), 1);
        let error = r.pool_observation(run, &request).unwrap_err();
        assert!(error.is::<x402_treazury::config_io::ParseError>());
        assert_eq!(update(&original), 1);
    }
    let next = r.request_pool_observation(run, "p", "pool", 13).unwrap();
    assert_ne!(next, request);
    assert!(r.pool_observation(run, &next).unwrap().is_none());
    let mut wrong = response.clone();
    wrong["request"] = json!(next);
    wrong["session"] = json!("stale_session");
    r.seed_observation(run, "application_pool_observation", &wrong, 14)
        .unwrap();
    assert!(r.pool_observation(run, &next).is_err());
    r.seed_observation(run, "application_pool_observation", &response, 15)
        .unwrap();
    assert!(r.pool_observation(run, &request).is_err());
}

#[test]
fn accounting_capture_requires_clean_session_and_exclusive_owner_and_survives_reopen() {
    let f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    let run = &f.manifest.run_id;
    assert!(r.capture_accounting(run, "session", 10).is_err());
    r.seed_observation(run, "application_session", &json!({"version":1,"run":run,"registry":"fixture","pin_digest":"fixture","config_sha256":"fixture","expires_at":100,"session":"session"}), 3)
        .unwrap();
    assert!(r.capture_accounting(run, "session", 10).is_err());
    r.seed_observation(
        run,
        "child_finished",
        &json!({"session":"session","pid":1,"reason":"finished","exit_code":0,"success":true,"forced_kill":false,"valid_output":true}),
        8,
    )
    .unwrap();
    assert!(r.capture_accounting(run, "session", 7).is_err());
    let owner = files::lock(&f.state.join("owner.lock")).unwrap();
    assert!(r.capture_accounting(run, "session", 10).is_err());
    drop(owner);
    r.capture_accounting(run, "session", 10).unwrap();
    assert!(r.capture_accounting(run, "session", 11).is_err());
    drop(r);
    let r = Registry::open(&f.state, true).unwrap();
    let accounting = r.report(Some(run), 12).unwrap()["treasury_accounting"].clone();
    assert_eq!(accounting["status"], "recorded");
    assert_eq!(
        accounting["observations"][0]["baseline_comparison"]["scope"],
        "registry_authorization_to_snapshot"
    );
    assert_eq!(
        accounting["observations"][0]["run_source_accounting"]["scope"],
        "run_funding_permits"
    );
    assert_eq!(
        accounting["observations"][0]["run_source_accounting"]["operation_count"],
        0
    );
    assert_eq!(accounting["observations"].as_array().unwrap().len(), 1);
    assert_eq!(
        accounting["observations"][0]["summary"]["fresh_chain_read"],
        false
    );
}

#[test]
fn source_attribution_is_bound_to_run_and_frozen_at_capture() {
    let mut f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    let run = f.manifest.run_id.clone();
    f.manifest.run_id = "other_run".into();
    f.prepare(&mut r);
    let db = rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    for (id, owner) in [("mine", run.as_str()), ("theirs", "other_run")] {
        db.execute("INSERT INTO funding_permits(intent,run,pool,job,at) VALUES(?1,?2,'pool',?1,3)", rusqlite::params![id,owner]).unwrap();
        db.execute(
            "INSERT INTO funding_source_attempts(operation,job,input_zatoshis) VALUES(?1,?1,110)",
            [id],
        )
        .unwrap();
    }
    r.seed_observation(&run, "application_session", &json!({"version":1,"run":run,"registry":"fixture","pin_digest":"fixture","config_sha256":"fixture","expires_at":100,"session":"s"}), 3)
        .unwrap();
    r.seed_observation(
        &run,
        "child_finished",
        &json!({"session":"s","pid":1,"reason":"finished","exit_code":0,"success":true,"forced_kill":false,"valid_output":true}),
        4,
    )
    .unwrap();
    r.capture_accounting(&run, "s", 5).unwrap();
    db.execute(
        "UPDATE funding_source_attempts SET released=1 WHERE operation='mine'",
        [],
    )
    .unwrap();
    let report = r.report(Some(&run), 6).unwrap();
    let attributed = &report["treasury_accounting"]["observations"][0]["run_source_accounting"];
    assert_eq!(attributed["operation_count"], 1);
    assert_eq!(attributed["registry_unreleased_input_zatoshis"], 110);
    assert_eq!(attributed["attempts_without_transaction_facts"], 1);
    db.execute("UPDATE events SET detail=json_remove(detail,'$.source_attempts') WHERE kind='accounting_observed'",[]).unwrap();
    let snapshot = || {
        db.query_row("SELECT detail,(SELECT SUM(reservation) FROM cases) FROM events WHERE kind='accounting_observed'", [], |row| Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?))).unwrap()
    };
    let before = snapshot();
    assert!(r.report(Some(&run), 6).is_err());
    assert_eq!(
        snapshot(),
        before,
        "unsupported accounting must preserve evidence and reservations"
    );
}

#[test]
fn accounting_report_rejects_changed_authorization_baseline() {
    let f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    let db = rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    db.execute("UPDATE identity SET baseline='{}'", []).unwrap();
    let error = r.report(Some(&f.manifest.run_id), 5).unwrap_err();
    assert!(error.to_string().contains("baseline hash mismatch"));
}

include!("registry_report_tests.rs");

#[test]
fn unsupported_registry_preserves_hot_rollback_journal() -> anyhow::Result<()> {
    use std::fs;
    let f = Fixture::new();
    drop(f.open());
    let root = f.state.join("live-integration");
    let db = rusqlite::Connection::open(root.join("registry.sqlite"))?;
    db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA user_version=1; BEGIN IMMEDIATE; PRAGMA user_version=2;")?;
    db.cache_flush()?;
    let copy = f.state.join("stopped");
    files::create_dir(&copy)?;
    let private = copy.join("live-integration");
    files::create_dir(&private)?;
    for name in ["owner.lock", "registry.sqlite", "registry.sqlite-journal"] {
        let mut target = files::create_file(&private.join(name))?;
        std::io::copy(&mut fs::File::open(root.join(name))?, &mut target)?;
    }
    assert!(private.join("registry.sqlite-journal").metadata()?.len() > 0);
    let contents = || -> anyhow::Result<std::collections::BTreeMap<_, _>> {
        fs::read_dir(&private)?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.file_name(), fs::read(entry.path())?))
            })
            .collect()
    };
    let before = contents()?;
    for read_only in [true, false] {
        let err = Registry::open(&copy, read_only).err().unwrap();
        assert!(
            err.to_string()
                .contains("unsupported integration registry schema"),
            "{err:#}"
        );
        assert!(before == contents()?);
    }
    Ok(())
}

#[test]
fn readonly_open_and_baseline_capture_recover_hot_rollback_journals_privately() -> anyhow::Result<()>
{
    use std::fs;
    let f = Fixture::new();
    drop(f.open());
    let root = f.state.join("live-integration");
    let registry = root.join("registry.sqlite");
    let db = rusqlite::Connection::open(&registry)?;
    db.execute_batch("PRAGMA journal_mode=WAL;")?;
    drop(db);
    let readonly = Registry::open(&f.state, true)?;
    assert_eq!(readonly.report(None, 5)?["authorization"], f.auth.id);
    assert!(!root.join("registry.sqlite-shm").exists());
    assert!(!root.join("registry.sqlite-wal").exists());
    drop(readonly);
    let db = rusqlite::Connection::open(&registry)?;
    db.execute_batch(
        "PRAGMA journal_mode=DELETE; BEGIN IMMEDIATE; DELETE FROM authorizations; DELETE FROM identity;",
    )?;
    db.cache_flush()?;
    let copy = f.state.join("stopped-schema2");
    files::create_dir(&copy)?;
    let private = copy.join("live-integration");
    files::create_dir(&private)?;
    for name in ["owner.lock", "registry.sqlite", "registry.sqlite-journal"] {
        let mut target = files::create_file(&private.join(name))?;
        std::io::copy(&mut fs::File::open(root.join(name))?, &mut target)?;
    }
    assert!(private.join("registry.sqlite-journal").metadata()?.len() > 0);
    let contents = || -> anyhow::Result<std::collections::BTreeMap<_, _>> {
        fs::read_dir(&private)?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.file_name(), fs::read(entry.path())?))
            })
            .collect()
    };
    let before = contents()?;
    let opened = Registry::open(&copy, true)?;
    let report = opened.report(None, 5)?;
    assert_eq!(report["authorization"], f.auth.id);
    assert_eq!(report["version"], 2);
    drop(opened);
    assert!(before == contents()?);

    // Baseline capture holds state/owner.lock and must still recover a stopped
    // wallet hot rollback journal without self-contending on owner.lock.
    let wallet_db = rusqlite::Connection::open(f.state.join("state.sqlite"))?;
    wallet_db.execute_batch(
        "PRAGMA journal_mode=DELETE; BEGIN IMMEDIATE; UPDATE instance SET birthday=999;",
    )?;
    wallet_db.cache_flush()?;
    let wallet_copy = f.state.join("stopped-wallet");
    files::create_dir(&wallet_copy)?;
    for name in ["owner.lock", "state.sqlite", "state.sqlite-journal"] {
        let mut target = files::create_file(&wallet_copy.join(name))?;
        std::io::copy(&mut fs::File::open(f.state.join(name))?, &mut target)?;
    }
    let wallet_before: std::collections::BTreeMap<_, _> = fs::read_dir(&wallet_copy)?
        .map(|entry| {
            let entry = entry?;
            Ok::<_, anyhow::Error>((entry.file_name(), fs::read(entry.path())?))
        })
        .collect::<anyhow::Result<_>>()?;
    let owner = files::lock(&wallet_copy.join("owner.lock"))?;
    let snapshot =
        x402_treazury::rotation::store::qualification_state_owned(&wallet_copy,&owner,x402_treazury::rotation::store::ExpectedIdentity::Unbound)?;
    assert_eq!(snapshot.treasury_status.treasury_id, f.auth.treasury_id);
    assert_eq!(
        x402_treazury::rotation::store::status_owned(&wallet_copy,&owner,x402_treazury::rotation::store::ExpectedIdentity::Unbound)?.treasury_id,
        f.auth.treasury_id
    );
    drop(owner);
    let wallet_after: std::collections::BTreeMap<_, _> = fs::read_dir(&wallet_copy)?
        .map(|entry| {
            let entry = entry?;
            Ok::<_, anyhow::Error>((entry.file_name(), fs::read(entry.path())?))
        })
        .collect::<anyhow::Result<_>>()?;
    assert!(wallet_after == wallet_before);

    // Existing-registry authorization holds state/owner.lock and must also
    // succeed against a stopped wallet with a hot rollback journal.
    drop(Registry::authorize(&wallet_copy, &f.auth, 5)?);
    let mut next_auth = f.auth.clone();
    next_auth.id = "auth_after_hot_journal".into();
    let authorized = Registry::authorize(&wallet_copy, &next_auth, 6)?;
    assert_eq!(
        authorized.report(None, 7)?["authorization"],
        "auth_after_hot_journal"
    );
    Ok(())
}

#[test]
fn concurrency_dependency_requires_overlap_in_each_batch() {
    for overlap in [false, true] {
        let mut f = with_dependent_phase(Fixture::new());
        let mut case = f.manifest.cases[0].clone();
        case.unsigned = true;
        case.reserve_usdc = "0".into();
        f.manifest.cases[0] = case.clone();
        for id in ["peer", "third", "last"] {
            case.id = id.into();
            f.manifest.cases.push(case.clone());
        }
        let batches: Vec<Vec<String>> = vec![
            vec!["call".into(), "peer".into()],
            vec!["third".into(), "last".into()],
        ];
        let phase = &mut f.manifest.phases[0];
        phase.pools.clear();
        phase.cases = batches.concat();
        phase.scenario = crate::manifest::Scenario::Concurrency {
            batches: batches.clone(),
        };
        let mut r = f.open();
        f.prepare(&mut r);
        for batch in batches {
            r.reserve_batch("test_run", &batch[0], &batch, 10).unwrap();
            for id in batch {
                r.dispatching("test_run", &id).unwrap();
                let start = if !overlap && id == "last" { 2 } else { 0 };
                r.seed_observation("test_run","application_claim",&json!({"case":id,"session":"s","server":"main","source":"api","tool":"api_read","mode":"unsigned","started_micros":start}),10).unwrap();
                r.seed_observation(
                    "test_run",
                    "application_finished",
                    &json!({"case":id,"session":"s","elapsed_ms":0,"finished_micros":start+2,"is_error":false}),
                    10,
                )
                .unwrap();
                r.event(
                    "test_run",
                    "mcp_finished",
                    &json!({"case":id,"mcp_started_ms":0,"mcp_finished_ms":1,"scope":"fixture"}),
                    10,
                )
                .unwrap();
                r.finish_unsigned("test_run", &id, EMPTY_MCP_SUCCESS, true).unwrap();
            }
        }
        let report = r.report(Some("test_run"), 11).unwrap();
        assert_eq!(report["concurrency"][0]["status"], "passed");
        assert_eq!(
            report["concurrency"][1]["status"],
            if overlap { "passed" } else { "failed" }
        );
        assert_scenario_dependency(&mut r, overlap);
    }
}

#[test]
fn reliability_dependency_requires_the_earlier_dispatch_only() {
    let mut f = with_dependent_phase(Fixture::new());
    let mut case = f.manifest.cases[0].clone();
    case.unsigned = true;
    case.reserve_usdc = "0".into();
    case.checks = vec![crate::semantics::Check::JsonExists {
        pointer: "/ok".into(),
    }];
    f.manifest.cases[0] = case.clone();
    case.id = "future".into();
    f.manifest.cases.push(case);
    f.manifest.windows[0].not_after = 100;
    f.manifest.windows.push(crate::manifest::Window {
        id: "later".into(),
        not_before: 101,
        not_after: 200,
    });
    let phase = &mut f.manifest.phases[0];
    phase.pools.clear();
    phase.scenario = crate::manifest::Scenario::Reliability {
        min_spacing_seconds: 1,
        later_utc_day: false,
    };
    let mut later = phase.clone();
    later.window = "later".into();
    later.id = "later".into();
    later.cases = vec!["future".into()];
    f.manifest.phases.push(later);
    let mut r = dispatch_first(&f);
    let body = json!({"result":{"isError":false,"content":[{"type":"text","text":json!({"ok":true}).to_string()}]}});
    r.finish_unsigned(
        "test_run",
        "call",
        &serde_json::to_vec(&body).unwrap(),
        true,
    )
    .unwrap();
    assert_scenario_dependency(&mut r, false);
    r.seed_observation(
        "test_run",
        "mcp_dispatch_intent",
        &json!({"case":"call","server":"main","source":"api"}),
        10,
    )
    .unwrap();
    assert_scenario_dependency(&mut r, true);
}

fn assert_scenario_dependency(r: &mut Registry, allowed: bool) {
    assert_eq!(
        r.dependencies_ready("test_run", "dependent").unwrap(),
        allowed
    );
    let result = r.reserve_batch("test_run", "dependent", &["next".into()], 12);
    assert_eq!(result.is_ok(), allowed, "{result:?}");
    assert_eq!(
        r.execution_state("test_run", "next").unwrap(),
        if allowed { "RESERVED" } else { "UNATTEMPTED" }
    );
    assert_eq!(reserved(r), if allowed { 20000 } else { 0 });
}

fn unsigned_dependency() -> Fixture {
    let mut f = Fixture::new();
    f.manifest.start.pools.clear();
    f.pins.resolved_config = crate::tests::planner_scenario("unsigned").1;
    f.manifest.cases[0].unsigned = true;
    f.manifest.cases[0].reserve_usdc = "0".into();
    f.manifest.phases[0].pools.clear();
    f.manifest.phases[0].scenario = crate::manifest::Scenario::Unsigned {};
    with_dependent_phase(f)
}

fn assert_dependency_reservation(r: &mut Registry, allowed: bool) {
    let ready = r.dependencies_ready("test_run", "dependent");
    let reservation = r.reserve_batch("test_run", "two", &["next".into()], 12);
    assert_eq!(ready.unwrap(), allowed);
    assert_eq!(reservation.is_ok(), allowed, "{reservation:?}");
    assert_eq!(
        r.execution_state("test_run", "next").unwrap(),
        if allowed { "RESERVED" } else { "UNATTEMPTED" }
    );
    assert_eq!(reserved(r), if allowed { 40000 } else { 20000 });
}

fn with_dependent_phase(mut f: Fixture) -> Fixture {
    let mut next = f.manifest.cases[0].clone();
    next.id = "next".into();
    f.manifest.cases.push(next);
    let mut phase = f.manifest.phases[0].clone();
    phase.id = "dependent".into();
    phase.cases = vec!["next".into()];
    phase.depends_on = vec!["smoke".into()];
    f.manifest.phases.push(phase);
    f
}
fn dispatch_first(f: &Fixture) -> Registry {
    let mut r = f.open();
    f.prepare(&mut r);
    r.reserve_batch("test_run", "one", &["call".into()], 10)
        .unwrap();
    r.dispatching("test_run", "call").unwrap();
    let case = &f.manifest.cases[0];
    r.event("test_run","application_claim",&json!({"case":case.id,"session":"s","server":case.server,"source":case.source,"tool":case.tool,"mode":"unsigned","started_micros":0}),10).unwrap();
    r.event("test_run","application_finished",&json!({"case":case.id,"session":"s","is_error":false,"elapsed_ms":0,"finished_micros":1}),10).unwrap();
    r
}

#[test]
fn current_flat_events_share_uniqueness_with_existing_registry_rows() {
    use crate::events::QualificationEvent;
    let f=Fixture::new();
    let mut r=f.open();
    f.prepare(&mut r);
    r.begin_execution("test_run",3).unwrap();
    for (kind, legacy, current) in [
        ("application_claim",json!({"case":"call","session":"old"}),json!({"case":"call","session":"new","server":"main","source":"api","tool":"read","mode":"managed","started_micros":0})),
        ("application_payment",json!({"attempt_id":"attempt","amount":"1"}),json!({"attempt_id":"attempt","amount":"1","case":"call","session":"s","reserve_slot":null,"claim_generation":null,"pool":"p","pool_name":"pool","wallet":"w","generation":0,"address":"0x00","stage":"signed_admission_pending","requirements_hash":"hash","admission_evidence_version":2,"ownership_evidence_version":1,"payer_role":"ACTIVE","admitted_micros":1,"balance_evidence":{"schema_version":3,"estimate_atomic":null},"lifecycle":{"available":false,"reason":"status_observation_unavailable"}})),
    ] {
        let db=report_db(&f);
        db.execute("INSERT INTO events(run,kind,detail,at) VALUES('test_run',?1,?2,4)",rusqlite::params![kind,legacy.to_string()]).unwrap();
        let event=QualificationEvent::decode(kind,&current.to_string()).unwrap();
        let error=db.execute("INSERT INTO events(run,kind,detail,at) VALUES('test_run',?1,?2,5)",rusqlite::params![event.kind(),serde_json::to_string(&event).unwrap()]).unwrap_err();
        assert_eq!(error.sqlite_error_code(),Some(rusqlite::ErrorCode::ConstraintViolation));
    }
}

#[test]
fn unsigned_dependency_requires_consistent_completion() {
    for sql in [
        "DELETE FROM events WHERE kind='application_finished'",
        "UPDATE events SET detail=json_set(detail,'$.is_error',json('true')) WHERE kind='application_finished'",
        "UPDATE events SET detail=json_set(detail,'$.unknown',1) WHERE kind='application_claim'",
    ] {
        let f=unsigned_dependency();
        let mut r=dispatch_first(&f);
        r.finish_unsigned("test_run","call",br#"{"result":{"isError":false,"content":[]}}"#,true).unwrap();
        let before=reserved(&r);
        report_db(&f).execute_batch(sql).unwrap();
        assert!(r.projection(&f.manifest,true).is_err());
        assert!(r.reserve_batch("test_run","second",&["next".into()],12).is_err());
        assert_eq!(reserved(&r),before);
    }
}

#[test]
fn cancelled_launch_does_not_publish_a_partial_session() {
    let f=Fixture::new();
    let mut r=f.open();
    f.prepare(&mut r);
    r.begin_execution("test_run",3).unwrap();
    let binding=x402_treazury::qualification::Binding {
        version:1,run:"test_run".into(),session:"s".into(),registry:f.state.join("registry.sqlite"),
        pin_digest:"pin".into(),config_sha256:"config".into(),expires_at:100,
    };
    let funding=json!({"session":"s","enabled":false,"new_job_limit":0,"total_test_budget_usdc":"0"});
    let stop=tokio_util::sync::CancellationToken::new();
    stop.cancel();
    let deadline=tokio::time::Instant::now()+std::time::Duration::from_secs(60);
    assert!(r.record_launch("test_run",&binding,&funding,4,(&stop,deadline)).is_err());
    let count:i64=report_db(&f).query_row("SELECT COUNT(*) FROM events WHERE kind IN ('application_session','funding_execution')",[],|r|r.get(0)).unwrap();
    assert_eq!(count,0);
    assert!(r.require_unstarted("test_run").is_err());
}

#[test]
fn cancelled_preparation_rolls_back_the_run_and_pins() {
    let f = Fixture::new();
    let mut registry = f.open();
    let plan = planner::build(&f.manifest, &f.pins.resolved_config).unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    stop.cancel();
    assert!(registry.prepare_at(&plan, &f.pins, &stop, || Ok(2)).is_err());
    assert!(registry.pins(&f.manifest.run_id).is_err());
    assert!(registry.manifest(&f.manifest.run_id).is_err());
    f.prepare(&mut registry);
}

#[test]
fn preparation_rechecks_windows_at_registration() {
    let f = Fixture::new();
    let mut registry = f.open();
    let plan = planner::build(&f.manifest, &f.pins.resolved_config).unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let end = i64::try_from(f.manifest.windows[0].not_after).unwrap();
    assert!(registry.prepare_at(&plan, &f.pins, &stop, || Ok(end)).is_err());
    assert!(registry.manifest(&f.manifest.run_id).is_err());
    registry.prepare_at(&plan, &f.pins, &stop, || Ok(end - 1)).unwrap();
}

#[tokio::test]
async fn offline_settlement_excludes_draining_children_and_never_starts_a_run() {
    let f = Fixture::new();
    let mut registry = f.open();
    f.prepare(&mut registry);
    let run = f.manifest.run_id.clone();
    let dir = x402_treazury::private_fs::directory(&f.state.join("live-integration")).unwrap();
    dir.try_lock_shared().unwrap();
    assert!(registry.observe_settlement(&run, true).is_err());
    drop(dir);
    drop(registry);
    let cmd = crate::Command::ReconcileSettlement { state_dir: f.state.clone(), run: run.clone() };
    assert_eq!(crate::execute(cmd).await.unwrap(), 0);
    let registry = Registry::open(&f.state,true).unwrap();
    registry.require_unstarted(&run).unwrap();
    assert_eq!(reserved(&registry), 0);
}

#[test]
fn late_responses_retain_bytes_without_qualifying_or_unlocking_dependencies() {
    for unsigned in [true, false] {
        let mut f = if unsigned { unsigned_dependency() } else { with_dependent_phase(Fixture::new()) };
        f.manifest.limits.post_batch_wait_ms = 0;
        let mut r = f.open();
        f.prepare(&mut r);
        let run = "test_run";
        r.reserve_batch(run, "batch", &["call".into()], 10).unwrap();
        r.dispatching(run, "call").unwrap();
        crate::execution::record_expired_response(&mut r, &f.manifest, EMPTY_MCP_SUCCESS).unwrap();
        let report = r.report(None, 12).unwrap();
        let case = &report["cases"][0];
        assert_eq!(case["execution"], "RESPONSE_SAVED");
        assert_eq!(case["semantic"], "UNOBSERVED");
        assert_eq!(case["result_hash"], files::hash(EMPTY_MCP_SUCCESS));
        assert_eq!(case["settlement"], if unsigned { "NOT_SIGNED" } else { "PENDING" });
        assert!(report["runtime_events"].to_string().contains("case_deadline"));
        assert!(!r.dependencies_ready(run, "dependent").unwrap());
        assert!(r.reserve_batch(run, "two", &["next".into()], 12).is_err());
    }
}

#[test]
fn non_rotation_payment_failure_and_malformed_help_do_not_corrupt_unrelated_report_sections() {
    let f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    let run = &f.manifest.run_id;
    let db = report_db(&f);
    // Corrupt application_payment (preserving amount for budget::used) so
    // payment verification fails on a non-rotation run.
    db.execute(
        "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_payment','{\"amount\":\"1\",\"unexpected\":true}',5)",
        rusqlite::params![run],
    )
    .unwrap();
    let report = r.report(Some(run), 12).unwrap();
    assert_eq!(
        report["rotation"],
        json!([]),
        "non-rotation run must not emit a bogus rotation invalid row when payments fail"
    );
    assert_eq!(report["canonical_api_debits"]["status"], "invalid_or_incomplete");

    // Corrupt application_help so help decoding fails; report() must still succeed and degrade help_stages.
    db.execute(
        "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_help','{\"unexpected\":true}',6)",
        rusqlite::params![run],
    )
    .unwrap();
    let report = r.report(Some(run), 12).unwrap();
    let help = report["help_stages"].as_array().unwrap();
    assert_eq!(help.len(), 1);
    assert!(help[0].get("case").is_none());
    assert_eq!(help[0]["status"], "invalid");
    assert_eq!(
        report["summary"]["providers"][0]["help"],
        json!([{"http_status":null,"scope":"help_stages","state":"incomplete"}])
    );
    let md = crate::reporting::markdown(&report).unwrap();
    assert!(md.contains("| section | invalid or incomplete | not observed | not observed | yes |"));
}

#[test]
fn timeline_bounds_guards_non_scenario_future_and_non_integer_timestamps() {
    let f = Fixture::new();
    let mut r = f.open();
    f.prepare(&mut r);
    let run = &f.manifest.run_id;
    let db = report_db(&f);
    // Non-scenario event with a future timestamp must refuse backwards wall clock.
    db.execute(
        "INSERT INTO events(run,kind,detail,at) VALUES(?1,'cover_observed','{}',500)",
        rusqlite::params![run],
    )
    .unwrap();
    let projection = r.projection(&f.manifest, true).unwrap();
    assert_eq!(
        projection.evaluation.as_ref().unwrap().timeline.latest_at,
        Some(500)
    );
    let err = crate::resumption::eligibility(&f.manifest, &projection, 100)
        .err()
        .expect("future non-scenario event must block resume");
    assert_eq!(
        err.to_string(),
        "wall clock moved backwards; resume refused"
    );

    // Non-integer `at` must flow through TimelineBounds::valid_timestamps=false
    // rather than failing SQLite column extraction.
    db.execute(
        "INSERT INTO events(run,kind,detail,at) VALUES(?1,'cover_observed','{}','bad')",
        rusqlite::params![run],
    )
    .unwrap();
    let projection = r.projection(&f.manifest, true).unwrap();
    assert!(!projection.evaluation.as_ref().unwrap().timeline.valid_timestamps);
    let err = crate::resumption::eligibility(&f.manifest, &projection, 600)
        .err()
        .expect("non-integer timestamp must block resume");
    assert_eq!(err.to_string(), "resume event timestamp missing");
}
