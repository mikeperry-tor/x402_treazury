//! Offline executable boundaries, with synthetic stores and no real wallet material.
#[path = "cli_contracts/cache_warm.rs"]
mod cache_warm;
#[path = "cli_contracts/pricing_inspection.rs"]
mod pricing_inspection;
#[path = "cli_contracts/stdio.rs"]
mod stdio;
#[path = "cli_contracts/wallet_group_preview.rs"]
mod wallet_group_preview;
#[path = "cli_contracts/wallet_workflow.rs"]
mod wallet_workflow;

#[path = "support/ports.rs"]
mod ports;
#[path = "support/tls.rs"]
mod tls;
use axum::serve::Listener as _;
use x402_treazury::network;
#[path = "support/capacity.rs"]
mod capacity_fixture;
#[path = "support/funding_quote.rs"]
mod quote_fixture;
#[path = "support/rpc_evidence.rs"]
mod rpc_evidence;
#[path = "support/socks.rs"]
mod socks;
#[path = "support/zcash_transaction.rs"]
mod zcash_transaction;
use serde_json::{Value, json};
use std::{path::Path, process::Output};
use x402_treazury::rotation::store::Store;
async fn run(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"));
    command
        .current_dir(dir)
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .env("RUST_BACKTRACE", "1")
        .env("RUST_LIB_BACKTRACE", "1")
        .args(args)
        .kill_on_drop(true);
    for (key, value) in env {
        command.env(key, value);
    }
    tokio::time::timeout(std::time::Duration::from_secs(20), command.output())
        .await
        .unwrap()
        .unwrap()
}
fn private_registry_fixture(path: &Path) -> rusqlite::Connection {
    tempfile::NamedTempFile::new_in(path.parent().unwrap())
        .unwrap()
        .persist_noclobber(path)
        .unwrap();
    rusqlite::Connection::open(path).unwrap()
}

fn good(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn bad(output: Output) -> String {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("error:"));
    assert!(!error.contains("stack backtrace"));
    assert!(!error.contains("panicked at"));
    error
}

#[tokio::test]
async fn serve_missing_wallet_directory_names_resolved_path_and_suggests_init() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config_dir = dir.join("configuration");
    std::fs::create_dir(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("spec.json"),
        r#"{"operations":[{"method":"GET","path":"/read"}]}"#,
    )
    .unwrap();
    for identity in ["", "id='cba35c99-91ae-4ec8-b639-169f8b268e89'"] {
        std::fs::write(
            config_dir.join("deployment.toml"),
            format!(
                r#"version=1
[treasury]
{identity}
state_dir='new-wallet'
[funding]
auto_fund=false
base_rpc_url_env='BASE'
base_rpc_fallback_url_envs=[]
[wallets.web]
mode='zcash_rotation'
max_api_payment_usdc='1'
reserves={{small={{funding_amount_usdc='1'}}}}
[sources.api]
spec='spec.json'
base_url='https://offline.invalid'
[servers.web]
listen='127.0.0.1:0'
auth=false
wallet='web'
sources=['api']
"#
            ),
        )
        .unwrap();
        let error = bad(run(
            dir,
            &["serve", "--config", "configuration/deployment.toml"],
            &[("BASE", "http://127.0.0.1:1")],
        )
        .await);
        let wallet_dir = Path::new("configuration").join("new-wallet");
        assert!(
            error.contains("ERROR") && error.contains("MCP serving could not start or continue"),
            "{error}"
        );
        assert!(
            error.contains(&format!(
                "wallet directory '{}' was not found",
                wallet_dir.display()
            )),
            "{error}"
        );
        assert!(
            error.contains("new wallet, run `wallet init` with the same configuration"),
            "{error}"
        );
        assert!(!dir.join(wallet_dir).exists());
    }
}

#[tokio::test]
async fn terminal_cli_diagnostics_distinguish_inspection_and_unavailable_serving() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path();
    let missing = bad(run(
        directory,
        &["config", "show", "--config", "missing.toml"],
        &[],
    )
    .await);
    assert!(
        missing.contains("WARN") && missing.contains("requested CLI operation could not complete"),
        "{missing}"
    );

    std::fs::write(
        directory.join("spec.json"),
        json!({"paths":{"/private-path":{
            "post":{"requestBody":{"content":{"application/xml":{"schema":{"type":"string"}}}}}
        }}})
        .to_string(),
    )
    .unwrap();
    for (args, level, effect) in [
        (
            vec![
                "serve",
                "--spec",
                "spec.json",
                "--base-url",
                "https://example.com",
            ],
            "ERROR",
            "MCP serving could not start or continue",
        ),
        (
            vec![
                "catalog",
                "tools",
                "--spec",
                "spec.json",
                "--base-url",
                "https://example.com",
            ],
            "WARN",
            "requested CLI operation could not complete",
        ),
    ] {
        let error = bad(run(directory, &args, &[]).await);
        assert!(error.contains(level) && error.contains(effect), "{error}");
        assert!(error.contains("catalog_incomplete"), "{error}");
        assert!(error.contains("catalog_operations_omitted"), "{error}");
    }
    let invalid_filter = bad(run(
        directory,
        &["build-info"],
        &[("RUST_LOG", "[PRIVATE_VALUE")],
    )
    .await);
    assert!(
        !invalid_filter.contains("PRIVATE_VALUE")
            && invalid_filter.contains("WARN")
            && invalid_filter.contains("invalid RUST_LOG filter"),
        "{invalid_filter}"
    );
}

#[tokio::test]
async fn deployment_routing_explanation_is_json_and_requires_deployment_input() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join("api.json"),
        json!({"paths":{
            "/read":{"get":{}},"/hidden":{"get":{}},"/future":{"post":{}}
        }})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("provider.toml"),
        "spec='api.json'\nbase_url='https://offline.invalid'\nprefix='vendor'\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("deployment.toml"),
        r#"
version=1
[sources.alias]
extends='provider.toml'
send_tools=[
    {to='exclude',tools=['hidden']},
    {to=['one','two'],tools=['read']},
    {to='two'},
]
[wallets.w]
mode='static'
private_key_env='UNREAD_ROUTING_KEY'
max_api_payment_usdc='1'
[servers.one]
listen='127.0.0.1:0'
bearer_token_env='UNREAD_ROUTING_TOKEN'
wallet='w'
discover_on_demand=true
[servers.two]
listen='127.0.0.1:0'
bearer_token_env='UNREAD_ROUTING_TOKEN'
wallet='w'
discover_on_demand=true
exclude_tools=['vendor_read']
"#,
    )
    .unwrap();
    let shown = good(run(dir, &["config", "show", "--config", "deployment.toml"], &[]).await);
    assert_eq!(shown["sources"]["alias"]["send_tools"][0]["to"], "exclude");
    assert_eq!(shown["servers"]["one"]["sources"], json!([]));
    let explained = good(
        run(
            dir,
            &[
                "config",
                "check",
                "--config",
                "deployment.toml",
                "--explain-routing",
            ],
            &[],
        )
        .await,
    );
    let inventory = good(
        run(
            dir,
            &["catalog", "tools", "--config", "deployment.toml"],
            &[],
        )
        .await,
    );
    assert_eq!(explained["servers"], inventory);
    assert_eq!(explained["wallet_summary"]["managed_pool_count"], 0);
    let decision = |name: &str| {
        explained["routing"]["alias"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()
    };
    assert_eq!(decision("vendor_hidden")["action"], "exclude");
    assert_eq!(decision("vendor_hidden")["effective_targets"], json!([]));
    assert_eq!(
        decision("vendor_read")["routed_targets"],
        json!(["one", "two"])
    );
    assert_eq!(decision("vendor_read")["effective_targets"], json!(["one"]));
    assert_eq!(
        decision("vendor_read")["wallet_bindings"]["one"]["wallet"],
        "w"
    );
    assert_eq!(decision("vendor_future")["catch_all"], true);
    let rejected = bad(run(
        dir,
        &[
            "config",
            "check",
            "--provider",
            "provider.toml",
            "--explain-routing",
        ],
        &[],
    )
    .await);
    assert!(rejected.contains("--config"), "{rejected}");
    assert!(!dir.join("state").exists());
}

#[tokio::test]
async fn source_inspection_lists_saved_tools_without_tokens_catalog_fetches_or_registry_writes() {
    use sha2::{Digest, Sha256};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    // Inspection must not load wallet credentials or connect to saved URLs.
    std::fs::write(dir.join("registry.toml"), "version=1\n[wallets.payer]\nmode='static'\nprivate_key_env='UNREAD_KEY'\n[servers.toolbox]\nlisten='127.0.0.1:0'\nbearer_token_env='UNREAD_TOKEN'\nwallet='payer'\nprovider_management_remote=true\nsource_registry_file='registry.sqlite'\n").unwrap();
    let id = "00000000-0000-0000-0000-000000000001";
    let document = json!({"openapi":"3.0.3","servers":[{"url":"https://api.example.com"}],"paths":{"/read":{"get":{"description":"PRIVATE_SCHEMA_SENTINEL"}},"/write":{"post":{}}}}).to_string();
    let record = json!({"id":id,"owner":"toolbox","candidate":{"name":"demo","spec_url":"https://api.example.com/openapi.json","lifetime":"persistent"},"targets":["toolbox"],"revision":2,"document":document,"hash":alloy_primitives::hex::encode(Sha256::digest(document.as_bytes())),"format":1,"accepted_at":1,"updated_at":2,"removed":false,"disabled":null});
    let db = private_registry_fixture(&dir.join("registry.sqlite"));
    db.execute_batch(
        "CREATE TABLE snapshot(id INTEGER PRIMARY KEY,json TEXT NOT NULL); PRAGMA user_version=1;",
    )
    .unwrap();
    db.execute(
        "INSERT INTO snapshot VALUES(1,?1)",
        [json!({"generation":2,"records":{id:record}}).to_string()],
    )
    .unwrap();
    let before = std::fs::read(dir.join("registry.sqlite")).unwrap();
    let output = run(
        dir,
        &["sources", "inspect", "--config", "registry.toml"],
        &[],
    )
    .await;
    assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE_SCHEMA_SENTINEL"));
    let shown = good(output);
    let shown = &shown["toolbox"];
    assert_eq!(shown["generation"], 2);
    assert_eq!(shown["sources"].as_array().unwrap().len(), 1);
    assert_eq!(shown["sources"][0]["id"], id);
    assert_eq!(
        shown["sources"][0]["tools"],
        json!([
            {"name":"dyn_demo__read","method":"GET","path":"/read"},
            {"name":"dyn_demo__write","method":"POST","path":"/write"}
        ])
    );
    assert_eq!(std::fs::read(dir.join("registry.sqlite")).unwrap(), before);
    assert!(!dir.join("registry.sqlite.owner.lock").exists());
    assert!(!dir.join("state").exists());
}

