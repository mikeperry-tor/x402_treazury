//! These fixtures supply only external readiness/rotation observations. Reservation,
//! dispatch, completion, settlement inspection and child close/reopen remain real.
use super::*;
use std::{
    cell::RefCell,
    path::PathBuf,
    sync::{Arc, Mutex},
};

// A single owned process consumes EOF and acknowledges its drain. An external
// `cat` adds a shell/descendant lifetime that the application fixture does not
// need and that the supervisor intentionally does not manage by process group.
const EOF_CHILD: &str = "while IFS= read -r line; do :; done\nprintf 'fixture-drained\\n'\n";
const DRAINED: &[u8] = b"fixture-drained\n";

fn assert_drained(application: &session::Application<'_>, closed: &Value) {
    assert_eq!(closed["complete"], true, "{closed}");
    assert_eq!(
        files::read(&application.current.directory.join("serve.stdout")).unwrap(),
        DRAINED,
        "successful cleanup must include the child's EOF acknowledgement"
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    None,
    AfterCase,
    Finish,
    Restart,
    CancelRestart,
    RoundSettlement,
    FinalReadiness,
    Settlement,
    BeforeDispatchStop,
    BeforeDispatchFault,
    Dependency,
    Unqualified,
    MissingReceipt,
    Reservation,
}
struct Observations {
    failure: Failure,
    phase_deadline: Option<Instant>,
    run_deadline: Instant,
    finished: Vec<usize>,
    restarted: bool,
    reopened_pid: Option<u32>,
    round_checked: bool,
    final_checked: bool,
    dependency_polls: Vec<bool>,
}
tokio::task_local! { static OBSERVATIONS: RefCell<Observations>; }
pub(super) fn record_poll(scenarios: bool) {
    let _ = OBSERVATIONS.try_with(|s| s.borrow_mut().dependency_polls.push(scenarios));
}
pub(super) fn active() -> bool {
    // The missing-receipt fixture uses real settlement waits and deadlines.
    OBSERVATIONS
        .try_with(|s| s.borrow().failure != Failure::MissingReceipt)
        .unwrap_or(false)
}
fn observe<T>(f: impl FnOnce(&mut Observations) -> Result<T>) -> Result<T> {
    OBSERVATIONS.with(|state| f(&mut state.borrow_mut()))
}
pub(super) fn start_round(
    round: usize,
    deadline: Instant,
    child: &mut Process,
    stop: &CancellationToken,
) -> Result<()> {
    observe(|s| {
        if let Some(previous) = s.phase_deadline {
            assert_eq!(deadline, previous);
        }
        s.phase_deadline = Some(deadline);
        if s.failure == Failure::BeforeDispatchStop {
            stop.cancel();
        }
        if s.failure == Failure::BeforeDispatchFault {
            child.fault.cancel();
        }
        assert_eq!(
            s.finished.len(),
            round,
            "prior readiness must precede next round"
        );
        if round > 0 {
            assert!(s.restarted);
            assert!(
                s.round_checked,
                "previous settlement must precede next baseline"
            );
        }
        Ok(())
    })
}
pub(super) fn after_case(_round: usize, _case: &str, deadline: Instant) -> Result<()> {
    observe(|s| {
        assert_eq!(Some(deadline), s.phase_deadline);
        ensure!(
            s.failure != Failure::AfterCase,
            "fixture rotation observation failed"
        );
        Ok(())
    })
}
pub(super) fn finish_round(round: usize, child: &mut Process, deadline: Instant) -> Result<()> {
    observe(|s| {
        assert_eq!(Some(deadline), s.phase_deadline);
        assert!(s.restarted);
        assert_eq!(Some(child.pid()), s.reopened_pid);
        ensure!(
            s.failure != Failure::Finish,
            "fixture refill readiness failed"
        );
        s.finished.push(round);
        Ok(())
    })
}
pub(super) fn readiness(
    scope: bootstrap::WaitScope<'_>,
    child: &mut Process,
    deadline: Instant,
) -> Result<()> {
    observe(|s| {
        if let bootstrap::WaitScope::Round(round) = scope {
            assert_eq!(round.depletion_cases, ["d0"]);
            assert_eq!(round.service_cases, ["s0"]);
            assert_eq!(s.finished, [0]);
            assert_eq!(s.phase_deadline, Some(deadline));
            assert_eq!(s.reopened_pid, Some(child.pid()));
            s.round_checked = true;
            ensure!(
                s.failure != Failure::RoundSettlement,
                "fixture round settlement failed"
            );
            return Ok(());
        }
        if let bootstrap::WaitScope::Dependencies(phase) = scope {
            assert_eq!(phase.depends_on, ["prerequisite"]);
            assert!(
                s.phase_deadline.is_none(),
                "prerequisite observation precedes controller"
            );
            ensure!(
                s.failure != Failure::Dependency,
                "fixture managed prerequisite readiness failed"
            );
            assert_eq!(s.failure, Failure::Unqualified);
            return Ok(());
        }
        assert_eq!(deadline, s.run_deadline);
        if s.failure == Failure::Unqualified {
            assert!(s.phase_deadline.is_none() && !s.restarted && s.finished.is_empty());
        } else {
            assert_eq!(s.finished, [0, 1]);
        }
        s.final_checked = true;
        ensure!(
            s.failure != Failure::FinalReadiness,
            "fixture final readiness failed"
        );
        Ok(())
    })
}
pub(super) async fn restart(
    registry: &Registry,
    m: &Manifest,
    application: &mut session::Application<'_>,
    wait: restart::Wait<'_>,
) -> Result<()> {
    observe(|s| {
        assert!(!s.restarted, "only round zero restarts");
        assert_eq!(Some(wait.deadline), s.phase_deadline);
        Ok(())
    })?;
    let previous = application.current.binding.clone();
    let old_pid = application.running()?.pid();
    let config = application.config();
    let closed = application
        .close(registry, m, &config, "fixture_checkpoint")
        .await?;
    assert_drained(application, &closed);
    assert_eq!(registry.execution_state(&m.run_id, "s0")?, "COMPLETED");
    let failure = observe(|s| Ok(s.failure))?;
    if failure == Failure::CancelRestart {
        wait.stop.cancel();
    }
    ensure!(
        failure != Failure::Restart,
        "fixture restart checkpoint failed after drain"
    );
    ensure!(
        !wait.stop.is_cancelled(),
        "fixture restart cancelled after drain"
    );
    application.reopen(registry, m, (wait.stop, wait.deadline))?;
    let next = &application.current.binding;
    assert_ne!(next.session, previous.session);
    let mut normalized = next.clone();
    normalized.session = previous.session.clone();
    assert_eq!(
        serde_json::to_value(normalized)?,
        serde_json::to_value(&previous)?
    );
    let new_pid = application.running()?.pid();
    assert_ne!(old_pid, new_pid);
    observe(|s| {
        s.restarted = true;
        s.reopened_pid = Some(new_pid);
        Ok(())
    })?;
    ready(
        wait.clients,
        wait.snapshot,
        application.running()?,
        m.limits.result_bytes,
        wait.deadline,
        wait.stop,
    )
    .await
}

struct Fixture {
    _dir: tempfile::TempDir,
    state: PathBuf,
    directory: PathBuf,
    frozen: PathBuf,
    manifest: Manifest,
    registry: Registry,
    tool: Value,
}
impl Fixture {
    fn bundle(&self) -> crate::preparation::VerifiedBundle {
        let (pins, digest) = self.registry.pins_with_digest(&self.manifest.run_id).unwrap();
        pins.catalogs
            .as_ref()
            .unwrap()
            .verify_with_digest(&self.manifest, &pins, digest)
            .unwrap()
    }
    fn new(failure: Failure) -> Self {
        use crate::registry::{Authorization, Pins};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let store = x402_treazury::rotation::store::Store::create(
            &state,
            &dir.path().join("key"),
            1,
            b"unfunded execution fixture",
        )
        .unwrap();
        let treasury = store.id().to_owned();
        drop(store);
        let binary = dir.path().join("child");
        std::fs::write(&binary, format!("#!/bin/sh\n{EOF_CHILD}")).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut m = crate::tests::manifest();
        m.binary = binary;
        m.treasury_id = treasury.clone();
        m.evidence_dir = dir.path().join("evidence");
        m.limits.total_test_budget_usdc = "0.10".into();
        m.limits.new_funding_jobs = 2;
        m.limits.run_seconds = 30;
        m.limits.phase_seconds = 20;
        m.limits.call_seconds = 5;
        m.limits.cleanup_seconds = 5;
        m.limits.result_bytes = 10000;
        if failure == Failure::Settlement {
            m.limits.post_batch_wait_ms = 20000;
        }
        m.windows[0].not_after = now().unwrap() as u64 + 120;
        let template = m.cases[0].clone();
        m.cases = ["d0", "s0", "d1", "s1"]
            .into_iter()
            .map(|id| {
                let mut c = template.clone();
                c.id = id.into();
                c
            })
            .collect();
        m.phases[0].cases = m.cases.iter().map(|c| c.id.clone()).collect();
        m.phases[0].scenario = serde_json::from_value(json!({"kind":"lifecycle","refill_slots":2,"restart":"queued_refill","rounds":[
            {"pool":"pool","expected_price_usdc":"0.01","depletion_cases":["d0"],"service_cases":["s0"]},
            {"pool":"pool","expected_price_usdc":"0.01","depletion_cases":["d1"],"service_cases":["s1"]}]})).unwrap();
        if failure == Failure::Reservation {
            let Scenario::Lifecycle { rounds, .. } = &m.phases[0].scenario else {
                unreachable!()
            };
            m.phases[0].scenario = Scenario::Rotation {
                refill_slots: 1,
                rounds: vec![rounds[0].clone()],
            };
            m.phases[0].cases.truncate(2);
            m.cases.truncate(2);
            m.limits.new_funding_jobs = 1;
        }
        if matches!(
            failure,
            Failure::Dependency | Failure::Unqualified | Failure::MissingReceipt
        ) {
            let mut prerequisite = m.cases[0].clone();
            prerequisite.id = "prerequisite".into();
            m.cases.push(prerequisite);
            let mut phase = m.phases[0].clone();
            phase.id = "prerequisite".into();
            phase.cases = vec!["prerequisite".into()];
            phase.scenario = Scenario::Smoke {};
            phase.window = "closed".into();
            m.phases[0].depends_on = vec!["prerequisite".into()];
            m.phases.insert(0, phase);
            let mut closed = m.windows[0].clone();
            closed.id = "closed".into();
            closed.not_after = now().unwrap() as u64 - 1;
            m.windows.push(closed);
            if failure == Failure::MissingReceipt {
                m.phases[0].window = "now".into();
                m.limits.phase_seconds = 3;
                m.limits.call_seconds = 1;
            }
            if matches!(failure, Failure::Unqualified | Failure::MissingReceipt) {
                let mut independent = m.phases[0].clone();
                independent.id = "independent".into();
                independent.window = "now".into();
                independent.cases = vec!["later".into()];
                m.phases.push(independent);
                let mut later = m.cases[0].clone();
                later.id = "later".into();
                m.cases.push(later);
            }
        }
        let resolved = json!({"servers":{"main":{"listen":"127.0.0.1:8765","provider_management_local":false,"provider_management_remote":false,"raw_url_calls":false}},"sources":{},"resolved_wallets":{"pool":{"mode":"zcash_rotation","max_api_payment_usdc":"0.02"}},"wallet_bindings":{"main":{"api":{"wallet":"pool"}}},"treasury":{"id":treasury,"state_dir":"state"},"funding":{"confidentiality":"public","auto_fund":true},"network":{"mode":"direct"}});
        files::create_dir(&m.evidence_dir).unwrap();
        let directory = m.evidence_dir.join(&m.run_id);
        files::create_dir(&directory).unwrap();
        let frozen = directory.join("deployment.toml");
        files::publish(&frozen, b"version = 1\n[servers]\n").unwrap();
        let tool = json!({"name":"api_read","source":"api","description":"fixture", "input_schema":{"type":"object"},"method":"GET","path":"/read"});
        let snapshot = json!({"version":1,"inventory":[{"server":"main","tools":[tool]}]});
        let build = x402_treazury::build_identity::current();
        for (name, data) in [
            ("snapshot.json", serde_json::to_vec(&snapshot).unwrap()),
            (
                "frozen-snapshot.json",
                serde_json::to_vec(&snapshot).unwrap(),
            ),
            ("build.json", serde_json::to_vec(&build).unwrap()),
        ] {
            files::publish(&directory.join(name), &data).unwrap();
        }
        let pinned_files = [
            "snapshot.json",
            "frozen-snapshot.json",
            "build.json",
            "deployment.toml",
        ]
        .into_iter()
        .map(|n| (n.into(), files::hash_file(&directory.join(n)).unwrap()))
        .collect();
        let pins = Pins {
            binary_sha256: files::hash_file(&m.binary).unwrap(),
            cargo_lock_sha256: build.cargo_lock_sha256.clone(),
            source_revision: build.source_revision.clone(),
            source_dirty: build.source_dirty,
            resolved_config: resolved,
            qualification: "catalogs_prepared".into(),
            catalogs: Some(crate::preparation::CatalogPins {
                build,
                directory: directory.clone(),
                files: pinned_files,
            }),
        };
        let auth = Authorization {
            version: 1,
            id: m.registry_authorization.clone(),
            treasury_id: treasury,
            cumulative_test_budget_usdc: "0.10".into(),
            cumulative_new_jobs: 2,
        };
        let mut registry = Registry::authorize(&state, &auth, now().unwrap()).unwrap();
        let plan = crate::planner::build(&m, &pins.resolved_config).unwrap();
        registry.prepare(&plan, &pins, now().unwrap()).unwrap();
        registry.begin_execution(&m.run_id, now().unwrap()).unwrap();
        if failure == Failure::Reservation {
            drop(registry);
            let mut changed = auth;
            changed.id = "revised_authority".into();
            registry = Registry::authorize(&state, &changed, now().unwrap()).unwrap();
        }
        Self {
            _dir: dir,
            state,
            directory,
            frozen,
            manifest: m,
            registry,
            tool,
        }
    }
}

async fn endpoint(
    f: &Fixture,
) -> (
    BTreeMap<String, mcp::Client>,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    use axum::{Json, Router, extract::State, routing::post};
    #[derive(Clone)]
    struct HttpState {
        database: PathBuf,
        run: String,
        tool: Value,
        calls: Arc<Mutex<Vec<String>>>,
    }
    async fn handle(State(state): State<HttpState>, Json(request): Json<Value>) -> Json<Value> {
        let result = match request["method"].as_str().unwrap() {
            "initialize" => json!({}),
            "tools/list" => {
                json!({"tools":[{"name":state.tool["name"],"description":state.tool["description"],"inputSchema":state.tool["input_schema"]}]})
            }
            "tools/call" => {
                let id = request["id"].as_str().unwrap();
                let db = rusqlite::Connection::open(&state.database).unwrap();
                let execution: String = db
                    .query_row(
                        "SELECT execution FROM cases WHERE run=?1 AND id=?2",
                        rusqlite::params![state.run, id],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    execution, "DISPATCHING",
                    "durable reservation and dispatch precede HTTP"
                );
                let mut calls = state.calls.lock().unwrap();
                if let Some(previous) = calls.last() {
                    let prior: String = db
                        .query_row(
                            "SELECT execution FROM cases WHERE run=?1 AND id=?2",
                            rusqlite::params![state.run, previous],
                            |r| r.get(0),
                        )
                        .unwrap();
                    assert_eq!(
                        prior, "COMPLETED",
                        "previous accepted call must drain before next request"
                    );
                }
                assert!(!calls.iter().any(|prior| prior == id));
                let session: String = db.query_row("SELECT json_extract(detail,'$.session') FROM events WHERE kind='application_session' ORDER BY seq DESC LIMIT 1", [], |r| r.get(0)).unwrap();
                let mut events = vec![(
                    "application_claim",
                    json!({"case":id,"session":session,"mode":"managed","server":"main","source":"api","tool":"api_read","started_micros":1}),
                )];
                if id == "prerequisite" {
                    events.push(("application_payment", json!({
                        "case":id,"session":session,"stage":"signed_admission_pending",
                        "admission_evidence_version":2,"ownership_evidence_version":1,
                        "payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,
                        "balance_evidence":{"schema_version":3,"estimate_atomic":null},
                        "amount":"1","attempt_id":"attempt","pool":"pool","wallet":"w","generation":0,
                        "address":"0x00","requirements_hash":"hash","pool_name":"pool","admitted_micros":1,
                        "lifecycle":{"available":false,"reason":"status_observation_unavailable"}
                    })));
                    events.push((
                        "application_receipt",
                        json!({
                            "case":id,"session":session,"attempt_id":"attempt",
                            "receipt":{"classification":"missing","http_status":200}
                        }),
                    ));
                }
                events.push((
                    "application_finished",
                    json!({"case":id,"session":session,"is_error":false,"elapsed_ms":0,"finished_micros":2}),
                ));
                for (kind, detail) in events {
                    db.execute(
                        "INSERT INTO events(run,kind,detail,at) VALUES(?1,?2,?3,?4)",
                        rusqlite::params![state.run, kind, detail.to_string(), now().unwrap()],
                    )
                    .unwrap();
                }
                calls.push(id.to_owned());
                json!({"isError":false,"content":[{"type":"text","text":"fixture response"}]})
            }
            method => panic!("unexpected method {method}"),
        };
        Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
    }
    let calls = Arc::new(Mutex::new(Vec::new()));
    let state = HttpState {
        database: f.state.join("live-integration/registry.sqlite"),
        run: f.manifest.run_id.clone(),
        tool: f.tool.clone(),
        calls: calls.clone(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/mcp", post(handle)).with_state(state),
        )
        .await
        .unwrap();
    });
    let network = x402_treazury::network::NetworkContext::new(Default::default()).unwrap();
    let clients = BTreeMap::from([(
        "main".into(),
        mcp::Client {
            http: network
                .discovery(&endpoint, Duration::from_secs(5))
                .unwrap(),
            endpoint,
            token: "fixture-token".into(),
        },
    )]);
    (clients, calls, server)
}

