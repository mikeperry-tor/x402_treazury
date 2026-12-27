use super::*;
use serde_json::{Value, json};
use std::{path::Path, process::Command as ProcessCommand};

fn command_value(command: Command) -> Value {
    match command {
        Command::Preview { meta_config } => json!({"kind":"preview","config":meta_config.path}),
        Command::Rename {
            state_dir,
            key_file,
            treasury_id,
            old,
            new,
        } => {
            json!({"kind":"rename","state":state_dir,"key":key_file,"id":treasury_id,"old":old,"new":new})
        }
        Command::Bootstrap { meta_config } => json!({"kind":"bootstrap","config":meta_config.path}),
        Command::Sync {
            meta_config,
            qualification_parent_stdin,
        } => {
            json!({"kind":"sync","config":meta_config.path,"parent_stdin":qualification_parent_stdin})
        }
        Command::Reconcile {
            meta_config,
            operation_id,
            rebroadcast,
        } => {
            json!({"kind":"reconcile","config":meta_config.path,"operation":operation_id,"rebroadcast":rebroadcast})
        }
        Command::Recover { meta_config } => json!({"kind":"recover","config":meta_config.path}),
        Command::OfflineRecovery {
            meta_config,
            operation_id,
            quarantine_source,
        } => json!({
            "kind":if quarantine_source {"quarantine-source"} else {"replace-reserve"},
            "config":meta_config,
            "operation":operation_id,
        }),
        Command::RecoverExpired {
            meta_config,
            operation_id,
        } => json!({"kind":"recover-expired","config":meta_config.path,"operation":operation_id}),
        Command::Init {
            state_dir,
            key_file,
            birthday,
            indexer_url,
            mnemonic_file,
        } => {
            json!({"kind":"init","state":state_dir,"key":key_file,"birthday":birthday,"indexer":indexer_url,"mnemonic":mnemonic_file})
        }
        Command::Status {
            state_dir,
            key_file,
            treasury_id,
        } => json!({"kind":"status","state":state_dir,"key":key_file,"id":treasury_id}),
        Command::Notes {
            state_dir,
            key_file,
            treasury_id,
            txid,
        } => {
            json!({"kind":"notes","state":state_dir,"key":key_file,"id":treasury_id,"txid":txid})
        }
        Command::Addresses {
            state_dir,
            key_file,
            treasury_id,
        } => json!({"kind":"addresses","state":state_dir,"key":key_file,"id":treasury_id}),
        Command::Address {
            state_dir,
            key_file,
            treasury_id,
        } => json!({"kind":"address","state":state_dir,"key":key_file,"id":treasury_id}),
        Command::Backup {
            state_dir,
            key_file,
            treasury_id,
            destination,
        } => {
            json!({"kind":"backup","state":state_dir,"key":key_file,"id":treasury_id,"destination":destination})
        }
        Command::RecoverUnprepared {
            state_dir,
            key_file,
            treasury_id,
            job_id,
        } => {
            json!({"kind":"recover-unprepared","state":state_dir,"key":key_file,"id":treasury_id,"job":job_id})
        }
    }
}

// Each child owns a fresh production network OnceLock and environment. Resolution
// cases inspect command values; explicit execution cases use absent unfunded state.
#[test]
fn resolution_child() {
    let Ok(spec) = std::env::var("X402_RESOLUTION_SPEC") else {
        return;
    };
    let spec: Value = serde_json::from_str(&spec).unwrap();
    if spec["preinstall"] == true {
        crate::network::install(Default::default()).unwrap();
    }
    let args: Vec<String> = serde_json::from_value(spec["args"].clone()).unwrap();
    let args =
        WalletArgs::try_parse_from(std::iter::once("wallet".to_owned()).chain(args)).unwrap();
    let mut category = None;
    let result = match if std::env::var_os("X402_RESOLUTION_EXECUTE").is_some() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_args(
                args,
                crate::rotation::store::TreasuryNetwork::Mainnet,
            ))
            .map(|()| json!({"executed":true}))
    } else {
        resolve_args(args).map(command_value)
    } {
        Ok(value) => json!({"ok":value}),
        Err(error) => {
            category = if let Some(io) = error.downcast_ref::<std::io::Error>() {
                Some(format!("io:{:?}", io.kind()))
            } else if matches!(
                error.downcast_ref::<crate::config_io::ParseError>(),
                Some(crate::config_io::ParseError::Toml(..))
            ) {
                Some("toml".into())
            } else if matches!(
                error.downcast_ref::<crate::config_io::ParseError>(),
                Some(crate::config_io::ParseError::Uuid)
            ) {
                Some("uuid".into())
            } else {
                None
            };
            json!({"error":error.to_string()})
        }
    };
    let mut output = json!({"result":result});
    if let Some(category) = category {
        output["error_category"] = json!(category);
    }
    if spec["check_default"] == true {
        output["default_install"] = match crate::network::install(Default::default()) {
            Ok(()) => json!("ok"),
            Err(error) => json!(error.to_string()),
        };
    }
    std::fs::write(spec["output"].as_str().unwrap(), output.to_string()).unwrap();
}