#[tokio::test]
async fn source_removal_selects_saved_names_and_empty_bulk_removal_preserves_registry() {
    use sha2::{Digest, Sha256};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join("registry.toml"), "version=1\n[wallets.payer]\nmode='static'\nprivate_key_env='UNREAD_KEY'\n[servers.toolbox]\nlisten='127.0.0.1:0'\nbearer_token_env='UNREAD_TOKEN'\nwallet='payer'\nprovider_management_remote=true\nsource_registry_file='registry.sqlite'\n").unwrap();
    let document = json!({"openapi":"3.0.3","servers":[{"url":"https://offline.invalid"}],"paths":{"/read":{"get":{}}}}).to_string();
    let selected_id = "00000000-0000-0000-0000-000000000001";
    let remaining_id = "00000000-0000-0000-0000-000000000002";
    let record = |id: &str, name: &str, disabled: Value| json!({"id":id,"owner":"toolbox","candidate":{"name":name,"spec_url":"https://offline.invalid/openapi.json","lifetime":"persistent"},"targets":["toolbox"],"revision":1,"document":document,"hash":alloy_primitives::hex::encode(Sha256::digest(document.as_bytes())),"format":1,"accepted_at":1,"updated_at":1,"removed":false,"disabled":disabled});
    let db = private_registry_fixture(&dir.join("registry.sqlite"));
    db.execute_batch(
        "CREATE TABLE snapshot(id INTEGER PRIMARY KEY,json TEXT NOT NULL); PRAGMA user_version=1;",
    )
    .unwrap();
    db.execute(
        "INSERT INTO snapshot VALUES(1,?1)",
        [json!({"generation":2,"records":{
            selected_id:record(selected_id,"savedname",Value::Null),
            remaining_id:record(remaining_id,"disabledname",json!("saved_catalog_invalid"))
        }})
        .to_string()],
    )
    .unwrap();
    drop(db);
    let base = [
        "sources",
        "remove",
        "--config",
        "registry.toml",
        "--server",
        "toolbox",
    ];
    let mut selected = base.to_vec();
    selected.extend(["--source", "savedname"]);
    let removed = good(run(dir, &selected, &[]).await);
    assert_eq!(removed["source_id"], selected_id);
    assert_eq!(removed["name"], "savedname");
    assert_eq!(removed["removed"], true);

    let mut all = base.to_vec();
    all.push("--all");
    let removed = good(run(dir, &all, &[]).await);
    assert_eq!(removed["server"], "toolbox");
    assert_eq!(removed["removed_count"], 1);
    assert_eq!(removed["sources"][0]["source_id"], remaining_id);
    assert_eq!(removed["sources"][0]["removed"], true);
    let inspect = ["sources", "inspect", "--config", "registry.toml"];
    let tombstones = good(run(dir, &inspect, &[]).await);
    assert_eq!(tombstones["toolbox"]["generation"], 4);
    let sources = tombstones["toolbox"]["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    for source in sources {
        assert_eq!(source["removed"], true);
        assert_eq!(source["tools"], json!([]));
        assert_eq!(source["revision"], 2);
    }
    let before = std::fs::read(dir.join("registry.sqlite")).unwrap();
    assert_eq!(
        good(run(dir, &all, &[]).await),
        json!({"server":"toolbox","removed_count":0,"sources":[]})
    );
    assert_eq!(std::fs::read(dir.join("registry.sqlite")).unwrap(), before);
    assert_eq!(good(run(dir, &inspect, &[]).await), tombstones);
    assert!(!dir.join("state").exists());
}

#[tokio::test]
async fn backup_recovery_and_registry_inspection_are_offline_and_non_destructive() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let state = dir.join("state");
    let key = dir.join("key");
    let mut store = Store::create(&state, &key, 1, b"synthetic snapshot").unwrap();
    let id = store.id().to_owned();
    let pool = crate::capacity_fixture::declare_and_allocate!(
        store,
        "fixture",
        crate::capacity_fixture::two_reserves("5"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )
    .unwrap();
    let jobs = store.funding_jobs().unwrap();
    let pending = &jobs[1];
    store
        .select_quote_terms_for_attempt(&pending.id, &pending.operation_id, &pending.target)
        .unwrap();
    store
        .save_funding_quote_for_operation(
            &pending.id,
            &pending.operation_id,
            &quote_fixture::bound(&pending.target, &pending.recipient, "quote"),
            &pending.target,
        )
        .unwrap();
    store
        .accept_preparation(&pending.operation_id, Some(&pool), 100, None)
        .unwrap();
    store
        .prepare(
            &pending.operation_id,
            1,
            b"prepared snapshot",
            b"signed bytes",
        )
        .unwrap();
    let backup = [
        "wallet",
        "backup",
        "--state-dir",
        "state",
        "--key-file",
        "key",
        "--treasury-id",
        &id,
        "--destination",
        "backup",
    ];
    assert!(bad(run(dir, &backup, &[]).await).contains("state_in_use"));
    assert!(!dir.join("backup").exists());
    drop(store);
    let mut wrong = backup;
    wrong[7] = "wrong-uuid";
    assert!(bad(run(dir, &wrong, &[]).await).contains("treasury ID does not match"));
    assert!(!dir.join("backup").exists());
    assert_eq!(
        good(run(dir, &backup, &[]).await),
        json!({"backup_complete":true})
    );
    bad(run(dir, &backup, &[]).await);
    let restored = Store::open(&dir.join("backup"), &dir.join("backup/key"), &id).unwrap();
    assert_eq!(
        restored
            .prepared_bytes(&pending.operation_id)
            .unwrap()
            .as_slice(),
        b"signed bytes"
    );
    drop(restored);
    let mut recover = vec![
        "wallet",
        "recover-unprepared",
        "--state-dir",
        "state",
        "--key-file",
        "key",
        "--treasury-id",
        id.as_str(),
        "--job-id",
        pending.id.as_str(),
    ];
    bad(run(dir, &recover, &[]).await);
    recover[9] = jobs[0].id.as_str();
    assert_eq!(
        good(run(dir, &recover, &[]).await),
        json!({"funding_attempt_closed":true})
    );
    let store = Store::open(&state, &key, &id).unwrap();
    let now = store.funding_jobs().unwrap();
    assert_eq!(
        now.iter()
            .find(|j| j.id == jobs[0].id)
            .unwrap()
            .operation_id,
        jobs[0].operation_id
    );
    assert_eq!(
        store
            .prepared_bytes(&pending.operation_id)
            .unwrap()
            .as_slice(),
        b"signed bytes"
    );
    drop(store);
    assert_eq!(
        good(
            run(
                dir,
                &["wallet", "status", "--json", "--state-dir", "state"],
                &[]
            )
            .await
        )["treasury_id"],
        id
    );
    bad(run(dir, &["wallet", "status", "--state-dir", "missing"], &[]).await);
    assert!(!dir.join("missing").exists());
    std::fs::write(
        dir.join("registry.toml"),
        "version=1\n[wallets.payer]\nmode='static'\nprivate_key_env='UNREAD_KEY'\n[servers.toolbox]\nlisten='127.0.0.1:0'\nbearer_token_env='UNREAD_TOKEN'\nwallet='payer'\nprovider_management_remote=true\nsource_registry_file='registry.sqlite'\n",
    )
    .unwrap();
    let inspect = ["sources", "inspect", "--config", "registry.toml"];
    bad(run(dir, &inspect, &[]).await);
    assert!(!dir.join("registry.sqlite").exists());
    let db = private_registry_fixture(&dir.join("registry.sqlite"));
    db.execute_batch(
        "CREATE TABLE snapshot(id INTEGER PRIMARY KEY,json TEXT NOT NULL); PRAGMA user_version=1;",
    )
    .unwrap();
    db.execute(
        "INSERT INTO snapshot VALUES(1,?1)",
        [json!({"generation":7,"records":{}}).to_string()],
    )
    .unwrap();
    drop(db);
    let before = std::fs::read(dir.join("registry.sqlite")).unwrap();
    assert_eq!(
        good(run(dir, &inspect, &[]).await),
        json!({"toolbox":{"generation":7,"sources":[]}})
    );
    assert_eq!(std::fs::read(dir.join("registry.sqlite")).unwrap(), before);
    assert!(!dir.join("registry.sqlite.owner.lock").exists());
}

#[tokio::test]
async fn standalone_precedence_and_invalid_options_need_no_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join("spec.json"),
        json!({"paths":{"/a":{"get":{}},"/b":{"get":{}}}}).to_string(),
    )
    .unwrap();
    std::fs::write(dir.join("provider.toml"),"spec = 'spec.json'\nbase_url = 'https://config.example.com'\nprefix = 'config'\ninclude = ['/a']\n").unwrap();
    let env = [
        ("X402_MCP_GENERIC_PREFIX", "environment"),
        ("X402_MCP_GENERIC_BASE_URL", "https://env.example.com"),
    ];
    assert_eq!(
        good(
            run(
                dir,
                &["catalog", "tools", "--provider", "provider.toml"],
                &env
            )
            .await
        )[0]["name"],
        "environment_root"
    );
    std::fs::write(
        dir.join("env"),
        "X402_MCP_GENERIC_PREFIX=overlay\nX402_MCP_GENERIC_BASE_URL=https://overlay.example.com\n",
    )
    .unwrap();
    assert_eq!(
        good(
            run(
                dir,
                &[
                    "catalog",
                    "tools",
                    "--provider",
                    "provider.toml",
                    "--env-file",
                    "env"
                ],
                &env
            )
            .await
        )[0]["name"],
        "overlay_root"
    );
    let routed = good(
        run(
            dir,
            &[
                "catalog",
                "route",
                "--provider",
                "provider.toml",
                "--env-file",
                "env",
                "--prefix",
                "cli",
                "--base-url",
                "https://cli.example.com",
                "cli_root",
            ],
            &env,
        )
        .await,
    );
    assert_eq!(routed["url"], "https://cli.example.com/a");
    let cleared = good(
        run(
            dir,
            &[
                "catalog",
                "tools",
                "--provider",
                "provider.toml",
                "--include",
                "",
            ],
            &[],
        )
        .await,
    );
    assert_eq!(cleared.as_array().unwrap().len(), 2);
    for invalid in ["0", "NaN", "inf", "-1"] {
        bad(run(
            dir,
            &[
                "catalog",
                "tools",
                "--provider",
                "provider.toml",
                "--read-timeout-seconds",
                invalid,
            ],
            &[],
        )
        .await);
    }
}