#[tokio::test]
async fn fixture_child_acknowledges_eof_even_before_first_runtime_yield() {
    let dir = tempfile::tempdir().unwrap();
    for yield_before_close in [false, true] {
        for _ in 0..16 {
            let child = Process::launch(
                Path::new("/bin/sh"),
                &["-c".into(), EOF_CHILD.into()],
                &BTreeMap::new(),
                dir.path(),
                1024,
                (&CancellationToken::new(), None),
            )
            .unwrap();
            let mut slot = crate::process::ProcessSlot::new(child);
            if yield_before_close {
                tokio::task::yield_now().await;
            }
            slot.begin_shutdown("fixture_eof", Duration::from_secs(5))
                .unwrap();
            let evidence = slot.finish_shutdown().await.unwrap();
            assert!(evidence.success && !evidence.forced_kill && evidence.valid_output());
            assert_eq!(evidence.stdout.bytes, DRAINED);
        }
    }
}

#[tokio::test]
async fn lifecycle_rounds_use_real_reservations_completion_and_child_restart() {
    run_fixture(Failure::None).await;
}
#[tokio::test]
async fn unqualified_dependency_skips_lifecycle_but_runs_independent_phase() {
    run_fixture(Failure::Unqualified).await;
}

#[tokio::test]
async fn missing_receipt_skips_only_the_dependent_phase_and_keeps_final_observation() {
    run_fixture(Failure::MissingReceipt).await;
}