fn resolve_in(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    preinstall: bool,
    check_default: bool,
) -> Value {
    let output = dir.join("resolution-output.json");
    if output.exists() {
        std::fs::remove_file(&output).unwrap();
    }
    let child = ProcessCommand::new(std::env::current_exe().unwrap())
        .args(["--exact","wallet_cli::resolution_tests::resolution_child","--nocapture"])
        .current_dir(dir).env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE",v)))
        .envs(env.iter().copied())
        .env("X402_RESOLUTION_SPEC",json!({"args":args,"output":output,"preinstall":preinstall,"check_default":check_default}).to_string())
        .output().unwrap();
    crate::exact::assert_passed(&child);
    serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap()
}
fn resolved(dir: &Path, args: &[&str]) -> Value {
    resolve_in(dir, args, &[], false, false)["result"].clone()
}
fn config(dir: &Path, extra: &str) {
    std::fs::write(dir.join("deployment.toml"),format!("version=1\nservers={{}}\n[treasury]\nstate_dir='absent'\n{extra}\n[sources.unused]\nspec='https://unreachable.invalid/catalog'\n")).unwrap();
}

#[test]
fn submission_conflict_blocks_online_recovery_but_not_local_addresses() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let args = ["recover", "--config", "deployment.toml"];
    let endpoint = "submission_url='https://submission.example.invalid'";
    config(dir, endpoint);
    assert_eq!(resolved(dir, &args)["ok"]["kind"], "recover");
    config(
        dir,
        &format!("{endpoint}\nsubmission_url_env='OTHER_ENDPOINT'"),
    );
    assert!(resolved(dir, &args)["error"].is_string());
    let local = resolved(dir, &["addresses", "--config", "deployment.toml"]);
    assert!(local["ok"].is_object());
    assert!(!dir.join("absent").exists());
}

#[test]
fn configured_actions_return_exact_arguments_before_general_state_access() {
    let dir = tempfile::tempdir().unwrap();
    config(dir.path(), "");
    let cases = [
        (
            vec!["bootstrap"],
            json!({"kind":"bootstrap","config":"deployment.toml"}),
        ),
        (
            vec!["sync", "--qualification-parent-stdin"],
            json!({"kind":"sync","config":"deployment.toml","parent_stdin":true}),
        ),
        (
            vec!["sync"],
            json!({"kind":"sync","config":"deployment.toml","parent_stdin":false}),
        ),
        (
            vec!["reconcile", "--operation-id", "operation", "--rebroadcast"],
            json!({"kind":"reconcile","config":"deployment.toml","operation":"operation","rebroadcast":true}),
        ),
        (
            vec!["reconcile", "--operation-id", "operation"],
            json!({"kind":"reconcile","config":"deployment.toml","operation":"operation","rebroadcast":false}),
        ),
        (
            vec!["recover"],
            json!({"kind":"recover","config":"deployment.toml"}),
        ),
        (
            vec![
                "recover",
                "--replace-reserve",
                "--operation-id",
                "A97B577B-4254-42E7-81A4-94B423BFA6A1",
            ],
            json!({"kind":"replace-reserve","config":"deployment.toml","operation":"a97b577b-4254-42e7-81a4-94b423bfa6a1"}),
        ),
        (
            vec!["recover-expired", "--operation-id", "operation"],
            json!({"kind":"recover-expired","config":"deployment.toml","operation":"operation"}),
        ),
    ];
    for (mut args, expected) in cases {
        assert_eq!(
            resolved(dir.path(), &args),
            json!({"error":"this wallet command requires --config FILE"})
        );
        args.extend(["--config", "deployment.toml"]);
        assert_eq!(resolved(dir.path(), &args), json!({"ok":expected}));
        assert!(!dir.path().join("absent").exists());
    }
}