#[tokio::test]
async fn wallet_recovery_argument_errors_are_legible_without_submission_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    for (command, flag) in [
        ("reconcile", "--operation-id"),
        ("recover-expired", "--operation-id"),
    ] {
        assert!(
            bad(run(
                tmp.path(),
                &["wallet", command, "--config", "missing.toml"],
                &[]
            )
            .await)
            .contains(flag)
        );
        let error = bad(run(
            tmp.path(),
            &[
                "wallet",
                command,
                "--config",
                "missing.toml",
                flag,
                "00000000-0000-0000-0000-000000000000",
            ],
            &[],
        )
        .await);
        assert!(!error.contains("submission token"));
    }
}

#[tokio::test]
async fn executable_bind_failure_rolls_back_prior_ports_and_rejects_meta_overrides() {
    let one = ports::non_ephemeral_address().await;
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let two = occupied.local_addr().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join("spec.json"),
        json!({"paths":{"/hello":{"get":{}}}}).to_string(),
    )
    .unwrap();
    let mut config="version = 1\n[sources.test]\nspec = 'spec.json'\nbase_url = 'https://example.com'\n[wallets.shared]\nmode = 'static'\nprivate_key_env = 'KEY'\n".to_owned();
    for (id, address) in [("one", one), ("two", two)] {
        config += &format!(
            "[servers.{id}]\nlisten = '{address}'\nsources = ['test']\nwallet = 'shared'\nbearer_token_env = 'TOKEN'\n"
        );
    }
    std::fs::write(dir.join("servers.toml"), config).unwrap();
    assert!(
        bad(run(
            dir,
            &["serve", "--config", "servers.toml", "--transport", "stdio"],
            &[]
        )
        .await)
        .contains("cannot be combined")
    );
    let key = format!("{:064x}", 1);
    let error = bad(run(
        dir,
        &["serve", "--config", "servers.toml"],
        &[("KEY", &key), ("TOKEN", "test-token")],
    )
    .await);
    assert!(error.contains("cannot bind"));
    assert!(!error.contains("MCP listening"));
    ports::assert_released(one).await;
}

#[tokio::test]
async fn qualification_restriction_requires_serving_meta_config() {
    let tmp = tempfile::tempdir().unwrap();
    let flag = "--qualification-no-new-funding";
    assert!(bad(run(tmp.path(), &["serve", flag], &[]).await).contains("--config"));
    for command in [
        ["config", "check"],
        ["config", "show"],
        ["catalog", "tools"],
        ["catalog", "tags"],
    ] {
        let error = bad(run(
            tmp.path(),
            &[command[0], command[1], "--config", "missing.toml", flag],
            &[],
        )
        .await);
        assert!(error.contains("unexpected argument"), "{error}");
    }
}

#[tokio::test]
async fn unsigned_qualification_cannot_use_stdio_or_dotenv_or_inspection_modes() {
    let tmp = tempfile::tempdir().unwrap();
    let unsigned = "--qualification-unsigned";
    assert!(
        bad(run(tmp.path(), &["serve", unsigned], &[]).await)
            .contains("--qualification-parent-stdin")
    );
    for command in [
        ["catalog", "tools"],
        ["config", "show"],
        ["config", "check"],
    ] {
        let error = bad(run(
            tmp.path(),
            &[command[0], command[1], "--config", "missing.toml", unsigned],
            &[],
        )
        .await);
        assert!(error.contains("unexpected argument"), "{error}");
    }
    let error = bad(run(
        tmp.path(),
        &[
            "serve",
            "--config",
            "missing.toml",
            unsigned,
            "--qualification-parent-stdin",
            "--env-file",
            "must-not-be-read",
        ],
        &[],
    )
    .await);
    assert!(error.contains("cannot be used with"), "{error}");
}