#[tokio::test]
async fn lifecycle_failures_retain_accepted_work_and_prevent_later_requests() {
    for failure in [
        Failure::AfterCase,
        Failure::Finish,
        Failure::Restart,
        Failure::CancelRestart,
        Failure::RoundSettlement,
        Failure::FinalReadiness,
        Failure::Settlement,
        Failure::BeforeDispatchStop,
        Failure::BeforeDispatchFault,
        Failure::Dependency,
        Failure::Reservation,
    ] {
        run_fixture(failure).await;
    }
}
async fn run_fixture(failure: Failure) {
    let mut f = Fixture::new(failure);
    let (clients, calls, server) = endpoint(&f).await;
    let environment = BTreeMap::new();
    let expires_at = now().unwrap() + 30;
    let launcher = session::Launcher {
        directory: &f.directory,
        frozen: &f.frozen,
        environment: &environment,
        profile: None,
        managed: true,
        new_funding: false,
        expires_at,
    };
    let mut application = session::Application::start(
        launcher,
        &f.registry,
        &f.manifest,
        f.bundle(),
        (
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(30),
        ),
    )
    .unwrap();
    let stop = CancellationToken::new();
    let seconds = if failure == Failure::MissingReceipt {
        8
    } else {
        25
    };
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let observations = RefCell::new(Observations {
        failure,
        phase_deadline: None,
        run_deadline: deadline,
        finished: Vec::new(),
        restarted: false,
        reopened_pid: None,
        round_checked: false,
        final_checked: false,
        dependency_polls: Vec::new(),
    });
    OBSERVATIONS
        .scope(observations, async {
            let result = execute(
                &mut f.registry,
                &f.manifest,
                &clients,
                &mut application,
                deadline,
                &stop,
                &mut None,
            )
            .await;
            assert_eq!(
                result.is_ok(),
                matches!(failure, Failure::None | Failure::Unqualified),
                "{failure:?}: {result:?}"
            );
            if failure == Failure::MissingReceipt {
                assert_eq!(*calls.lock().unwrap(), ["prerequisite", "later"]);
                assert!(
                    Instant::now() >= deadline,
                    "final observation stopped early"
                );
                assert!(
                    f.registry
                        .verified_debits(&f.manifest.run_id)
                        .unwrap()
                        .is_empty()
                );
            } else if let Err(error) = result {
                let expected = match failure {
                    Failure::AfterCase => "fixture rotation observation failed",
                    Failure::Finish => "fixture refill readiness failed",
                    Failure::Restart => "fixture restart checkpoint failed after drain",
                    Failure::CancelRestart => "fixture restart cancelled after drain",
                    Failure::RoundSettlement => "fixture round settlement failed",
                    Failure::FinalReadiness => "fixture final readiness failed",
                    Failure::Settlement => {
                        "post-batch wait cannot fit within remaining phase/run/window deadline"
                    }
                    Failure::BeforeDispatchStop => {
                        "qualification cancelled, accepted calls remain reserved"
                    }
                    Failure::BeforeDispatchFault => {
                        "application failed during qualification observation"
                    }
                    Failure::Dependency => "fixture managed prerequisite readiness failed",
                    Failure::Reservation => {
                        "rotation did not occur within reviewed depletion calls"
                    }
                    Failure::None | Failure::Unqualified | Failure::MissingReceipt => {
                        unreachable!()
                    }
                };
                assert_eq!(error.to_string(), expected);
            }
            let expected_calls = match failure {
                Failure::BeforeDispatchStop
                | Failure::BeforeDispatchFault
                | Failure::Dependency
                | Failure::Reservation => vec![],
                Failure::Unqualified => vec!["later"],
                Failure::MissingReceipt => vec!["prerequisite", "later"],
                Failure::AfterCase | Failure::Settlement => vec!["d0"],
                Failure::Finish
                | Failure::Restart
                | Failure::CancelRestart
                | Failure::RoundSettlement => vec!["d0", "s0"],
                Failure::None | Failure::FinalReadiness => vec!["d0", "s0", "d1", "s1"],
            };
            assert_eq!(*calls.lock().unwrap(), expected_calls);
            for case in &f.manifest.cases {
                assert_eq!(
                    f.registry
                        .execution_state(&f.manifest.run_id, &case.id)
                        .unwrap(),
                    if expected_calls.contains(&case.id.as_str()) {
                        "COMPLETED"
                    } else {
                        "UNATTEMPTED"
                    }
                );
            }
            let report = f
                .registry
                .report(Some(&f.manifest.run_id), now().unwrap())
                .unwrap();
            assert_eq!(
                report["api_reserved_atomic"],
                (expected_calls.len() * 20000) as u64
            );
            if failure == Failure::MissingReceipt {
                OBSERVATIONS.with(|s| {
                    let state = s.borrow();
                    let polls = &state.dependency_polls;
                    assert!(polls.len() >= 2);
                    assert!(polls[0]);
                    assert!(polls[1..].iter().all(|full| !*full));
                });
                assert_eq!(report["test_budget_used_atomic"], 1);
                let prerequisite = report["cases"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|case| case["case"] == "prerequisite")
                    .unwrap();
                assert_eq!(prerequisite["settlement"], "PENDING");
                assert!(application.summaries().is_empty());
            }
            let timings: Vec<_> = report["runtime_events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["kind"] == "mcp_finished")
                .map(|e| e["detail"]["mcp_finished_ms"].as_u64().unwrap())
                .collect();
            assert_eq!(timings.len(), expected_calls.len());
            assert!(
                timings.windows(2).all(|pair| pair[0] <= pair[1]),
                "execution origin must not reset at restart"
            );
            observe(|s| {
                assert_eq!(
                    s.final_checked,
                    matches!(
                        failure,
                        Failure::None | Failure::FinalReadiness | Failure::Unqualified
                    )
                );
                Ok(())
            })
            .unwrap();
            let config = application.config();
            let closed = application
                .close(&f.registry, &f.manifest, &config, "fixture_done")
                .await
                .unwrap();
            assert_drained(&application, &closed);
            assert!(
                application
                    .summaries()
                    .iter()
                    .all(|s| s["complete"] == true)
            );
        })
        .await;
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn rotation_early_guards_preserve_attempted_state_and_reject_second_baselines() {
    for mode in ["partial", "attempted", "repeated"] {
        let mut f = Fixture::new(Failure::None);
        let environment = BTreeMap::new();
        let launcher = session::Launcher {
            directory: &f.directory,
            frozen: &f.frozen,
            environment: &environment,
            profile: None,
            managed: true,
            new_funding: false,
            expires_at: now().unwrap() + 30,
        };
        let mut application = session::Application::start(
            launcher,
            &f.registry,
            &f.manifest,
            f.bundle(),
            (
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(30),
            ),
        )
        .unwrap();
        if mode != "repeated" {
            let ids = if mode == "partial" {
                vec!["d0".into()]
            } else {
                vec!["d0".into(), "s0".into()]
            };
            for id in ids {
                f.registry
                    .reserve_batch(
                        &f.manifest.run_id,
                        &format!("prior_{id}"),
                        &[id],
                        now().unwrap(),
                    )
                    .unwrap();
            }
        } else {
            let request = f
                .registry
                .request_pool_observation(&f.manifest.run_id, "p", "pool", now().unwrap())
                .unwrap();
            let balance = |amount: &str| json!({"schema_version":2,"confirmed_balance_atomic":amount,"latest_balance_atomic":amount,"conservative_balance_atomic":amount,"block_height":1,"block_hash":format!("0x{}","11".repeat(32)),"latest_block_height":2,"latest_block_hash":format!("0x{}","22".repeat(32))});
            let observation = json!({"request":request,"session":application.current.binding.session,"pool":"p","pool_name":"pool","query_started_micros":1,"observed_micros":2,
                "state":{"schema_version":2,"state_schema_version":23,"funding_jobs":[],"source_operations":[],"treasury_id":f.manifest.treasury_id,"pools":[{"id":"p","name":"pool","enabled":true,"retirement_accounting":{"historical_unknown_count":0},"serving_ready":true,"inventory_ready":true,"retained_wallets":0,"retired_wallets":0,"funding_degraded":false,"generation":0,"addresses":[{"id":"a","target":"1","low_balance":false,"destination_disputed":null,"address":"a","balance_estimate_atomic":"0","role":"ACTIVE","destination_recorded":true},{"id":"b","target":"1","low_balance":false,"destination_disputed":null,"address":"b","balance_estimate_atomic":"0","role":"READY","destination_recorded":true}],"reserve_claims":[{"slot":"small","target_atomic":"100","maximum_output_atomic":"2000000","enabled":true,"generation":0,"wallet_id":"b","destination_ready":true}]}]},
                "balances":{"schema_version":2,"block_height":1,"block_hash":format!("0x{}", "11".repeat(32)),"wallets":{"a":balance("0"),"b":balance("20000")},"unresolved":{}}});
            let parsed_obs: crate::events::ApplicationPoolObservation =
                x402_treazury::config_io::decode_json(&observation).unwrap();
            let estimate = crate::lifecycle::depletion_estimate(&parsed_obs, "10000", 1).unwrap();
            f.registry
                .seed_observation(
                    &f.manifest.run_id,
                    "application_pool_observation",
                    &observation,
                    now().unwrap(),
                )
                .unwrap();
            // A ready observation cannot override a simultaneous stop.
            let stop = CancellationToken::new();
            stop.cancel();
            assert!(rotation::await_baseline(
                &f.registry, &f.manifest, &f.manifest.phases[0], &request,
                application.running().unwrap(), Instant::now() + Duration::from_secs(5), &stop
            ).await.is_err());
            let active = CancellationToken::new();
            let expired = bootstrap::wait_evidence(
                &mut f.registry,
                &f.manifest,
                bootstrap::WaitScope::Dependencies(&f.manifest.phases[0]),
                application.running().unwrap(),
                Instant::now(),
                &active,
            ).await.unwrap();
            assert!(matches!(expired, bootstrap::WaitOutcome::DependencyDeadline));
            // Unsigned sessions go directly to the final registry projection.
            let mut unsigned = f.manifest.clone();
            unsigned.start.pools.clear();
            let context = ExecutionContext {
                manifest: &unsigned,
                clients: &BTreeMap::new(),
                snapshot: &Value::Null,
                origin: Instant::now(),
                stop: &active,
            };
            let phase = &unsigned.phases[0];
            let run_end = Instant::now() + Duration::from_secs(30);
            assert!(!context.prerequisites_ready(
                &mut f.registry, phase, application.running().unwrap(), Instant::now(), run_end,
            ).await.unwrap());
            assert!(context.prerequisites_ready(
                &mut f.registry, phase, application.running().unwrap(), run_end, run_end,
            ).await.unwrap());
            assert!(rotation::await_baseline(
                &f.registry, &f.manifest, &f.manifest.phases[0], &request,
                application.running().unwrap(), Instant::now(), &active
            ).await.is_err());
            assert!(rotation::await_baseline(
                &f.registry, &f.manifest, &f.manifest.phases[0], &request,
                application.running().unwrap(), Instant::now() + Duration::from_secs(5), &active
            ).await.is_ok());
            f.registry.event(&f.manifest.run_id,"rotation_started",&json!({"phase":f.manifest.phases[0].id,"round":0,"request":request,"estimate":estimate}),now().unwrap()).unwrap();
        }
        let before = f
            .registry
            .report(Some(&f.manifest.run_id), now().unwrap())
            .unwrap();
        let result = rotation::Controller::start(
            &mut f.registry,
            &f.manifest,
            (&f.manifest.phases[0], 0),
            application.running().unwrap(),
            Instant::now() + Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        match mode {
            "attempted" => assert!(result.unwrap().is_none()),
            "partial" => assert_eq!(
                result.err().unwrap().to_string(),
                "partially dispatched rotation is observation-only; no automatic paid resumption"
            ),
            _ => assert_eq!(
                result.err().unwrap().to_string(),
                "rotation already started; retain observations rather than create another baseline"
            ),
        }
        let after = f
            .registry
            .report(Some(&f.manifest.run_id), now().unwrap())
            .unwrap();
        assert_eq!(before["cases"], after["cases"]);
        assert_eq!(before["runtime_events"], after["runtime_events"]);
        assert_eq!(before["api_reserved_atomic"], after["api_reserved_atomic"]);
        let config = application.config();
        assert_eq!(
            application
                .close(&f.registry, &f.manifest, &config, "guards_done")
                .await
                .unwrap()["complete"],
            true
        );
    }
}

#[tokio::test]
async fn managed_outage_and_late_observations_cannot_publish_success() {
    let mut f = Fixture::new(Failure::None);
    let environment = BTreeMap::new();
    let launcher = session::Launcher {
        directory: &f.directory,
        frozen: &f.frozen,
        environment: &environment,
        profile: None,
        managed: true,
        new_funding: false,
        expires_at: now().unwrap() + 30,
    };
    let mut application = session::Application::start(
        launcher,
        &f.registry,
        &f.manifest,
        f.bundle(),
        (
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(30),
        ),
    )
    .unwrap();
    let mut phase = f.manifest.phases[0].clone();
    phase.scenario = Scenario::TorOutage {
        warm_case: "d0".into(),
        cached_case: "s0".into(),
        uncached_case: "d1".into(),
    };
    let before = f
        .registry
        .report(Some(&f.manifest.run_id), now().unwrap())
        .unwrap();
    let stop = CancellationToken::new();
    let context = ExecutionContext {
        manifest: &f.manifest,
        clients: &BTreeMap::new(),
        snapshot: &Value::Null,
        origin: Instant::now(),
        stop: &stop,
    };
    let error = prepare_outage(
        &f.registry, &context, &phase, Instant::now() + Duration::from_secs(5),
        application.running().unwrap(), &mut None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "refusing Tor outage while a managed application is running; use a separate keyless deployment"
    );
    let evidence = json!({"phase":phase.id,"cached_case":"s0","uncached_case":"d1",
        "cached_help_identical":true,"uncached_http_connect_failure":true,"scope":"fixture"});
    assert!(record_observation(
        &f.registry, &f.manifest.run_id, "tor_outage_qualified", &evidence,
        application.running().unwrap(), Instant::now(), &stop,
    ).is_err());

    // Simulate a delayed wake after the initial fit check succeeds.
    let mut unsigned = f.manifest.clone();
    unsigned.start.pools.clear();
    unsigned.limits.post_batch_wait_ms = 100;
    tokio::time::pause();
    {
        let wait = settle_batch(
            &mut f.registry, &unsigned, &unsigned.phases[0], "fixture",
            &mut application, Instant::now() + Duration::from_secs(1), &stop,
        );
        tokio::pin!(wait);
        tokio::select! {
            biased;
            result = &mut wait => panic!("wait ended before clock advance: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(wait.await.is_err());
    }
    tokio::time::resume();
    let db = rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    let count = |kind| db.query_row(
        "SELECT COUNT(*) FROM events WHERE kind=?1", [kind], |row| row.get::<_, i64>(0),
    ).unwrap();
    assert_eq!(count("post_batch_wait"), 1);
    assert_eq!(count("post_batch_wait_completed"), 0);
    let after = f
        .registry
        .report(Some(&f.manifest.run_id), now().unwrap())
        .unwrap();
    assert_eq!(before["cases"], after["cases"]);
    assert_eq!(before["runtime_events"], after["runtime_events"]);
    assert_eq!(after["api_reserved_atomic"], 0);
    let config = application.config();
    assert_eq!(
        application
            .close(&f.registry, &f.manifest, &config, "outage_refused")
            .await
            .unwrap()["complete"],
        true
    );
}

#[test]
fn verified_bundle_retains_its_configuration_and_rejects_new_tampered_inputs() {
    let f = Fixture::new(Failure::None);
    let bundle = f.bundle();
    let pins = f.registry.pins(&f.manifest.run_id).unwrap();
    let catalogs = pins.catalogs.as_ref().unwrap();
    // Equivalent JSON can have a different registry digest.
    let raw = serde_json::to_string_pretty(&pins).unwrap();
    let digest = files::hash(&raw);
    assert_ne!(bundle.pins_digest, digest);
    let db = rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    assert_eq!(db.execute("UPDATE pins SET payload=?1,digest=?2 WHERE run=?3",
        rusqlite::params![raw, digest, f.manifest.run_id]).unwrap(), 1);
    drop(db);
    assert_eq!(f.bundle().pins_digest, digest);
    let original = files::read_private(&f.frozen).unwrap();
    std::fs::write(&f.frozen, b"changed").unwrap();
    assert_eq!(bundle.config_digest, files::hash(original));
    assert!(catalogs.verify(&f.manifest, &pins).is_err());
}

#[tokio::test]
async fn cancellation_during_binary_check_publishes_no_session() {
    let f = Fixture::new(Failure::None);
    let environment = BTreeMap::new();
    let launcher = session::Launcher {
        directory: &f.directory,
        frozen: &f.frozen,
        environment: &environment,
        profile: None,
        managed: true,
        new_funding: false,
        expires_at: now().unwrap() + 30,
    };
    let mut bundle = f.bundle();
    let stop = CancellationToken::new();
    bundle.binary.cancel_after_hash = Some(stop.clone());
    let count = || std::fs::read_dir(&f.directory).unwrap().count();
    let before = count();
    assert!(session::Application::start(launcher, &f.registry, &f.manifest, bundle,
        (&stop, Instant::now() + Duration::from_secs(30))).is_err());
    assert!(stop.is_cancelled());
    assert_eq!(count(), before);
    let report = f.registry.report(Some(&f.manifest.run_id), now().unwrap()).unwrap();
    assert!(!report["runtime_events"].as_array().unwrap().iter().any(|e|
        matches!(e["kind"].as_str(), Some("application_session" | "funding_execution"))));
}

#[test]
fn absolute_expiry_preserves_fractional_seconds_and_caps_distant_windows() {
    let wall = Duration::from_millis(100_900);
    assert_eq!(remaining_budget(wall, 101, 60), Duration::from_millis(100));
    assert_eq!(remaining_budget(Duration::from_secs(101), 101, 60), Duration::ZERO);
    assert_eq!(remaining_budget(wall, 100, 60), Duration::ZERO);
    assert_eq!(remaining_budget(wall, u64::MAX, 60), Duration::from_secs(60));
}

#[tokio::test]
async fn malformed_mcp_boolean_stays_out_of_diagnostics_and_reports() {
    const MARKER: &str = "REJECTED_MCP_BOOLEAN";
    let mut f = Fixture::new(Failure::None);
    let run = &f.manifest.run_id;
    f.registry
        .reserve_batch(run, "batch", &["d0".into()], now().unwrap())
        .unwrap();
    f.registry.dispatching(run, "d0").unwrap();
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(|| async {
            axum::Json(json!({"jsonrpc":"2.0","id":"d0","result":{"content":[],"isError":MARKER}}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = mcp::Client {
        http: NetworkContext::new(Default::default())
            .unwrap()
            .discovery(&endpoint, Duration::from_secs(2))
            .unwrap(),
        endpoint,
        token: "fixture".into(),
    };
    let result = client.call("d0", "api_read", json!({}), 10000).await;
    let error = result.as_ref().unwrap_err();
    assert!(!format!("{error:#} {error:?}").contains(MARKER));
    record_completion(
        &mut f.registry,
        &f.manifest,
        McpCompletion::capture("d0".into(), result, Some(0), Instant::now(), Instant::now() + Duration::from_secs(1)),
    )
    .unwrap();
    let report = f.registry.report(Some(run), now().unwrap()).unwrap();
    assert!(!report.to_string().contains(MARKER));
    assert!(report["runtime_events"].as_array().unwrap().iter().any(|e|
        e["kind"] == "mcp_failure" && e["detail"]["category"] == "mcp_request_failure"
    ));
    server.abort();
}

#[tokio::test(start_paused = true)]
async fn completion_time_precedes_collection_and_includes_the_final_poll() {
    let origin = Instant::now();
    let end = origin + Duration::from_secs(1);
    let mut f = Fixture::new(Failure::None);
    let run = &f.manifest.run_id;
    f.registry.reserve_batch(run, "batch", &["d0".into()], now().unwrap()).unwrap();
    f.registry.dispatching(run, "d0").unwrap();
    let result = || Ok((br#"{"result":{"content":[]}}"#.to_vec(), true));
    let peer = McpCompletion::capture("d0".into(), result(), Some(0), origin, end);
    let call = tokio::time::timeout_at(end, async {
        assert!(Instant::now() < end);
        // Poll the clock advance once without yielding, like a synchronous decode.
        let mut advance = std::pin::pin!(tokio::time::advance(Duration::from_secs(2)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let _ = advance.as_mut().poll(&mut cx);
        assert!(Instant::now() > end);
        result()
    });
    let late = McpCompletion::capture("late".into(), call.await.unwrap(), Some(0), origin, end);
    assert!(late.late);
    record_completion(&mut f.registry, &f.manifest, peer).unwrap();
    assert!(f.registry.response(run, "d0").is_ok());
}

#[tokio::test]
async fn cover_shortage_exits_incomplete_while_corrupt_cover_stays_fatal() {
    use crate::registry::{Authorization, Pins};
    use x402_treazury::cover::metrics::{Metrics, REPORT_PREFIX};
    for valid_zero_sample_cover in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let store = x402_treazury::rotation::store::Store::create(
            &state,
            &dir.path().join("key"),
            1,
            b"cover shortage fixture",
        )
        .unwrap();
        let mut m = crate::tests::manifest();
        m.treasury_id = store.id().to_owned();
        drop(store);
        m.binary = dir.path().join("child.sh");
        let report_line = if valid_zero_sample_cover {
            format!(
                "printf '{REPORT_PREFIX}{}\\n' >&2\n",
                json!({
                    "version": 1,
                    "connection_affinity": "pooled_best_effort_unobserved",
                    "metrics": Metrics::default()
                })
            )
        } else {
            String::new()
        };
        std::fs::write(
            &m.binary,
            format!("#!/bin/sh\nwhile read line; do :; done\n{report_line}exit 0\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&m.binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        m.evidence_dir = dir.path().join("evidence");
        files::create_dir(&m.evidence_dir).unwrap();
        m.start.pools.clear();
        m.phases[0].pools.clear();
        m.phases[0].scenario = Scenario::Unsigned {};
        m.cases[0].unsigned = true;
        m.cases[0].reserve_usdc = "0".into();
        m.cases[0].checks = vec![crate::semantics::Check::TextContains { text: "ok".into() }];
        m.limits.new_funding_jobs = 0;
        m.limits.total_test_budget_usdc = "0".into();
        m.windows[0].not_after = now().unwrap() as u64 + 120;
        let directory = m.evidence_dir.join(&m.run_id);
        files::create_dir(&directory).unwrap();
        let frozen = directory.join("deployment.toml");
        let cover_cfg = crate::cover_fixture::config(
            crate::cover_fixture::Profile::Ranges,
            crate::cover_fixture::Distribution::Uniform,
            1,
        )
        .unwrap()
        .unwrap();
        let mut config: MetaConfig =
            x402_treazury::config_io::parse_toml("version = 1\n[servers]\n").unwrap();
        config.network.cover_traffic_enabled = Some(true);
        let mut source_table = toml::Table::new();
        source_table.insert(
            "cover_traffic".into(),
            toml::Value::try_from(cover_cfg).unwrap(),
        );
        config.sources.insert(
            m.cases[0].source.clone(),
            x402_treazury::deployment::SourceConfig {
                provider: source_table,
                wallet: None,
                allow_catalog_failure: false,
                send_tools: Default::default(),
            },
        );
        files::publish(&frozen, toml::to_string_pretty(&config).unwrap().as_bytes()).unwrap();
        let build = x402_treazury::build_identity::current();
        let tool = json!({
            "name": m.cases[0].tool,
            "source": m.cases[0].source,
            "description": "fixture",
            "input_schema": {"type": "object"},
            "method": "GET",
            "path": "/read"
        });
        let snapshot = json!({"version": 1, "inventory": [{"server": m.cases[0].server, "tools": [tool]}]});
        for (name, data) in [
            ("snapshot.json", serde_json::to_vec(&snapshot).unwrap()),
            ("frozen-snapshot.json", serde_json::to_vec(&snapshot).unwrap()),
            ("build.json", serde_json::to_vec(&build).unwrap()),
        ] {
            files::publish(&directory.join(name), &data).unwrap();
        }
        let pinned_files = [
            "snapshot.json",
            "frozen-snapshot.json",
            "build.json",
            "deployment.toml",
        ]
        .into_iter()
        .map(|n| (n.into(), files::hash_file(&directory.join(n)).unwrap()))
        .collect();
        let resolved = json!({
            "servers": {"main": {"listen": "127.0.0.1:8765", "provider_management_local": false, "provider_management_remote": false, "raw_url_calls": false}},
            "sources": {},
            "resolved_wallets": {"test": {"mode": "static"}},
            "wallet_bindings": {"main": {"api": {"wallet": "test"}}},
            "treasury": {"id": m.treasury_id, "state_dir": "state"},
            "network": {"mode": "direct"}
        });
        let pins = Pins {
            binary_sha256: files::hash_file(&m.binary).unwrap(),
            cargo_lock_sha256: build.cargo_lock_sha256.clone(),
            source_revision: build.source_revision.clone(),
            source_dirty: build.source_dirty,
            resolved_config: resolved,
            qualification: "catalogs_prepared".into(),
            catalogs: Some(crate::preparation::CatalogPins {
                build,
                directory: directory.clone(),
                files: pinned_files,
            }),
        };
        let auth = Authorization {
            version: 1,
            id: m.registry_authorization.clone(),
            treasury_id: m.treasury_id.clone(),
            cumulative_test_budget_usdc: "0".into(),
            cumulative_new_jobs: 0,
        };
        let mut registry = Registry::authorize(&state, &auth, now().unwrap()).unwrap();
        let plan = crate::planner::build(&m, &pins.resolved_config).unwrap();
        registry.prepare(&plan, &pins, now().unwrap()).unwrap();
        registry.begin_execution(&m.run_id, now().unwrap()).unwrap();
        let (saved_pins, digest) = registry.pins_with_digest(&m.run_id).unwrap();
        let bundle = saved_pins
            .catalogs
            .as_ref()
            .unwrap()
            .verify_with_digest(&m, &saved_pins, digest)
            .unwrap();
        let environment = BTreeMap::new();
        let stop = CancellationToken::new();
        let mut application = session::Application::start(
            session::Launcher {
                directory: &directory,
                frozen: &frozen,
                environment: &environment,
                profile: None,
                managed: false,
                new_funding: false,
                expires_at: now().unwrap() + 60,
            },
            &registry,
            &m,
            bundle,
            (&stop, Instant::now() + Duration::from_secs(30)),
        )
        .unwrap();
        let session_id = application.current.binding.session.clone();
        let case_id = m.cases[0].id.clone();
        registry
            .reserve_batch(&m.run_id, "b0", std::slice::from_ref(&case_id), now().unwrap())
            .unwrap();
        registry.dispatching(&m.run_id, &case_id).unwrap();
        registry
            .event(
                &m.run_id,
                "application_claim",
                &json!({
                    "case": case_id,
                    "session": session_id,
                    "server": m.cases[0].server,
                    "tool": m.cases[0].tool,
                    "source": m.cases[0].source,
                    "mode": "unsigned",
                    "started_micros": 1
                }),
                now().unwrap(),
            )
            .unwrap();
        registry
            .event(
                &m.run_id,
                "application_finished",
                &json!({
                    "case": case_id,
                    "session": session_id,
                    "is_error": false,
                    "failure_category": null,
                    "elapsed_ms": 1,
                    "finished_micros": 2
                }),
                now().unwrap(),
            )
            .unwrap();
        let body = serde_json::to_vec(&json!({
            "result": {"content": [{"type": "text", "text": "ok"}]}
        }))
        .unwrap();
        registry
            .record_result(&m.run_id, &case_id, Some(&body), Some(true), true)
            .unwrap();
        let cfg = application.config();
        application
            .close(&registry, &m, &cfg, "cases_finished")
            .await
            .unwrap();
        // Without cover-shortage handling, summarize() itself would report Passed (0).
        assert_eq!(summarize(&registry, &m).unwrap(), 0);
        let published = publish_completion(&mut registry, &m.run_id, false, &application);
        if valid_zero_sample_cover {
            let (cover, report) = published.expect("valid zero-sample cover must not be fatal");
            assert_eq!(
                finalize_run_exit(&registry, &m, Ok(()), &stop, &cover, &report).unwrap(),
                3
            );
            stop.cancel();
            assert_eq!(
                finalize_run_exit(&registry, &m, Ok(()), &stop, &cover, &report).unwrap(),
                3
            );
        } else {
            assert!(
                published.is_err(),
                "missing/corrupt cover evidence must fail publish_completion fatally"
            );
        }
    }
}

#[tokio::test]
async fn expired_phase_deadline_stops_round_without_failing_execution() {
    let mut f = Fixture::new(Failure::None);
    let (clients, calls, server) = endpoint(&f).await;
    let environment = BTreeMap::new();
    let expires_at = now().unwrap() + 30;
    let launcher = session::Launcher {
        directory: &f.directory,
        frozen: &f.frozen,
        environment: &environment,
        profile: None,
        managed: true,
        new_funding: false,
        expires_at,
    };
    let stop = CancellationToken::new();
    let mut application = session::Application::start(
        launcher,
        &f.registry,
        &f.manifest,
        f.bundle(),
        (&stop, Instant::now() + Duration::from_secs(30)),
    )
    .unwrap();
    let snapshot = json!({});
    let execution = ExecutionContext {
        manifest: &f.manifest,
        clients: &clients,
        snapshot: &snapshot,
        origin: Instant::now(),
        stop: &stop,
    };
    let phase = f.manifest.phases[0].clone();
    let mut rotation = None;
    let expired = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let outcome = execution
        .run_batch(
            &mut f.registry,
            &phase,
            &["d0".into()],
            &mut rotation,
            &mut application,
            expired,
        )
        .await
        .unwrap();
    assert!(matches!(outcome, BatchOutcome::StopRound));
    // Cancellation/health checks still precede the expired-deadline stop.
    stop.cancel();
    assert!(
        execution
            .run_batch(
                &mut f.registry,
                &phase,
                &["d0".into()],
                &mut rotation,
                &mut application,
                expired,
            )
            .await
            .is_err()
    );
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(
        f.registry
            .execution_state(&f.manifest.run_id, "d0")
            .unwrap(),
        "UNATTEMPTED"
    );
    let config = application.config();
    application
        .close(&f.registry, &f.manifest, &config, "cases_finished")
        .await
        .unwrap();
    server.abort();
}

#[test]
fn finalize_run_exit_preserves_fatal_errors_and_marks_incomplete_outcomes() {
    let f = Fixture::new(Failure::None);
    let report = f
        .registry
        .report(Some(&f.manifest.run_id), now().unwrap())
        .unwrap();
    let cover = json!({"status":"disabled"});
    let stop = CancellationToken::new();

    assert_eq!(
        finalize_run_exit(
            &f.registry,
            &f.manifest,
            Err(incomplete("bootstrap deadline reached")),
            &stop,
            &cover,
            &report,
        )
        .unwrap(),
        3
    );

    let fatal = finalize_run_exit(
        &f.registry,
        &f.manifest,
        Err(anyhow::anyhow!("inventory mismatch")),
        &stop,
        &cover,
        &report,
    )
    .unwrap_err();
    assert_eq!(fatal.to_string(), "inventory mismatch");

    // A fatal error stays fatal even if cancellation also arrived.
    stop.cancel();
    let fatal_after_cancel = finalize_run_exit(
        &f.registry,
        &f.manifest,
        Err(anyhow::anyhow!("executable changed before launch")),
        &stop,
        &cover,
        &report,
    )
    .unwrap_err();
    assert_eq!(
        fatal_after_cancel.to_string(),
        "executable changed before launch"
    );

    assert_eq!(
        finalize_run_exit(&f.registry, &f.manifest, Ok(()), &stop, &cover, &report).unwrap(),
        3
    );
}

#[tokio::test]
async fn run_batch_propagates_registry_errors_instead_of_skipping_or_stopping_round() {
    let mut f = Fixture::new(Failure::None);
    let (clients, calls, server) = endpoint(&f).await;
    let environment = BTreeMap::new();
    let launcher = session::Launcher {
        directory: &f.directory,
        frozen: &f.frozen,
        environment: &environment,
        profile: None,
        managed: true,
        new_funding: false,
        expires_at: now().unwrap() + 30,
    };
    let stop = CancellationToken::new();
    let mut application = session::Application::start(
        launcher,
        &f.registry,
        &f.manifest,
        f.bundle(),
        (&stop, Instant::now() + Duration::from_secs(30)),
    )
    .unwrap();
    let snapshot = json!({});
    let execution = ExecutionContext {
        manifest: &f.manifest,
        clients: &clients,
        snapshot: &snapshot,
        origin: Instant::now(),
        stop: &stop,
    };
    let phase = f.manifest.phases[0].clone();
    let mut rotation = None;
    let deadline = Instant::now() + Duration::from_secs(30);

    // A missing/unreadable execution_state row must fail instead of skipping the batch.
    assert!(
        execution
            .run_batch(
                &mut f.registry,
                &phase,
                &["missing_case".into()],
                &mut rotation,
                &mut application,
                deadline,
            )
            .await
            .is_err()
    );

    // A SQLite write/schema failure during reservation must propagate as fatal,
    // not collapse into BatchOutcome::StopRound.
    let db = rusqlite::Connection::open(f.state.join("live-integration/registry.sqlite")).unwrap();
    db.execute("DROP TABLE batches", []).unwrap();
    drop(db);
    let error = execution
        .run_batch(
            &mut f.registry,
            &phase,
            &["d0".into()],
            &mut rotation,
            &mut application,
            deadline,
        )
        .await
        .err()
        .expect("SQLite failure during reserve_at must propagate");
    assert!(error.downcast_ref::<IncompleteRun>().is_none());
    assert!(calls.lock().unwrap().is_empty());

    let config = application.config();
    application
        .close(&f.registry, &f.manifest, &config, "cases_finished")
        .await
        .unwrap();
    server.abort();
}