#[test]
fn reserve_replacement_requires_both_flags_and_a_uuid() {
    use clap::error::ErrorKind;

    let operation_id = "a97b577b-4254-42e7-81a4-94b423bfa6a1";
    for (flags, expected) in [
        (
            vec!["--replace-reserve"],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["--operation-id", operation_id],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["--replace-reserve", "--operation-id", "invalid"],
            ErrorKind::ValueValidation,
        ),
        (
            vec![
                "--replace-reserve",
                "--operation-id",
                operation_id,
                "--rebroadcast",
            ],
            ErrorKind::UnknownArgument,
        ),
    ] {
        let error = WalletArgs::try_parse_from(["wallet", "recover"].into_iter().chain(flags))
            .err()
            .unwrap();
        assert_eq!(error.kind(), expected, "{error}");
    }
}

#[test]
fn settings_errors_and_network_install_keep_their_effect_order() {
    let dir = tempfile::tempdir().unwrap();
    for (text, error) in [
        ("version=2\nservers={}\n", "unsupported deployment version"),
        ("version=1\nservers={}\n", "missing [treasury]"),
        (
            "version=1\nservers={}\n[network]\nmode='tor'\n",
            "network.socks_endpoint is required in Tor mode",
        ),
    ] {
        std::fs::write(dir.path().join("deployment.toml"), text).unwrap();
        assert_eq!(
            resolved(dir.path(), &["bootstrap", "--config", "deployment.toml"]),
            json!({"error":error})
        );
    }
    // Missing treasury is returned only after a distinct valid policy is installed.
    std::fs::write(
        dir.path().join("deployment.toml"),
        "version=1\nservers={}\n[network]\nconnect_timeout_seconds=7\n",
    )
    .unwrap();
    let changed = resolve_in(
        dir.path(),
        &["bootstrap", "--config", "deployment.toml"],
        &[],
        false,
        true,
    );
    assert_eq!(
        changed,
        json!({"result":{"error":"missing [treasury]"},"default_install":"network policy cannot change after initialization; restart required"})
    );
    let changed = resolve_in(
        dir.path(),
        &["bootstrap", "--config", "deployment.toml"],
        &[],
        true,
        false,
    );
    assert_eq!(
        changed["result"],
        json!({"error":"network policy cannot change after initialization; restart required"})
    );
    config(dir.path(), "");
    assert_eq!(
        resolve_in(
            dir.path(),
            &["bootstrap", "--config", "deployment.toml"],
            &[],
            true,
            true
        )["default_install"],
        "ok"
    );
    std::fs::write(dir.path().join("network.toml"), "[network]\nmode='tor'\n").unwrap();
    assert_eq!(
        resolved(
            dir.path(),
            &["bootstrap", "--network-config", "network.toml"]
        )["error"],
        "network.socks_endpoint is required in Tor mode"
    );
    for filename in ["missing.toml", "broken.toml"] {
        if filename == "broken.toml" {
            std::fs::write(dir.path().join(filename), "invalid = [").unwrap();
        }
        let output = resolve_in(
            dir.path(),
            &["status", "--config", filename],
            &[],
            false,
            false,
        );
        assert_eq!(
            output["error_category"],
            if filename == "missing.toml" {
                "io:NotFound"
            } else {
                "toml"
            }
        );
    }
    config(dir.path(), "id='not-a-uuid'");
    assert_eq!(
        resolve_in(
            dir.path(),
            &["status", "--config", "deployment.toml"],
            &[],
            false,
            false
        )["error_category"],
        "uuid"
    );
    assert!(!dir.path().join("absent").exists());
}