#[tokio::test]
async fn bootstrap_is_catalog_free_requires_policy_and_resumes_completed_pairs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config = BOOTSTRAP_CONFIG;
    std::fs::write(dir.join("deployment.toml"), config).unwrap();
    let args = ["wallet", "bootstrap", "--config", "deployment.toml"];
    let error = bad(run(dir, &args, &[]).await);
    assert!(error.contains("auto_fund=true"), "{error}");
    assert!(!dir.join("state").exists());
    assert!(bad(run(dir, &["wallet", "bootstrap"], &[]).await).contains("--config"));
    // A new, unfunded test-only treasury: explicit birthday prevents network I/O.
    let output = run(
        dir,
        &[
            "wallet",
            "init",
            "--config",
            "deployment.toml",
            "--birthday",
            "2000000",
        ],
        &[],
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let state = dir.join("state");
    let id = x402_treazury::rotation::store::status(
        &state,
        x402_treazury::rotation::store::ExpectedIdentity::Unbound,
    )
    .unwrap()
    .treasury_id;
    let mut store = Store::open(&state, &state.join("wallet.key"), &id).unwrap();
    crate::capacity_fixture::declare_and_allocate!(
        store,
        "web",
        crate::capacity_fixture::two_reserves("2"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )
    .unwrap();
    let jobs = store.funding_jobs().unwrap();
    let recovery_job = &jobs[0];
    let projection_only = &jobs[1];
    store.close_unprepared_funding(&recovery_job.id).unwrap();
    store
        .record_funding_observation_health(
            &projection_only.id,
            &projection_only.operation_id,
            0,
            1,
            Some("quote_refresh_exhausted; no preparation started"),
        )
        .unwrap();
    drop(store);
    // Recovery works with auto_fund=false and unavailable catalog/RPC URLs;
    // A saved unprepared closure can be assessed without network access or a
    // listener token. A display phase alone does not make another job due.
    // Paused funding cannot authorize a replacement operation.
    let report = good(
        run(
            dir,
            &["wallet", "recover", "--config", "deployment.toml"],
            &[],
        )
        .await,
    );
    assert_eq!(report["recovery"][0]["outcome"]["status"], "waiting");
    assert_eq!(
        report["recovery"][0]["outcome"]["reason"],
        "funding_disabled"
    );
    let mut store = Store::open(&state, &state.join("wallet.key"), &id).unwrap();
    assert!(store.status().unwrap().treasury_operations.is_empty());
    let facts = store
        .funding_facts(&recovery_job.id, &recovery_job.operation_id)
        .unwrap();
    assert!(facts.archived && facts.source_closed);
    assert!(!facts.preparation_accepted && !facts.source_pending);
    assert_eq!(report["recovery"].as_array().unwrap().len(), 1);
    assert!(
        !store
            .funding_facts(&projection_only.id, &projection_only.operation_id)
            .unwrap()
            .archived
    );
    assert!(facts.source_submission.is_none());
    assert!(!facts.initial_credit_recorded);
    assert!(!store.status().unwrap().outgoing_pending);
    assert_eq!(
        store
            .funding_job(&recovery_job.id)
            .unwrap()
            .unwrap()
            .operation_id,
        recovery_job.operation_id
    );
    for job in store.funding_jobs().unwrap() {
        // Synthetic confirmed credit, never a real transfer or live RPC.
        rpc_evidence::credit(&mut store, &job.wallet_id, "2123456", 13).unwrap();
    }
    let jobs = store.status().unwrap().funding_jobs.len();
    drop(store);
    // Both command policies retain catalog-free completion. With bootstrap
    // enabled, uncredited participants and ordinary nonparticipants are excluded
    // from this explicit setup command, although serving funds the latter.
    for bootstrap_policy in [false, true] {
        let mut enabled = config.replace("auto_fund=false", "auto_fund=true");
        let existing_job = if bootstrap_policy {
            enabled.push_str(
                r#"
[wallet_bootstrap]
bootstrap_group="web"
deferred_groups=["participant"]
[wallets.participant]
mode="zcash_rotation"
max_api_payment_usdc="0.50"
[wallets.nonparticipant]
mode="zcash_rotation"
max_api_payment_usdc="0.25"
"#,
            );
            let mut store = Store::open(&state, &state.join("wallet.key"), &id).unwrap();
            let pool = store
                .ensure_capacity_group(
                    "participant",
                    &crate::capacity_fixture::two_reserves("4"),
                    Some(alloy_primitives::U256::from(1_000_000u64)),
                    0,
                )
                .unwrap();
            let job = store
                .allocate_capacity_kind(
                    &pool,
                    x402_treazury::rotation::store::AllocationKind::Large,
                    true,
                )
                .unwrap()
                .unwrap();
            let job = store.funding_job(&job).unwrap().unwrap();
            assert!(
                store
                    .funding_facts(&job.id, &job.operation_id)
                    .unwrap()
                    .new_funding_allowed
            );
            Some(job)
        } else {
            None
        };
        std::fs::write(dir.join("deployment.toml"), enabled).unwrap();
        for json_output in [false, true] {
            let mut args = args.to_vec();
            if json_output {
                args.push("--json");
            }
            let output = run(dir, &args, &[("BASE", "https://127.0.0.1:1")]).await;
            if json_output {
                let summary = good(output);
                assert_eq!(summary["captured_completed_groups"], json!(["web"]));
                assert_eq!(
                    summary["balance_estimates"],
                    json!([
                        {"wallet_name":"web", "wallet_type":"large", "balance_estimate_usdc":"2.123456"},
                        {"wallet_name":"web", "wallet_type":"small", "balance_estimate_usdc":"2.123456"}
                    ])
                );
            } else {
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let text = String::from_utf8(output.stdout).unwrap();
                assert_eq!(
                    text,
                    "Wallet bootstrap completed.\n\nAdvisory wallet balance estimates (USDC):\n  web (large): 2.123456 USDC\n  web (small): 2.123456 USDC\n"
                );
            }
            // Closed ownership is immediately available and no new jobs were queued.
            let store = Store::open(&state, &state.join("wallet.key"), &id).unwrap();
            let saved = store.status().unwrap();
            assert_eq!(
                saved.funding_jobs.len(),
                jobs + usize::from(existing_job.is_some())
            );
            if let Some(job) = &existing_job {
                let current = store.funding_job(&job.id).unwrap().unwrap();
                assert_eq!(current.operation_id, job.operation_id);
                assert_eq!(current.wallet_id, job.wallet_id);
                assert!(
                    !store
                        .funding_facts(&job.id, &job.operation_id)
                        .unwrap()
                        .new_funding_allowed
                );
            }
            assert_eq!(
                saved
                    .pools
                    .iter()
                    .map(|pool| pool.name.as_str())
                    .collect::<Vec<_>>(),
                if existing_job.is_some() {
                    vec!["participant", "web"]
                } else {
                    vec!["web"]
                }
            );
            let db = rusqlite::Connection::open_with_flags(
                state.join("state.sqlite"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM bootstrap_demand", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }
    std::fs::write(
        dir.join("deployment.toml"),
        config.replace("auto_fund=false", "auto_fund=true"),
    )
    .unwrap();
    let serving = ["serve", "--config", "deployment.toml"];
    // Serving validates auth before bootstrap, then recognizes the funded
    // identity before trying the deliberately missing catalog. No listener starts.
    let error = bad(run(dir, &serving, &[("BASE", "https://127.0.0.1:1")]).await);
    assert!(error.contains("UNSET_LISTENER_TOKEN"), "{error}");
    assert!(!error.contains("bootstrap already complete"));
    let env = [
        ("BASE", "https://127.0.0.1:1"),
        ("UNSET_LISTENER_TOKEN", "fixture-token"),
    ];
    let error = bad(run(dir, &serving, &env).await);
    assert!(error.contains("catalog local_read failed"), "{error}");
    std::fs::write(dir.join("deployment.toml"), config).unwrap();
    let error = bad(run(dir, &serving, &env).await);
    assert!(error.contains("catalog local_read failed"), "{error}");
    let store = Store::open(&state, &state.join("wallet.key"), &id).unwrap();
    assert_eq!(store.status().unwrap().funding_jobs.len(), jobs + 1);
}

#[tokio::test]
async fn payment_and_wallet_funding_help_use_explicit_usdc_names() {
    let dir = tempfile::tempdir().unwrap();
    for (args, current, obsolete) in [(
        vec!["serve", "--help"],
        "--max-api-payment-usdc",
        "--max-price-usd",
    )] {
        let output = run(dir.path(), &args, &[]).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(help.contains(current), "{help}");
        assert!(!help.contains(obsolete), "{help}");
    }
}

#[tokio::test]
async fn source_maintenance_has_explicit_operator_commands() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("maintenance.toml"), "version=1\n[wallets.payer]\nmode='static'\nprivate_key_env='UNREAD_KEY'\n[servers.research]\nlisten='127.0.0.1:0'\nauth=false\nwallet='payer'\nprovider_management_remote=true\n").unwrap();
    for command in ["refresh", "remove"] {
        let output = run(dir.path(), &["sources", command, "--help"], &[]).await;
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap();
        for option in ["--config", "--server", "--source"] {
            assert!(help.contains(option), "{help}");
        }
        assert!(!help.contains("--source-id"), "{help}");
        assert_eq!(help.contains("--all"), command == "remove", "{help}");
        let base = [
            "sources",
            command,
            "--config",
            "maintenance.toml",
            "--server",
            "research",
        ];
        let missing = bad(run(dir.path(), &base, &[]).await);
        assert!(missing.contains("required"), "{missing}");
        assert!(missing.contains("--source"), "{missing}");
        let mut selected = base.to_vec();
        selected.extend(["--source", "saved-name"]);
        // Valid selectors reach registry configuration without loading credentials.
        let selected_error = bad(run(dir.path(), &selected, &[]).await);
        assert!(
            selected_error.contains("persistent registry not configured"),
            "{selected_error}"
        );
        if command == "remove" {
            let mut all = base.to_vec();
            all.push("--all");
            let all_error = bad(run(dir.path(), &all, &[]).await);
            assert!(
                all_error.contains("persistent registry not configured"),
                "{all_error}"
            );
            selected.push("--all");
            let conflict = bad(run(dir.path(), &selected, &[]).await);
            assert!(conflict.contains("cannot be used with"), "{conflict}");
        }
    }
}

#[tokio::test]
async fn rejected_selector_cli_hides_arbitrary_values() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spec.json"),
        r#"{"paths":{"/read":{"get":{}}}}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("provider.toml"), "spec='spec.json'\nprefix='api'\nbase_url='https://offline.invalid'\ninclude_tools=['https://offline.invalid/PRIVATE_SELECTOR']\n").unwrap();
    let error = bad(run(
        dir.path(),
        &["catalog", "tools", "--provider", "provider.toml"],
        &[],
    )
    .await);
    assert!(!error.contains("PRIVATE_SELECTOR"));
    assert!(error.contains("include_tools[0]"), "{error}");
}

#[tokio::test]
async fn provider_only_catalogs_reject_builtin_tool_names() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spec.json"),
        r#"{"paths":{"/swap_status":{"get":{}}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='spec.json'\nprefix='x402_treazury'\nbase_url='https://offline.invalid'\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("deployment.toml"),
        "version=1\n[sources.api]\nextends='provider.toml'\n[wallets.payer]\nmode='static'\nprivate_key_env='ABSENT_KEY'\nmax_api_payment_usdc='1'\n[servers.web]\nlisten='127.0.0.1:0'\nauth=false\nwallet='payer'\nsources=['api']\n",
    )
    .unwrap();
    for flag in ["--provider", "--config"] {
        let file = if flag == "--provider" {
            "provider.toml"
        } else {
            "deployment.toml"
        };
        let error = bad(run(dir.path(), &["catalog", "tools", flag, file], &[]).await);
        assert!(error.contains("reserved"), "{error}");
    }
}

#[tokio::test]
async fn standalone_tags_count_unsupported_operations_without_certifying_tools() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spec.json"),
        json!({"openapi":"3.1.0","paths":{
            "/read":{"get":{"tags":["read"]}},
            "/cookie":{"get":{"tags":["unsupported"],"parameters":[
                {"name":"session","in":"cookie","schema":{"type":"string"}}
            ]}}
        }})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='spec.json'\nprefix='api'\n",
    )
    .unwrap();
    assert_eq!(
        good(
            run(
                dir.path(),
                &["catalog", "tags", "--provider", "provider.toml"],
                &[]
            )
            .await
        ),
        json!({"read":1,"unsupported":1})
    );
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='spec.json'\nprefix='api'\nbase_url='https://offline.invalid'\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("deployment.toml"),
        "version=1\n[sources.api]\nextends='provider.toml'\n[wallets.payer]\nmode='static'\nprivate_key_env='ABSENT_KEY'\nmax_api_payment_usdc='1'\n[servers.web]\nlisten='127.0.0.1:0'\nauth=false\nwallet='payer'\nsources=['api']\n",
    )
    .unwrap();
    for args in [
        ["catalog", "tools", "--provider", "provider.toml"],
        ["catalog", "tags", "--config", "deployment.toml"],
    ] {
        let error = bad(run(dir.path(), &args, &[]).await);
        assert!(
            error.contains("Catalog omits 1 unsupported API operations"),
            "{error}"
        );
        assert!(error.contains("GET /cookie"), "{error}");
    }
}

#[tokio::test]
async fn standalone_modes_preserve_inspection_without_unsolicited_endpoint_io() {
    async fn run_trusted(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let trust = dir.join("fixture-network.toml");
        std::fs::write(
            &trust,
            format!(
                "[network]\ntrusted_ca_files=[{:?}]\n",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/ca.pem")
            ),
        )
        .unwrap();
        let mut args = args.to_vec();
        args.extend(["--network-config", trust.to_str().unwrap()]);
        run(dir, &args, env).await
    }
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        assert_eq!(request.method(), "GET");
        assert!(request.headers().get("payment-signature").is_none());
        assert!(request.headers().get("x-payment").is_none());
        calls.fetch_add(1, Ordering::SeqCst);
        async { "unsigned" }
    });
    let listener = tls::listener().await;
    let base = format!("https://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spec.json"),
        r#"{"paths":{"/read":{"get":{"tags":["read"]}}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='spec.json'\nprefix='api'\n",
    )
    .unwrap();
    let tags = run_trusted(
        dir.path(),
        &["catalog", "tags", "--provider", "provider.toml"],
        &[],
    )
    .await;
    assert_eq!(good(tags), json!({"read":1}));
    let error = bad(run_trusted(
        dir.path(),
        &["catalog", "tools", "--provider", "provider.toml"],
        &[],
    )
    .await);
    assert!(error.contains("base_url is required"), "{error}");
    std::fs::write(
        dir.path().join("provider.toml"),
        format!("spec='spec.json'\nprefix='api'\nbase_url='{base}'\n"),
    )
    .unwrap();
    let tools = good(
        run_trusted(
            dir.path(),
            &["catalog", "tools", "--provider", "provider.toml"],
            &[],
        )
        .await,
    );
    assert_eq!(tools.as_array().unwrap().len(), 1);
    assert_eq!(tools[0]["name"], "api_read");
    assert_eq!(
        tools[0]["input_schema"],
        json!({"type":"object","properties":{}})
    );
    let checked = run_trusted(
        dir.path(),
        &["config", "check", "--provider", "provider.toml"],
        &[],
    )
    .await;
    assert!(checked.status.success());
    assert_eq!(checked.stdout, b"1 tools validated\n");
    let routed = good(
        run_trusted(
            dir.path(),
            &[
                "catalog",
                "route",
                "--provider",
                "provider.toml",
                "api_read",
            ],
            &[],
        )
        .await,
    );
    assert_eq!(
        routed,
        json!({"method":"GET","url":format!("{base}/read"),"query":{},"body":null})
    );
    let unknown = bad(run_trusted(
        dir.path(),
        &[
            "catalog",
            "route",
            "--provider",
            "provider.toml",
            "missing",
            "--args",
            "invalid",
        ],
        &[],
    )
    .await);
    assert!(unknown.contains("unknown tool"), "{unknown}");
    let invalid = bad(run_trusted(
        dir.path(),
        &[
            "serve",
            "--provider",
            "provider.toml",
            "--max-api-payment-usdc",
            "invalid",
        ],
        &[],
    )
    .await);
    assert!(
        invalid.contains("price must be a nonnegative decimal"),
        "{invalid}"
    );
    let missing =
        bad(run_trusted(dir.path(), &["serve", "--provider", "provider.toml"], &[]).await);
    assert!(missing.contains("EVM_PRIVATE_KEY required"), "{missing}");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    good(
        run_trusted(
            dir.path(),
            &["catalog", "tools", "--provider", "provider.toml"],
            &[],
        )
        .await,
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let key = "0000000000000000000000000000000000000000000000000000000000000001";
    let auth = bad(run_trusted(
        dir.path(),
        &[
            "serve",
            "--provider",
            "provider.toml",
            "--transport",
            "http",
        ],
        &[("EVM_PRIVATE_KEY", key)],
    )
    .await);
    assert!(auth.contains("HTTP transport requires"), "{auth}");
    assert_eq!(
        count.load(Ordering::SeqCst),
        0,
        "valid payer setup and rejected HTTP auth never authorize unsolicited API requests"
    );
    server.abort();
}

#[tokio::test]
async fn recommendation_inspection_is_explicit_typed_and_never_widens_ordinary_filters() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join("api.json"),
        json!({"paths":{"/read":{"get":{}},"/other":{"get":{}},"/hidden":{"get":{}}}}).to_string(),
    )
    .unwrap();
    let provider = "spec='api.json'\nbase_url='https://offline.invalid'\nprefix='api'\nrecommended_tools=['api_read']\nuse_recommended_tools=true\nexclude_tools=['api_hidden']\n";
    std::fs::write(dir.join("provider.toml"), provider).unwrap();
    let selected = good(
        run(
            dir,
            &["catalog", "tools", "--provider", "provider.toml"],
            &[],
        )
        .await,
    );
    assert_eq!(selected.as_array().unwrap().len(), 1);
    assert_eq!(selected[0]["name"], "api_read");
    assert_eq!(selected[0]["recommended"], true);
    let all = good(
        run(
            dir,
            &[
                "catalog",
                "tools",
                "--provider",
                "provider.toml",
                "--all-tools",
            ],
            &[],
        )
        .await,
    );
    assert_eq!(all.as_array().unwrap().len(), 2);
    assert!(
        all.as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "api_other" && t["recommended"] == false)
    );
    let conflict = bad(run(
        dir,
        &[
            "catalog",
            "tools",
            "--provider",
            "provider.toml",
            "--all-tools",
            "--discover-pricing",
        ],
        &[],
    )
    .await);
    assert!(conflict.contains("unexpected argument '--discover-pricing'"));
    std::fs::write(dir.join("deployment.toml"), "version=1\n[sources.api]\nextends='provider.toml'\n[wallets.w]\nmode='static'\nprivate_key_env='UNREAD_KEY'\n[servers.main]\nlisten='127.0.0.1:0'\nbearer_token_env='UNREAD_TOKEN'\nwallet='w'\nsources=['api']\nexclude_tools=['api_other']").unwrap();
    let all = good(
        run(
            dir,
            &[
                "catalog",
                "tools",
                "--config",
                "deployment.toml",
                "--all-tools",
            ],
            &[],
        )
        .await,
    );
    assert_eq!(all[0]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(all[0]["tools"][0]["name"], "api_read");
    // Offline config inspection reports empty advice without trying the spec;
    // catalog inspection diagnoses it, and all-tools can inspect the inventory.
    std::fs::write(
        dir.join("provider.toml"),
        provider.replace("['api_read']", "[]"),
    )
    .unwrap();
    let shown = good(run(dir, &["config", "show", "--provider", "provider.toml"], &[]).await);
    assert_eq!(shown["settings"]["use_recommended_tools"], true);
    assert_eq!(shown["settings"]["recommended_tools"], json!([]));
    assert!(
        bad(run(
            dir,
            &["catalog", "tools", "--provider", "provider.toml"],
            &[]
        )
        .await)
        .contains("no tools matched recommended_tools")
    );
    assert_eq!(
        good(
            run(
                dir,
                &[
                    "catalog",
                    "tools",
                    "--provider",
                    "provider.toml",
                    "--all-tools"
                ],
                &[]
            )
            .await
        )
        .as_array()
        .unwrap()
        .len(),
        2
    );
    // Bypass is applied only to typed configuration, never to raw TOML values.
    std::fs::write(
        dir.join("provider.toml"),
        provider.replace(
            "use_recommended_tools=true",
            "use_recommended_tools='malformed'",
        ),
    )
    .unwrap();
    assert!(
        bad(run(
            dir,
            &[
                "catalog",
                "tools",
                "--provider",
                "provider.toml",
                "--all-tools"
            ],
            &[]
        )
        .await)
        .contains("boolean")
    );
    std::fs::write(
        dir.join("provider.toml"),
        provider
            .replace("api_read", "stale_name")
            .replace("use_recommended_tools=true", "use_recommended_tools=false"),
    )
    .unwrap();
    let unused = run(
        dir,
        &["catalog", "tools", "--provider", "provider.toml"],
        &[("NO_COLOR", "1")],
    )
    .await;
    let stderr = String::from_utf8_lossy(&unused.stderr);
    assert!(
        stderr.lines().any(|line| {
            line.contains("INFO")
                && !line.contains("WARN")
                && line.contains("selector=\"stale_name\"")
                && line.contains("setting=\"recommended_tools\"")
                && line.contains("advisory=true")
        }),
        "{stderr}"
    );
    assert_eq!(good(unused).as_array().unwrap().len(), 2);
}