#[test]
fn init_resolves_paths_and_endpoint_precedence_without_reading_or_creating_state() {
    let dir = tempfile::tempdir().unwrap();
    let basic = json!({"kind":"init","state":"missing","key":"missing/wallet.key","birthday":1,"indexer":null,"mnemonic":"unread-seed"});
    assert_eq!(
        resolved(
            dir.path(),
            &[
                "init",
                "--state-dir",
                "missing",
                "--birthday",
                "1",
                "--mnemonic-file",
                "unread-seed"
            ]
        ),
        json!({"ok":basic})
    );
    let invalid = resolved(
        dir.path(),
        &[
            "init",
            "--state-dir",
            "missing",
            "--indexer-url-env",
            "https://example.invalid/PRIVATE_VALUE",
        ],
    );
    assert!(invalid["error"].is_string());
    assert!(!invalid.to_string().contains("PRIVATE_VALUE"));
    let base = ["init", "--state-dir", "missing"];
    assert_eq!(
        resolved(dir.path(), &base)["ok"],
        json!({"kind":"init","state":"missing","key":"missing/wallet.key","birthday":null,"indexer":null,"mnemonic":null})
    );
    for value in ["", "not-yet-validated", "https://indexer.example"] {
        let result = resolve_in(
            dir.path(),
            &[
                "init",
                "--state-dir",
                "missing",
                "--indexer-url-env",
                "INDEXER",
            ],
            &[("INDEXER", value)],
            false,
            false,
        );
        assert_eq!(result["result"]["ok"]["indexer"], value);
    }
    assert_eq!(
        resolved(
            dir.path(),
            &[
                "init",
                "--state-dir",
                "missing",
                "--indexer-url-env",
                "INDEXER"
            ]
        )["error"],
        "missing birthday indexer environment variable INDEXER"
    );
    assert_eq!(
        resolved(
            dir.path(),
            &[
                "init",
                "--state-dir",
                "missing",
                "--treasury-id",
                "assertion",
                "--indexer-url-env",
                "INDEXER"
            ]
        )["error"],
        "init creates a new treasury identity; omit the expected treasury ID"
    );
    std::fs::create_dir(dir.path().join("configs")).unwrap();
    config(
        &dir.path().join("configs"),
        "key_file='outside.key'\nindexer_url_env='INDEXER'",
    );
    let args = [
        "init",
        "--config",
        "configs/deployment.toml",
        "--birthday",
        "1",
    ];
    assert_eq!(
        resolved(dir.path(), &args)["ok"],
        json!({"kind":"init","state":"configs/absent","key":"configs/outside.key","birthday":1,"indexer":null,"mnemonic":null})
    );
    let args = ["init", "--config", "configs/deployment.toml"];
    assert_eq!(
        resolved(dir.path(), &args)["error"],
        "required endpoint environment variable INDEXER is missing or empty"
    );
    assert_eq!(
        resolve_in(dir.path(), &args, &[("INDEXER", "")], false, false)["result"]["error"],
        "required endpoint environment variable INDEXER is missing or empty"
    );
    assert_eq!(
        resolve_in(
            dir.path(),
            &args,
            &[("INDEXER", "https://indexer.example")],
            false,
            false
        )["result"]["ok"]["indexer"],
        "https://indexer.example"
    );
    assert_eq!(
        resolved(
            dir.path(),
            &[
                "init",
                "--config",
                "configs/deployment.toml",
                "--indexer-url-env",
                "INDEXER"
            ]
        )["error"],
        "configure the indexer in the deployment file"
    );
    config(
        &dir.path().join("configs"),
        "indexer_url='https://explicit.example'",
    );
    assert_eq!(
        resolved(dir.path(), &args)["ok"]["indexer"],
        "https://explicit.example"
    );
    config(&dir.path().join("configs"), "");
    let configured = resolved(dir.path(), &args);
    assert_eq!(configured["ok"]["key"], "configs/absent/wallet.key");
    assert_eq!(
        configured["ok"]["indexer"],
        crate::rotation::config::DEFAULT_ZCASH_INDEXER
    );
    assert!(!dir.path().join("missing").exists());
    assert!(!dir.path().join("configs/absent").exists());
}

#[tokio::test]
async fn status_rechecks_identity_after_state_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let key = state.join("wallet.key");
    let original = crate::rotation::store::Store::create(&state, &key, 1, b"original").unwrap();
    let id = original.id().to_owned();
    drop(original);
    std::fs::rename(&state, dir.path().join("old")).unwrap();
    drop(crate::rotation::store::Store::create(&state, &key, 1, b"replacement").unwrap());
    for json in [true, false] {
        assert!(
            show_status(state.clone(), key.clone(), Some(id.clone()), json, false)
                .await
                .is_err()
        );
    }
}

#[test]
fn administrative_identity_resolution_preserves_saved_state_and_optional_assertions() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        resolved(dir.path(), &["status"])["error"],
        "supply --config FILE or --state-dir PATH"
    );
    assert_eq!(
        resolved(dir.path(), &["status", "--state-dir", "missing"])["ok"],
        json!({"kind":"status","state":"missing","key":"missing/wallet.key","id":null})
    );
    assert_eq!(
        resolved(dir.path(), &["addresses", "--state-dir", "missing"])["ok"],
        json!({"kind":"addresses","state":"missing","key":"missing/wallet.key","id":null})
    );
    for command in ["status", "addresses", "address"] {
        assert!(
            resolved(
                dir.path(),
                &[
                    command,
                    "--state-dir",
                    "missing",
                    "--treasury-id",
                    "expected"
                ]
            )
            .get("error")
            .is_some()
        );
    }
    for mut args in [
        vec!["address"],
        vec!["backup", "--destination", "backup"],
        vec!["recover-unprepared", "--job-id", "job"],
    ] {
        args.extend(["--state-dir", "missing"]);
        assert!(resolved(dir.path(), &args).get("error").is_some());
    }
    let store = crate::rotation::store::Store::create(
        &dir.path().join("state"),
        &dir.path().join("external.key"),
        1,
        b"synthetic wallet",
    )
    .unwrap();
    let id = store.id().to_owned();
    drop(store);
    let database = std::fs::read(dir.path().join("state/state.sqlite")).unwrap();
    let key = std::fs::read(dir.path().join("external.key")).unwrap();
    for (action, extra) in [
        ("status", vec![]),
        ("addresses", vec![]),
        ("address", vec![]),
        ("backup", vec!["--destination", "backup"]),
        ("recover-unprepared", vec!["--job-id", "job"]),
    ] {
        for expected in [None, Some(id.as_str()), Some("wrong")] {
            let mut args = vec![action, "--state-dir", "state", "--key-file", "external.key"];
            args.extend(extra.iter().copied());
            if let Some(expected) = expected {
                args.extend(["--treasury-id", expected]);
            }
            let result = resolved(dir.path(), &args);
            if expected == Some("wrong") {
                assert_eq!(
                    result["error"],
                    "treasury ID does not match state (state identity mismatch); use the treasury_id from `wallet status` (it is a UUID, not an account number)"
                );
                continue;
            }
            let mut value = json!({"kind":action,"state":"state","key":"external.key"});
            value["id"] = if matches!(action, "addresses" | "status") && expected.is_none() {
                Value::Null
            } else {
                json!(id)
            };
            if action == "backup" {
                value["destination"] = json!("backup");
            }
            if action == "recover-unprepared" {
                value["job"] = json!("job");
            }
            assert_eq!(result, json!({"ok":value}));
        }
    }
    assert_eq!(
        resolved(
            dir.path(),
            &[
                "init",
                "--state-dir",
                "state",
                "--key-file",
                "external.key",
                "--birthday",
                "1"
            ]
        )["ok"]["kind"],
        "init"
    );
    assert_eq!(
        std::fs::read(dir.path().join("state/state.sqlite")).unwrap(),
        database
    );
    assert_eq!(std::fs::read(dir.path().join("external.key")).unwrap(), key);
    std::fs::write(dir.path().join("state/state.sqlite"), b"malformed sqlite").unwrap();
    for command in ["status", "addresses"] {
        assert!(
            resolved(dir.path(), &[command, "--state-dir", "state"])
                .get("ok")
                .is_some()
        );
        assert_eq!(
            resolved(
                dir.path(),
                &[command, "--state-dir", "state", "--treasury-id", &id]
            )["error"],
            "file is not a database"
        );
    }
    for mut args in [
        vec!["address"],
        vec!["backup", "--destination", "backup"],
        vec!["recover-unprepared", "--job-id", "job"],
    ] {
        args.extend(["--state-dir", "state"]);
        assert_eq!(
            resolved(dir.path(), &args)["error"],
            "file is not a database"
        );
    }
    assert!(!dir.path().join("backup").exists());
    assert!(!dir.path().join("missing").exists());
}