fn network_override_fixture(dir: &Path, network: &str) {
    std::fs::write(
        dir.join("deployment.toml"),
        format!(
            r#"version=1
[treasury]
state_dir='state'
[wallets.shared]
mode='static'
private_key_env='UNREAD_KEY'
[sources.api]
spec='https://catalog.invalid/spec'
base_url='https://api.example.com'
[servers.research]
listen='127.0.0.1:0'
bearer_token_env='UNREAD_TOKEN'
wallet='shared'
sources=['api']
{network}
"#
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn deployment_network_override_replaces_policy_without_inspection_io() {
    let dir = tempfile::tempdir().unwrap();
    network_override_fixture(
        dir.path(),
        "[network]\nmode='tor'\nsocks_endpoint='127.0.0.1:1'\nisolation_namespace='embedded'\nread_timeout_seconds=19\ntor_isolation_retries=7\n",
    );
    std::fs::write(
        dir.path().join("network.toml"),
        "[network]\nmode='direct'\n",
    )
    .unwrap();
    let args = [
        "config",
        "show",
        "--config",
        "deployment.toml",
        "--network-config",
        "network.toml",
    ];
    let shown = good(run(dir.path(), &args, &[]).await);
    assert_eq!(shown["network"]["mode"], "direct");
    assert_eq!(shown["network"]["socks_endpoint"], Value::Null);
    assert_eq!(shown["network"]["isolation_namespace"], "x402_treazury");
    assert_eq!(shown["network"]["read_timeout_seconds"], 60);
    assert_eq!(shown["network"]["connect_timeout_seconds"], 15);
    assert_eq!(shown["network"]["tor_isolation_retries"], 2);
    let original = good(
        run(
            dir.path(),
            &["config", "show", "--config", "deployment.toml"],
            &[],
        )
        .await,
    );
    assert_eq!(original["network"]["isolation_namespace"], "embedded");
    assert_eq!(original["network"]["read_timeout_seconds"], 19);
    assert_eq!(original["network"]["tor_isolation_retries"], 7);
    // Replacement precedes semantic validation of the embedded policy.
    network_override_fixture(dir.path(), "[network]\nmode='tor'\n");
    assert_eq!(
        good(run(dir.path(), &args, &[]).await)["network"]["mode"],
        "direct"
    );
    assert!(
        bad(run(
            dir.path(),
            &["config", "show", "--config", "deployment.toml"],
            &[]
        )
        .await)
        .contains("socks_endpoint is required")
    );
    // A partial external Tor policy uses its own defaults, too.
    std::fs::write(
        dir.path().join("network.toml"),
        "[network]\nmode='tor'\nsocks_endpoint='127.0.0.1:2'\n",
    )
    .unwrap();
    let shown = good(run(dir.path(), &args, &[]).await);
    assert_eq!(shown["network"]["mode"], "tor");
    assert_eq!(shown["network"]["connect_timeout_seconds"], 120);
    assert_eq!(shown["network"]["tor_isolation_retries"], 2);
    assert_eq!(shown["network"]["read_timeout_seconds"], 60);
    assert!(!dir.path().join("state").exists());
}

#[tokio::test]
async fn catalog_warm_reports_discarded_optional_overrides_and_exits_successfully() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("state")).unwrap();
    std::fs::write(
        dir.path().join("catalog.json"),
        r#"{"paths":{"/read":{"get":{}}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("deployment.toml"),
        r#"
version = 1
[treasury]
state_dir = "state"
[wallets.w]
mode = "static"
private_key_env = "UNUSED"
[sources.optional]
spec = "catalog.json"
base_url = "https://example.com"
allow_catalog_failure = true
[sources.optional.overrides.optional_read.params]
removed_parameter = "A parameter from an older catalog."
[sources.healthy]
spec = "catalog.json"
base_url = "https://example.com"
[servers.one]
listen = "127.0.0.1:0"
auth = false
wallet = "w"
sources = ["optional", "healthy"]
"#,
    )
    .unwrap();
    let output = run(
        dir.path(),
        &["catalog", "warm", "--config", "deployment.toml"],
        &[("RUST_LOG", "warn"), ("NO_COLOR", "1")],
    )
    .await;
    let logs = String::from_utf8_lossy(&output.stderr);
    let warnings: Vec<_> = logs.lines().filter(|line| line.contains("WARN")).collect();
    assert_eq!(warnings.len(), 1, "{logs}");
    for field in [
        "category=\"catalog_warm_source\"",
        "source=\"optional\"",
        "discarded_overrides=1",
        "optional_read",
        "removed_parameter",
    ] {
        assert!(warnings[0].contains(field), "{logs}");
    }
    assert!(!logs.lines().any(|line| line.contains("ERROR")), "{logs}");
    let summary = good(output);
    assert_eq!(summary["outcome"], "degraded");
    assert_eq!(summary["sources"][0]["source"], "healthy");
    assert_eq!(summary["sources"][0]["status"], "ready");
    assert!(summary["sources"][0].get("override_issues").is_none());
    let optional = &summary["sources"][1];
    assert_eq!(optional["source"], "optional");
    assert_eq!(optional["status"], "partial");
    assert_eq!(optional["catalog_cache"], "local_file");
    assert!(optional.get("failure").is_none());
    assert_eq!(
        optional["override_issues"],
        json!([{"tool":"optional_read", "field":"params", "target":"removed_parameter", "problem":"missing", "selected":null}])
    );
    let diagnostic = bad(run(
        dir.path(),
        &["config", "check", "--config", "deployment.toml"],
        &[],
    )
    .await);
    assert!(diagnostic.contains("removed_parameter"), "{diagnostic}");
}

#[tokio::test]
async fn catalog_warm_all_remote_sources_unavailable_returns_degraded_json() {
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex, atomic::Ordering},
    };
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = requests.clone();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        observed.lock().unwrap().push(uri.path().to_owned());
        async {
            (
                axum::http::StatusCode::BAD_GATEWAY,
                "PRIVATE_UPSTREAM_RESPONSE_SENTINEL",
            )
        }
    });
    let (address, server) = tls::serve(app).await;
    let proxy = socks::Socks::start(
        BTreeMap::from([("spec.example.com".into(), address)]),
        socks::Fault::None,
    )
    .await;
    // Keeping the configured MCP address occupied makes any listener startup fail.
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::write(
        dir.path().join("deployment.toml"),
        format!(
            r#"version=1
[treasury]
state_dir='state'
key_file='UNREAD_KEY_FILE'
[wallets.shared]
mode='static'
private_key_env='UNREAD_KEY'
[sources.zeta]
spec='https://spec.example.com/zeta'
base_url='https://api.example.com'
[sources.alpha]
spec='https://spec.example.com/alpha'
base_url='https://api.example.com'
[servers.research]
listen='{}'
bearer_token_env='UNREAD_TOKEN'
wallet='shared'
sources=['zeta','alpha']
[network]
mode='tor'
tor_isolation_retries=0
socks_endpoint='{}'
trusted_ca_files=[{:?}]
"#,
            occupied.local_addr().unwrap(),
            proxy.address,
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/ca.pem"),
        ),
    )
    .unwrap();
    // Missing wallet/token secrets and treasury files must not prevent unsigned warming.
    let output = run(
        dir.path(),
        &["catalog", "warm", "--config", "deployment.toml"],
        &[("NO_COLOR", "1")],
    )
    .await;
    server.abort();
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    let summary = good(output); // Parsing the entire stdout also rejects extra wire output.
    assert_eq!(summary["outcome"], "degraded");
    assert_eq!(summary["direct"], false);
    let sources = summary["sources"].as_array().unwrap();
    assert_eq!(
        sources
            .iter()
            .map(|s| s["source"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["alpha", "zeta"]
    );
    for source in sources {
        assert_eq!(source["status"], "unavailable");
        assert_eq!(source["failure"]["stage"], "headers");
        assert_eq!(source["failure"]["reason"], "http_status");
        assert_eq!(source["failure"]["http_status"], 502);
        assert!(source.get("catalog_cache").is_none());
    }
    let mut paths = requests.lock().unwrap().clone();
    paths.sort();
    assert_eq!(paths, ["/alpha", "/zeta"]);
    // Independent catalog requests may share the origin's pooled connection.
    assert!(proxy.accepted.load(Ordering::SeqCst) > 0);
    let events: Vec<_> = stderr
        .lines()
        .filter(|line| line.contains("category=\"catalog_warm_source\""))
        .collect();
    assert_eq!(events.len(), 2, "{stderr}");
    for (index, event) in events.iter().enumerate() {
        for field in [
            "WARN",
            "status=\"unavailable\"",
            "reason=\"http_status\"",
            "http_status=502",
            "total=2",
        ] {
            assert!(event.contains(field), "{stderr}");
        }
        assert!(
            event.contains(&format!("completed={}", index + 1)),
            "{stderr}"
        );
    }
    assert!(!stderr.contains("ERROR"), "{stderr}");
    for forbidden in [
        "PRIVATE_UPSTREAM_RESPONSE_SENTINEL",
        "stack backtrace",
        "panicked at",
    ] {
        assert!(!stderr.contains(forbidden), "{stderr}");
        assert!(!summary.to_string().contains(forbidden));
    }
    assert!(!dir.path().join("UNREAD_KEY_FILE").exists());
    // The only permitted treasury-directory output is the unsigned HTTP cache.
    for entry in std::fs::read_dir(&state).unwrap() {
        assert_eq!(entry.unwrap().file_name(), "http-cache");
    }
}

#[tokio::test]
async fn bootstrap_warming_opens_only_fixed_bootstrap_authority() {
    for explicit in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let owner = x402_treazury::treasury::Treasury::create(
            state.clone(),
            key.clone(),
            2_000_000,
            Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into())),
        ).await.unwrap();
        let id = owner.status().await.unwrap().treasury_id;
        owner.close().await.unwrap();
        std::fs::write(
            dir.path().join("spec.json"),
            r#"{"paths":{"/read":{"get":{}}}}"#,
        )
        .unwrap();
        let relay_wallet = if explicit { "wallet='participant'" } else { "" };
        std::fs::write(
            dir.path().join("deployment.toml"),
            format!(
                r#"
version=1
[treasury]
state_dir='state'
key_file='key'
indexer_url='https://127.0.0.1:1'
[funding]
base_rpc_url_env='BASE'
base_rpc_fallback_url_envs=[]
[wallets.bootstrap]
mode='zcash_rotation'
max_api_payment_usdc='1'
[wallets.participant]
mode='zcash_rotation'
max_api_payment_usdc='1'
[wallet_bootstrap]
bootstrap_group='bootstrap'
deferred_groups=['participant']
[sources.api]
spec='spec.json'
base_url='https://api.example.com'
[servers.api]
listen='127.0.0.1:0'
wallet='participant'
bearer_token_env='UNUSED_WARM_TOKEN'
sources=['api']
[relay_fallback]
{relay_wallet}
[relay_fallback.relays]
GET=[{provider:?}]
"#,
                provider = concat!(env!("CARGO_MANIFEST_DIR"), "/providers/curl/provider.toml")
            ),
        )
        .unwrap();
        let output = run(
            dir.path(),
            &["catalog", "warm", "--config", "deployment.toml"],
            &[("BASE", "https://127.0.0.1:1")],
        )
        .await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let store = Store::open(&state, &key, &id).unwrap();
        let status = store.status().unwrap();
        let groups: Vec<_> = status.pools.iter().map(|pool| pool.name.as_str()).collect();
        assert_eq!(groups, vec!["bootstrap"]);
        assert!(store.funding_jobs().unwrap().is_empty());
    }
}

#[tokio::test]
async fn network_override_replaces_relay_at_its_declaration_without_inspection_io() {
    let dir = tempfile::tempdir().unwrap();
    network_override_fixture(
        dir.path(),
        "[relay_fallback]\nwallet='shared'\nsources=['api']\nsource_discovery=false\n[relay_fallback.relays]\nGET=['embedded-missing.toml','embedded-second.toml']\nHEAD=['embedded-head.toml']\n",
    );
    let external = dir.path().join("network");
    std::fs::create_dir(&external).unwrap();
    std::fs::write(
        external.join("tor.toml"),
        "[network]\nmode='tor'\nsocks_endpoint='127.0.0.1:1'\n[relay_fallback]\n[relay_fallback.relays]\nGET=['external-missing.toml','external-second.toml']\nPOST=['external-post.toml']\nHEAD=[]\n",
    )
    .unwrap();
    let args = [
        "config",
        "show",
        "--config",
        "deployment.toml",
        "--network-config",
        "network/tor.toml",
    ];
    let shown = good(run(dir.path(), &args, &[]).await);
    assert_eq!(shown["network"]["mode"], "tor");
    assert_eq!(
        shown["relay_fallback"],
        json!({
            "relays": {
                "GET": [external.canonicalize().unwrap().join("external-missing.toml"), external.canonicalize().unwrap().join("external-second.toml")],
                "POST": [external.canonicalize().unwrap().join("external-post.toml")],
                "HEAD": []
            },
            "wallet": null,
            "sources": [],
            "source_discovery": true,
            "api_requests": false,
            "provider_metadata": true
        })
    );
    assert_eq!(shown["discovery_wallets"], json!({"api":"shared"}));

    // Both serving and warming validate the selected relay against the
    // deployment before loading providers, keys or state. Ignoring the external
    // section would instead use the valid embedded wallet binding.
    std::fs::write(
        external.join("tor.toml"),
        "[network]\nmode='direct'\n[relay_fallback]\nrelays.GET=['external-missing.toml']\nwallet='undeclared-network-relay-wallet'\n",
    )
    .unwrap();
    for command in [vec!["serve"], vec!["catalog", "warm"]] {
        let mut command = command;
        command.extend([
            "--config",
            "deployment.toml",
            "--network-config",
            "network/tor.toml",
        ]);
        assert!(
            bad(run(dir.path(), &command, &[]).await)
                .contains("relay_fallback.wallet must name a declared wallet")
        );
    }

    // A transport-only override preserves the entire deployment relay and its
    // deployment-relative provider path rather than rebasing it to network/.
    std::fs::write(external.join("tor.toml"), "[network]\nmode='direct'\n").unwrap();
    let preserved = good(run(dir.path(), &args, &[]).await);
    let embedded = good(
        run(
            dir.path(),
            &["config", "show", "--config", "deployment.toml"],
            &[],
        )
        .await,
    );
    assert_eq!(preserved["relay_fallback"], embedded["relay_fallback"]);
    assert_eq!(
        preserved["relay_fallback"]["relays"],
        json!({"GET":["embedded-missing.toml", "embedded-second.toml"], "HEAD":["embedded-head.toml"]})
    );
    assert_eq!(preserved["discovery_wallets"], json!({"api":"shared"}));
    assert!(!dir.path().join("embedded-missing.toml").exists());
    assert!(!external.join("external-missing.toml").exists());
    assert!(!dir.path().join("state").exists());
}