#[test]
fn external_policy_replaces_embedded_network_for_wallet_commands() {
    let dir = tempfile::tempdir().unwrap();
    // The authored Tor policy cannot be used as written. The external default
    // policy replaces it wholly, rather than retaining its mode or timeout.
    std::fs::write(dir.path().join("deployment.toml"),
        "version=1\n[treasury]\nstate_dir='absent'\n[funding]\nauto_fund=false\nconfidentiality='public'\n[network]\nmode='tor'\nconnect_timeout_seconds=7\n[wallets.shared]\nmode='static'\nprivate_key_env='UNREAD_KEY'\n[sources.api]\nspec='https://unreachable.invalid/catalog'\n[servers.research]\nlisten='127.0.0.1:0'\nbearer_token_env='UNREAD_TOKEN'\nwallet='shared'\nsources=['api']\n").unwrap();
    std::fs::write(dir.path().join("network.toml"), "[network]\n").unwrap();
    let args = [
        "bootstrap",
        "--config",
        "deployment.toml",
        "--network-config",
        "network.toml",
    ];
    let resolved = resolve_in(dir.path(), &args, &[], false, true);
    assert_eq!(resolved["result"]["ok"]["kind"], "bootstrap");
    assert_eq!(resolved["default_install"], "ok");
    let executed = resolve_in(
        dir.path(),
        &args,
        &[("X402_RESOLUTION_EXECUTE", "1")],
        false,
        true,
    );
    assert_eq!(
        executed["result"]["error"],
        "wallet bootstrap requires funding.auto_fund=true; funding remains paused"
    );
    assert_eq!(executed["default_install"], "ok");
    for action in [
        vec!["sync"],
        vec!["recover"],
        vec![
            "recover",
            "--replace-reserve",
            "--operation-id",
            "a97b577b-4254-42e7-81a4-94b423bfa6a1",
        ],
        vec!["recover-expired", "--operation-id", "unfunded"],
        vec!["reconcile", "--operation-id", "unfunded"],
    ] {
        let mut args = action;
        args.extend([
            "--config",
            "deployment.toml",
            "--network-config",
            "network.toml",
        ]);
        let executed = resolve_in(
            dir.path(),
            &args,
            &[("X402_RESOLUTION_EXECUTE", "1")],
            false,
            true,
        );
        // Each online command installs the replacement before trying
        // to inspect the absent treasury; no network or financial work starts.
        assert_eq!(executed["error_category"], "io:NotFound", "{executed}");
        assert_eq!(executed["default_install"], "ok");
        assert!(!dir.path().join("absent").exists());
    }
}

#[test]
fn release_reserve_authenticates_state_without_loading_network_or_funding() {
    use crate::rotation::store::{AllocationKind, Store};

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let key = dir.path().join("key");
    let mut store = Store::create(&state, &key, 1, b"opaque snapshot fixture").unwrap();
    let id = store.id().to_owned();
    let pool = store
        .ensure_capacity_group(
            "pool",
            &crate::rotation::test_capacity::small_reserve("2"),
            Some(alloy_primitives::U256::ONE),
            0,
        )
        .unwrap();
    store
        .allocate_capacity_kind(&pool, AllocationKind::Small, true)
        .unwrap();
    let job = store.funding_jobs().unwrap().remove(0);
    std::fs::write(dir.path().join("deployment.toml"), format!(
        "version=1\n[treasury]\nid='{id}'\nstate_dir='state'\nkey_file='key'\nindexer_url_env='MISSING_INDEXER'\n[funding]\nauto_fund=false\n[network]\nmode='tor'\n"
    )).unwrap();
    let args = [
        "recover",
        "--replace-reserve",
        "--operation-id",
        &job.operation_id,
        "--config",
        "deployment.toml",
        "--network-config",
        "unavailable.toml",
    ];
    let run = || {
        resolve_in(
            dir.path(),
            &args,
            &[("X402_RESOLUTION_EXECUTE", "1")],
            false,
            true,
        )
    };
    assert_eq!(run()["result"]["error"], "state_in_use");
    assert!(store.status().unwrap().reserve_releases.is_empty());
    drop(store);

    let executed = run();
    assert_eq!(executed["result"]["ok"]["executed"], true);
    assert_eq!(executed["default_install"], "ok");
    let status =
        crate::rotation::store::status(&state, crate::rotation::store::ExpectedIdentity::Unbound)
            .unwrap();
    assert_eq!(status.snapshot_revision, 1);
    assert_eq!(status.funding_jobs.len(), 1);
    assert!(status.treasury_operations.is_empty());
    assert_eq!(status.reserve_releases[0].operation_id, job.operation_id);
    assert_eq!(status.reserve_releases[0].kind, "manual");
    assert!(status.pools[0].reserve_claims[0].wallet_id.is_none());
}

#[test]
fn quarantine_requires_an_exact_operation_and_runs_without_network() -> Result<()> {
    use crate::rotation::store::Store;

    let dir = tempfile::tempdir()?;
    let state = dir.path().join("state");
    let key = dir.path().join("key");
    let operation = "a97b577b-4254-42e7-81a4-94b423bfa6a1";
    for (args, error) in [
        (
            vec!["--quarantine-source"],
            clap::error::ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["--operation-id", operation],
            clap::error::ErrorKind::MissingRequiredArgument,
        ),
        (
            vec![
                "--replace-reserve",
                "--quarantine-source",
                "--operation-id",
                operation,
            ],
            clap::error::ErrorKind::ArgumentConflict,
        ),
    ] {
        assert_eq!(
            WalletArgs::try_parse_from(["wallet", "recover"].into_iter().chain(args))
                .err()
                .unwrap()
                .kind(),
            error,
        );
    }
    let mut store = Store::create(&state, &key, 1, b"opaque snapshot fixture")?;
    let id = store.id().to_owned();
    store.accept_preparation(operation, None, 60, None)?;
    store.prepare(operation, 1, b"original snapshot", b"original transaction")?;
    let db = rusqlite::Connection::open(state.join("state.sqlite"))?;
    db.execute("DROP TABLE quarantined_sources", [])?;
    db.execute(
        "UPDATE outgoing SET preparation=X'FACE' WHERE id=?1",
        [operation],
    )?;
    std::fs::write(
        dir.path().join("deployment.toml"),
        format!(
            "version=1\n[treasury]\nid='{id}'\nstate_dir='state'\nkey_file='key'\nindexer_url_env='MISSING_INDEXER'\n[network]\nmode='tor'\n"
        ),
    )?;
    let args = [
        "recover",
        "--quarantine-source",
        "--operation-id",
        operation,
        "--config",
        "deployment.toml",
        "--network-config",
        "unavailable.toml",
    ];
    let run = || {
        resolve_in(
            dir.path(),
            &args,
            &[("X402_RESOLUTION_EXECUTE", "1")],
            false,
            true,
        )
    };
    assert_eq!(run()["result"]["error"], "state_in_use");
    drop(store);
    let result = run();
    assert_eq!(result["result"]["ok"]["executed"], true, "{result}");
    assert_eq!(result["default_install"], "ok");
    let store = Store::open(&state, &key, &id)?;
    assert!(!store.input_exclusions()?.unknown);
    assert_eq!(store.snapshot()?.0, 2);
    assert_eq!(&*store.prepared_bytes(operation)?, b"original transaction");
    assert_eq!(
        db.query_row(
            "SELECT hex(preparation) FROM outgoing WHERE id=?1",
            [operation],
            |row| row.get::<_, String>(0)
        )?,
        "FACE",
    );
    Ok(())
}

#[test]
fn removed_shielding_command_is_rejected_by_clap() {
    let error = WalletArgs::try_parse_from(["wallet", "shield-refunds", "--job-id", "unfunded"])
        .err()
        .unwrap();
    assert_eq!(error.kind(), clap::error::ErrorKind::InvalidSubcommand);
}

#[test]
fn supervised_sync_refuses_external_policy_before_reading_files_or_installing() {
    let dir = tempfile::tempdir().unwrap();
    let result = resolve_in(
        dir.path(),
        &[
            "sync",
            "--qualification-parent-stdin",
            "--config",
            "missing.toml",
            "--network-config",
            "also-missing.toml",
        ],
        &[("X402_RESOLUTION_EXECUTE", "1")],
        false,
        true,
    );
    assert_eq!(
        result["result"]["error"],
        "supervised wallet sync requires the network policy in its deployment configuration"
    );
    assert_eq!(result["default_install"], "ok");
    assert!(!dir.path().join("absent").exists());
}

#[test]
fn explicit_birthday_ignores_serving_and_network_configuration() {
    let dir = tempfile::tempdir().unwrap();
    config(dir.path(), "[servers_extra]\ninvalid=42");
    let result = resolved(
        dir.path(),
        &[
            "init",
            "--birthday",
            "1",
            "--config",
            "deployment.toml",
            "--network-config",
            "missing.toml",
        ],
    );
    assert_eq!(result["ok"]["birthday"], 1, "{result}");
    assert!(result["ok"]["indexer"].is_null());
    assert!(!dir.path().join("absent").exists());
}