#[tokio::test]
async fn network_override_relay_file_is_reusable_by_offline_standalone_and_wallet_commands() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("network.toml"),
        "[network]\nmode='tor'\nsocks_endpoint='127.0.0.1:1'\n[relay_fallback]\nwallet='deployment-only'\nsources=['deployment-only']\n[relay_fallback.relays]\nGET=['missing-relay.toml','missing-second.toml']\nPOST=['missing-post.toml']\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='https://catalog.invalid/missing.json'\nbase_url='https://api.example.com'\n",
    )
    .unwrap();
    let shown = good(
        run(
            dir.path(),
            &[
                "config",
                "show",
                "--provider",
                "provider.toml",
                "--network-config",
                "network.toml",
            ],
            &[],
        )
        .await,
    );
    assert_eq!(shown["network"]["mode"], "tor");
    assert!(shown.get("relay_fallback").is_none());
    assert!(!dir.path().join("state").exists());

    // Catalog execution uses its own local schema, even though the common
    // network file names missing deployment relay providers and wallets.
    std::fs::write(
        dir.path().join("spec.json"),
        r#"{"paths":{"/read":{"get":{}}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='spec.json'\nbase_url='https://api.example.com'\nprefix='api'\n",
    )
    .unwrap();
    let tools = good(
        run(
            dir.path(),
            &[
                "catalog",
                "tools",
                "--provider",
                "provider.toml",
                "--network-config",
                "network.toml",
            ],
            &[],
        )
        .await,
    );
    assert_eq!(tools.as_array().unwrap().len(), 1);
    assert_eq!(tools[0]["name"], "api_read");

    let store = Store::create(
        &dir.path().join("wallet-state"),
        &dir.path().join("wallet.key"),
        1,
        b"synthetic snapshot",
    )
    .unwrap();
    let treasury_id = store.id().to_owned();
    drop(store);
    let status = good(
        run(
            dir.path(),
            &[
                "wallet",
                "status",
                "--json",
                "--state-dir",
                "wallet-state",
                "--key-file",
                "wallet.key",
                "--network-config",
                "network.toml",
            ],
            &[],
        )
        .await,
    );
    assert_eq!(status["treasury_id"], treasury_id);
    assert!(!dir.path().join("missing-relay.toml").exists());
    assert!(!dir.path().join("missing-second.toml").exists());
    assert!(!dir.path().join("missing-post.toml").exists());
    assert!(!dir.path().join("state").exists());
}