#[tokio::test]
async fn only_missing_keys_allow_metadata_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let key = dir.path().join("key");
    drop(crate::rotation::store::Store::create(&state, &key, 1, b"invalid SDK snapshot").unwrap());
    show_status(state.clone(), dir.path().join("absent"), None, false, false)
        .await
        .unwrap();
    assert!(
        show_status(state.clone(), key.clone(), None, false, false)
            .await
            .is_err()
    );
    std::fs::write(&key, [42; 32]).unwrap();
    assert!(
        show_status(state.clone(), key.clone(), None, false, false)
            .await
            .is_err()
    );
    show_status(state, key, None, true, false).await.unwrap();
}

#[tokio::test]
async fn recovery_uses_the_resolved_deployment_after_the_file_changes() {
    if crate::test_log_capture::run_in_child(
        "wallet_cli::resolution_tests::recovery_uses_the_resolved_deployment_after_the_file_changes",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deployment.toml");
    std::fs::write(&path,"version=1\n[treasury]\nstate_dir='absent'\n[servers.api]\nlisten='broken'\nsources=42\n[sources.api]\nsend_tools=42\n").unwrap();
    let args =
        WalletArgs::try_parse_from(["wallet", "recover", "--config", path.to_str().unwrap()])
            .unwrap();
    let Command::Recover { meta_config } = resolve_args(args).unwrap() else {
        panic!("expected online recovery")
    };
    std::fs::write(&path, "invalid = [").unwrap();
    let error = recover_funding(
        meta_config.value,
        crate::rotation::store::TreasuryNetwork::Mainnet,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind),
        Some(std::io::ErrorKind::NotFound)
    );
    assert!(!dir.path().join("absent").exists());
}

#[test]
fn only_retry_authority_needs_valid_funding_and_wallet_definitions() {
    let dir = tempfile::tempdir().unwrap();
    let write_and_check = |toml: &str, recover_ok: bool| {
        std::fs::write(dir.path().join("deployment.toml"), toml).unwrap();
        for command in ["reconcile", "recover-expired"] {
            let result = resolve_in(
                dir.path(),
                &[
                    command,
                    "--operation-id",
                    "unfunded",
                    "--config",
                    "deployment.toml",
                ],
                &[],
                false,
                true,
            );
            assert!(result["result"]["ok"].is_object(), "{result}");
        }
        let result = resolve_in(
            dir.path(),
            &["recover", "--config", "deployment.toml"],
            &[],
            false,
            true,
        );
        if recover_ok {
            assert!(result["result"]["ok"].is_object(), "{result}");
        } else {
            assert!(result["result"]["error"].is_string(), "{result}");
        }
        assert!(!dir.path().join("absent").exists());
    };
    write_and_check(
        "version=1\n[funding]\nauto_fund='bad'\n[treasury]\nstate_dir='absent'\n",
        false,
    );
    for invalid in [
        "[wallets.broken]\nmode='bad'",
        "wallets=false",
        "wallet_templates=false",
        "servers=false",
        "sources=false",
    ] {
        // Without retry authority, recover ignores inactive serving sections.
        for funding in ["", "[funding]\nauto_fund=false\n"] {
            write_and_check(
                &format!("version=1\n{invalid}\n{funding}[treasury]\nstate_dir='absent'\n"),
                true,
            );
        }
        // When automatic funding is enabled, recover requires valid bindings.
        write_and_check(
            &format!(
                "version=1\n{invalid}\n[funding]\nauto_fund=true\n[treasury]\nstate_dir='absent'\n"
            ),
            false,
        );
    }
}

#[test]
fn status_all_flag_parses_and_conflicts_with_json() {
    let parsed = WalletArgs::try_parse_from(["wallet", "status", "--all"]).unwrap();
    assert!(matches!(
        parsed.command,
        Action::Status {
            json: false,
            all: true
        }
    ));
    let conflict = WalletArgs::try_parse_from(["wallet", "status", "--all", "--json"]);
    assert!(conflict.is_err());
    assert_eq!(
        conflict.err().unwrap().kind(),
        clap::error::ErrorKind::ArgumentConflict
    );
}