#[tokio::test]
async fn network_override_routes_catalog_warming_and_serving_through_the_selected_proxy() {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };
    let listener = tls::listener().await;
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let calls = requests.clone();
    let app = axum::Router::new().route(
        "/spec",
        axum::routing::get(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { axum::Json(json!({"paths":{"/read":{"get":{}}}})) }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let authored = socks::Socks::start(BTreeMap::new(), socks::Fault::Refuse).await;
    let selected = socks::Socks::start(
        BTreeMap::from([("spec.example.com".into(), address)]),
        socks::Fault::None,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("state")).unwrap();
    let embedded = format!(
        "[network]\nmode='tor'\nsocks_endpoint='{}'\nisolation_namespace='embedded'\n",
        authored.address
    );
    std::fs::write(
        dir.path().join("network.toml"),
        format!(
            "[network]\nmode='tor'\nsocks_endpoint='{}'\nisolation_namespace='override'\ntrusted_ca_files=[{:?}]\n",
            selected.address,
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/ca.pem")
        ),
    )
    .unwrap();
    for command in [
        ["catalog", "tools"],
        ["catalog", "tags"],
        ["config", "check"],
        ["catalog", "warm"],
    ] {
        network_override_fixture(dir.path(), &embedded);
        let file = dir.path().join("deployment.toml");
        let text = std::fs::read_to_string(&file).unwrap().replace(
            "catalog.invalid/spec'",
            &format!("spec.example.com/spec?{}'", command[1]),
        );
        std::fs::write(&file, text).unwrap();
        let before = selected.records.lock().unwrap().len();
        let requests_before = requests.load(Ordering::SeqCst);
        let output = run(
            dir.path(),
            &[
                command[0],
                command[1],
                "--config",
                "deployment.toml",
                "--network-config",
                "network.toml",
            ],
            &[],
        )
        .await;
        assert!(
            output.status.success(),
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(selected.records.lock().unwrap().len() > before);
        assert!(requests.load(Ordering::SeqCst) > requests_before);
    }
    network_override_fixture(dir.path(), &embedded);
    // Static serving needs no treasury; warming used the empty directory only for cache storage.
    let file = dir.path().join("deployment.toml");
    std::fs::write(
        &file,
        std::fs::read_to_string(&file)
            .unwrap()
            .replace("[treasury]\nstate_dir='state'\n", "")
            .replace("https://catalog.invalid/", "https://spec.example.com/"),
    )
    .unwrap();
    let before = selected.records.lock().unwrap().len();
    let requests_before = requests.load(Ordering::SeqCst);
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .current_dir(dir.path())
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .env("UNREAD_KEY", format!("{:064x}", 1))
        .env("UNREAD_TOKEN", "fixture-token")
        .args([
            "serve",
            "--config",
            "deployment.toml",
            "--network-config",
            "network.toml",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while requests.load(Ordering::SeqCst) == requests_before {
            if let Some(status) = child.try_wait().unwrap() {
                use tokio::io::AsyncReadExt;
                let mut stderr = String::new();
                child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut stderr)
                    .await
                    .unwrap();
                panic!("serve exited before discovery ({status}): {stderr}");
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    child.kill().await.unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.stdout.is_empty());
    assert!(selected.records.lock().unwrap().len() > before);
    assert_eq!(authored.accepted.load(Ordering::SeqCst), 0);
    for record in selected.records.lock().unwrap().iter() {
        assert_eq!(record.host, "spec.example.com");
        assert_eq!(record.address_type, 3);
        assert_eq!(record.user, "<torS0X>0");
        assert!(record.password.starts_with("override:v1:"));
    }
    assert!(!dir.path().join("state/wallet.key").exists());
    server.abort();
}

#[tokio::test]
async fn invalid_env_file_never_prints_configuration_values() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("invalid.env"),
        "TOKEN=PRIVATE_VALUE broken\n",
    )
    .unwrap();
    let error = bad(run(
        dir.path(),
        &[
            "serve",
            "--config",
            "missing.toml",
            "--env-file",
            "invalid.env",
        ],
        &[],
    )
    .await);
    assert!(!error.contains("PRIVATE_VALUE"));
    assert!(!error.contains("missing.toml"));
}

#[tokio::test]
async fn invalid_toml_never_prints_configuration_values() {
    let dir = tempfile::tempdir().unwrap();
    for wallet in ["", "wallet='absent'"] {
        std::fs::write(
            dir.path().join("broken.toml"),
            format!("version=1\n[servers.'https://example.invalid/PRIVATE_VALUE']\nlisten='127.0.0.1:0'\nraw_url_calls=true\n{wallet}\n"),
        ).unwrap();
        let error = bad(run(
            dir.path(),
            &["config", "show", "--config", "broken.toml"],
            &[],
        )
        .await);
        assert!(!error.trim().is_empty());
        assert!(!error.contains("PRIVATE_VALUE"));
    }
    for content in [None, Some("[broken"), Some("extends='more.toml'")] {
        if let Some(text) = content {
            std::fs::write(dir.path().join("PRIVATE_VALUE"), text).unwrap();
        }
        std::fs::write(dir.path().join("provider.toml"), "extends='PRIVATE_VALUE'").unwrap();
        let error = bad(run(
            dir.path(),
            &["config", "show", "--provider", "provider.toml"],
            &[],
        )
        .await);
        assert!(!error.trim().is_empty());
        assert!(!error.contains("PRIVATE_VALUE"));
    }
    for patch in [
        "overrides_patch = { 'PRIVATE_VALUE/~' = true }",
        "overrides_patch = { tool = { params = { 'PRIVATE_VALUE/~' = true } } }",
        "response_mappings_patch = { 'PRIVATE_VALUE/~' = 1 }",
    ] {
        std::fs::write(
            dir.path().join("provider.toml"),
            format!("spec='local.json'\n{patch}"),
        )
        .unwrap();
        let error = bad(run(
            dir.path(),
            &["config", "show", "--provider", "provider.toml"],
            &[],
        )
        .await);
        assert!(!error.trim().is_empty());
        assert!(!error.contains("PRIVATE_VALUE"));
    }
    for setting in ["indexer_urll", "confirmations"] {
        std::fs::write(
            dir.path().join("broken.toml"),
            format!("version=1\nservers={{}}\n[treasury]\nstate_dir='state'\n{setting}='https://example.invalid/PRIVATE_VALUE'\n"),
        ).unwrap();
        for command in [["wallet", "status"], ["config", "show"]] {
            let mut args = command.to_vec();
            args.extend(["--config", "broken.toml"]);
            let error = bad(run(dir.path(), &args, &[]).await);
            assert!(!error.contains("PRIVATE_VALUE"));
        }
    }
    for setting in ["max_response_bytes", "use_recommended_tools"] {
        std::fs::write(
            dir.path().join("provider.toml"),
            format!("spec='local.json'\n{setting}='PRIVATE_VALUE'\n"),
        )
        .unwrap();
        let error = bad(run(
            dir.path(),
            &["config", "show", "--provider", "provider.toml"],
            &[],
        )
        .await);
        assert!(!error.contains("PRIVATE_VALUE"));
    }
    assert!(!dir.path().join("state").exists());
}

#[tokio::test]
async fn invalid_network_overrides_and_unpinned_qualification_fail_before_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    network_override_fixture(dir.path(), "");
    for invalid in [
        "[network]\nmode='direct'\n[unrelated]\nenabled=true\n",
        "[network]\nmode='direct'\n[relay_fallback]\nrelays.GET=['missing.toml']\nserrve=true\n",
    ] {
        std::fs::write(dir.path().join("invalid.toml"), invalid).unwrap();
        assert!(
            bad(run(
                dir.path(),
                &[
                    "config",
                    "show",
                    "--config",
                    "deployment.toml",
                    "--network-config",
                    "invalid.toml",
                ],
                &[],
            )
            .await)
            .contains("unknown field")
        );
    }
    std::fs::write(
        dir.path().join("invalid.toml"),
        "[network]\nmode='tor'\nsocks_endpoint='tor:0'\n",
    )
    .unwrap();
    for command in [
        vec!["serve"],
        vec!["config", "check"],
        vec!["config", "show"],
        vec!["catalog", "tools"],
        vec!["catalog", "warm"],
        vec![
            "sources", "refresh", "--server", "research", "--source", "missing",
        ],
    ] {
        let mut args = command;
        args.extend([
            "--config",
            "deployment.toml",
            "--network-config",
            "invalid.toml",
        ]);
        assert!(
            bad(run(dir.path(), &args, &[]).await)
                .contains("SOCKS endpoint must be an IP literal or network name")
        );
    }
    for mut args in [
        vec!["config", "check", "--qualification-snapshot"],
        vec![
            "serve",
            "--qualification-unsigned",
            "--qualification-parent-stdin",
        ],
        vec![
            "serve",
            "--qualification-managed",
            "--qualification-parent-stdin",
            "--qualification-binding",
            "missing-binding.json",
        ],
    ] {
        args.extend([
            "--config",
            "missing.toml",
            "--network-config",
            "missing-network.toml",
        ]);
        assert!(
            bad(run(dir.path(), &args, &[]).await)
                .contains("qualification requires network policy in the pinned deployment")
        );
    }
    assert!(!dir.path().join("state").exists());
    assert!(!dir.path().join("registry.sqlite").exists());
}

#[tokio::test]
async fn recovery_cli_does_not_require_unrelated_disclosure_status_to_be_renderable() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config = BOOTSTRAP_CONFIG;

    std::fs::write(dir.join("deployment.toml"), config).unwrap();
    let state = dir.join("state");
    let key = state.join("wallet.key");
    let treasury=x402_treazury::treasury::Treasury::create(state.clone(),key.clone(),2_000_000,
        Some(zeroize::Zeroizing::new("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into()))).await.unwrap();
    let identity = treasury.status().await.unwrap().treasury_id;
    treasury.close().await.unwrap();
    let mut store = Store::open(&state, &key, &identity).unwrap();
    crate::capacity_fixture::declare_and_allocate!(
        store,
        "web",
        crate::capacity_fixture::two_reserves("2"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )
    .unwrap();
    let job = store.funding_jobs().unwrap().remove(0);
    store.close_unprepared_funding(&job.id).unwrap();
    store
        .accept_preparation("unrelated-original", None, 10, None)
        .unwrap();
    let (revision, sdk) = store.snapshot().unwrap();
    store
        .prepare_with_facts(
            "unrelated-original",
            revision,
            &sdk,
            zcash_transaction::raw(2_000_100).as_slice(),
            Some(x402_treazury::rotation::transaction::TransactionFacts {
                txid: zcash_transaction::txid(2_000_100),
                expiry_height: 2_000_100,
                amount_zatoshis: 0,
                fee_zatoshis: 10,
                deadline: None,
            }),
        )
        .unwrap();
    drop(store);
    let db = rusqlite::Connection::open(state.join("state.sqlite")).unwrap();
    db.execute(
        "UPDATE treasury_operations SET attempts='damaged counter' WHERE id='unrelated-original'",
        [],
    )
    .unwrap();
    assert!(
        x402_treazury::rotation::store::status(
            &state,
            x402_treazury::rotation::store::ExpectedIdentity::Unbound
        )
        .is_err(),
        "strict reporting stays strict"
    );
    let report = good(
        run(
            dir,
            &["wallet", "recover", "--config", "deployment.toml"],
            &[],
        )
        .await,
    );
    assert_eq!(report["recovery"][0]["job_id"], job.id);
    assert_eq!(
        report["recovery"][0]["outcome"]["reason"],
        "funding_disabled"
    );
    let store = Store::open(&state, &key, &identity).unwrap();
    assert!(store.operation("unrelated-original").is_err());
    assert!(store.operation_pending("unrelated-original").unwrap());
    assert_eq!(
        store
            .prepared_bytes("unrelated-original")
            .unwrap()
            .as_slice(),
        zcash_transaction::raw(2_000_100).as_slice()
    );
    assert_eq!(
        db.query_row::<String, _, _>(
            "SELECT attempts FROM treasury_operations WHERE id='unrelated-original'",
            [],
            |r| r.get(0)
        )
        .unwrap(),
        "damaged counter"
    );
}

#[tokio::test]
async fn standalone_authority_errors_precede_provider_io_and_wallet_loading() {
    let temp = tempfile::tempdir().unwrap();
    // An absent local specification proves rejection precedes catalog I/O; no key is supplied.
    let base = ["serve", "--spec", "missing-authority-spec.json"];
    for (extra, env, expected) in [
        (
            vec!["--max-api-payment-usdc", ""],
            vec![],
            "API payment cap is empty",
        ),
        (
            vec![],
            vec![("X402_MAX_PRICE_USD", "")],
            "API payment cap is empty",
        ),
        (
            vec!["--transport", "http"],
            vec![],
            "HTTP transport requires",
        ),
        (
            vec!["--transport", "http"],
            vec![("X402_MCP_BEARER_TOKEN", " \t")],
            "HTTP bearer token is empty",
        ),
        (
            vec!["--transport", "http", "--bearer-token", ""],
            vec![],
            "HTTP bearer token is empty",
        ),
        (
            vec!["--transport", "http", "--no-auth", "--disable-host-check"],
            vec![],
            "cannot both be disabled",
        ),
    ] {
        let args: Vec<_> = base.iter().copied().chain(extra).collect();
        let error = bad(run(temp.path(), &args, &env).await);
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("EVM_PRIVATE_KEY required"), "{error}");
        assert!(!temp.path().join("state").exists());
    }
}

#[tokio::test]
async fn standalone_inspection_validates_authority_without_token_secrets() {
    let temp = tempfile::tempdir().unwrap();
    for (extra, env) in [(Vec::<&str>::new(), vec![("X402_MAX_PRICE_USD", "")])] {
        let args: Vec<_> = ["catalog", "tools", "--spec", "absent.json"]
            .into_iter()
            .chain(extra)
            .collect();
        let error = bad(run(temp.path(), &args, &env).await);
        assert!(error.contains("API payment cap is empty"), "{error}");
    }
}

#[tokio::test]
async fn wallet_group_rename_uses_only_location_and_authenticated_store_owner() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let state = dir.join("wallet");
    let key = state.join("wallet.key");
    let mut store = Store::create(&state, &key, 1, b"deliberately not SDK encoded").unwrap();
    let pool = store
        .ensure_capacity_group("old", &capacity_fixture::small_reserve("2"), None, 0)
        .unwrap();
    let before = serde_json::to_value(store.status().unwrap()).unwrap();
    std::fs::write(
        dir.join("deployment.toml"),
        r#"version=1
[network]
trusted_ca_files=["/definitely-absent-wallet-rename-ca.pem"]
[treasury]
state_dir='wallet'
indexer_url='invalid unused endpoint'
indexer_url_env='ALSO_UNUSED'
[sources.unused]
provider='does-not-exist.toml'
[wallets.unrelated]
mode='static'
private_key_env='MISSING_KEY'
[servers.unused]
listen='127.0.0.1:0'
auth=true
bearer_token_env='MISSING_TOKEN'
wallet='unrelated'
sources=['unused']
"#,
    )
    .unwrap();
    let args = [
        "wallet",
        "rename",
        "old",
        "new",
        "--config",
        "deployment.toml",
        "--json",
    ];
    assert!(bad(run(dir, &args, &[]).await).contains("state_in_use"));
    assert_eq!(
        serde_json::to_value(store.status().unwrap()).unwrap(),
        before
    );
    drop(store);
    let renamed = good(run(dir, &args, &[]).await);
    assert_eq!(
        renamed,
        json!({"old_name":"old","new_name":"new","group_id":pool})
    );
    let reopened = Store::open(&state, &key, before["treasury_id"].as_str().unwrap()).unwrap();
    let mut expected = before.clone();
    expected["pools"][0]["name"] = json!("new");
    assert_eq!(
        serde_json::to_value(reopened.status().unwrap()).unwrap(),
        expected
    );
    drop(reopened);
    let renamed = good(
        run(
            dir,
            &[
                "wallet",
                "rename",
                "new",
                "auto_v1_deployment",
                "--state-dir",
                "wallet",
                "--json",
            ],
            &[],
        )
        .await,
    );
    assert_eq!(renamed["group_id"], pool);
    assert!(
        bad(run(
            dir,
            &[
                "wallet",
                "rename",
                "missing",
                "missing",
                "--state-dir",
                "wallet"
            ],
            &[]
        )
        .await)
        .contains("source wallet group")
    );
}

const BOOTSTRAP_CONFIG: &str = r#"version=1
[treasury]
state_dir="state"
indexer_url="https://127.0.0.1:1"
[funding]
auto_fund=false
base_rpc_url_env="BASE"
base_rpc_fallback_url_envs=[]
[wallets.web]
mode="zcash_rotation"
max_api_payment_usdc="1"
reserves={small={funding_amount_usdc="1"},large={funding_amount_usdc="2"}}
[wallets.static_unused]
mode="static"
private_key_env="UNSET_STATIC_KEY"
[sources.api]
spec="missing-catalog.json"
[servers.web]
listen="127.0.0.1:0"
sources=["api"]
wallet="web"
bearer_token_env="UNSET_LISTENER_TOKEN"
"#;

#[tokio::test]
async fn strict_inspection_checks_identifiers_before_version_and_registry_paths() {
    let dir = tempfile::tempdir().unwrap();
    for version in [1, 2] {
        std::fs::write(dir.path().join("invalid.toml"), format!(
            "version={version}\n[servers.'PRIVATE_VALUE']\nlisten='127.0.0.1:0'\nraw_url_calls=true\nsource_registry_file='invalid.toml'\n"
        )).unwrap();
        let error = bad(run(
            dir.path(),
            &["config", "show", "--config", "invalid.toml"],
            &[],
        )
        .await);
        assert!(error.contains("invalid identifier in servers"), "{error}");
        assert!(!error.contains("PRIVATE_VALUE"));
    }
}
