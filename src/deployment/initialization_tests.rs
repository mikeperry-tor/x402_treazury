use super::*;
use crate::rotation::restriction::FundingRestriction;
use std::sync::atomic::{AtomicU16, Ordering};

/// Pick a free localhost port outside Linux (32768..60999) and macOS
/// (49152..65535) ephemeral ranges so parallel `127.0.0.1:0` tests cannot
/// reclaim the address during drop-and-rebind assertions.
pub(super) async fn non_ephemeral_address() -> SocketAddr {
    const BASE: u16 = 20_000;
    const SPAN: u16 = 9_000;
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let seed = (std::process::id() as u16).wrapping_mul(137) % SPAN;
    for _ in 0..SPAN {
        let offset = NEXT.fetch_add(1, Ordering::Relaxed) % SPAN;
        let port = BASE + (seed + offset) % SPAN;
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        if TcpListener::bind(address).await.is_ok() {
            return address;
        }
    }
    panic!(
        "no free non-ephemeral localhost port found in {BASE}..{}",
        BASE + SPAN
    );
}

const SEED: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

pub(super) fn managed_config() -> String {
    r#"version=1
[treasury]
state_dir='state'
key_file='key'
indexer_url_env='INDEXER'
submission_url_env='SUBMIT'
[funding]
auto_fund=false
base_rpc_url_env='BASE'
base_rpc_fallback_url_envs=[]
[wallets.selected]
mode='zcash_rotation'
max_api_payment_usdc='5'
reserves={small={funding_amount_usdc='5'}}
[wallets.unselected]
mode='zcash_rotation'
max_api_payment_usdc='5'
reserves={small={funding_amount_usdc='5'}}
[sources.api]
spec='spec.json'
base_url='https://127.0.0.1:1'
[servers.one]
listen='127.0.0.1:0'
bearer_token_env='TOKEN'
wallet='selected'
sources=['api']
"#
    .into()
}
pub(super) fn env() -> BTreeMap<String, String> {
    [
        ("TOKEN", "fixture-token"),
        ("INDEXER", "http://127.0.0.1:1"),
        ("SUBMIT", "http://127.0.0.1:1"),
        ("BASE", "http://127.0.0.1:1"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect()
}
pub(super) fn write_spec(dir: &Path) {
    std::fs::write(
        dir.join("spec.json"),
        r#"{"operations":[{"method":"GET","path":"/read"}]}"#,
    )
    .unwrap();
}

async fn reopen(state: &Path, key: &Path, id: &str) -> crate::treasury::Treasury {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match crate::treasury::Treasury::open(state.to_owned(), key.to_owned(), id.to_owned())
                .await
            {
                Ok(owner) => return owner,
                Err(error) if error.to_string().contains("state_in_use") => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("unexpected reopen failure: {error:#}"),
            }
        }
    })
    .await
    .expect("initialization retained treasury ownership")
}

#[tokio::test]
async fn reserve_diagnostics_follow_resolved_managed_startup_only() {
    if crate::test_log_capture::run_in_child(
        "deployment::initialization_tests::reserve_diagnostics_follow_resolved_managed_startup_only",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::rotation::store::Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"unavailable SDK fixture",
    )
    .unwrap();
    drop(store);
    write_spec(dir.path());
    let path = dir.path().join("deployment.toml");
    let fixed = "max_api_payment_usdc='5'\nreserves={small={funding_amount_usdc='5'}}";
    let text = managed_config()
        .replacen(fixed, "max_api_payment_usdc='4'", 1)
        .replacen(
            fixed,
            "max_api_payment_usdc='7'\nreserves={small={funding_amount_usdc='2'},large={}}",
            1,
        );
    std::fs::write(&path, text).unwrap();

    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(log.reopen().unwrap())
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    Deployment::show_config(&path).await.unwrap();
    let deployment = Deployment::load(&path).await.unwrap();
    let before = std::fs::read_to_string(log.path()).unwrap();
    assert!(!before.contains("explicit_small_reserve"));
    assert!(!before.contains("payment_cap_above_reserve_ceiling"));
    let initialized = deployment
        .initialize_wallets_mode(
            &env(),
            FundingRestriction::Ordinary,
            None,
            &BTreeSet::new(),
            true,
        )
        .await
        .unwrap();
    initialized.shutdown().await.unwrap();
    let output = std::fs::read_to_string(log.path()).unwrap();
    let explicit: Vec<_> = output
        .lines()
        .filter(|line| line.contains("explicit_small_reserve"))
        .collect();
    assert_eq!(explicit.len(), 1);
    assert!(explicit[0].contains(r#"wallet="unselected""#));
    let warnings: Vec<_> = output
        .lines()
        .filter(|line| line.contains("payment_cap_above_reserve_ceiling"))
        .collect();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("payment_cap_atomic=4000000"));
    assert!(warnings[0].contains("reserve_ceiling_atomic=3000000"));
}

#[tokio::test]
async fn serving_preflight_rejects_credentials_and_providers_before_state_or_requests() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let listener = crate::test_tls::listener().await;
    let url = format!("https://{}/spec", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(move || {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            "unexpected request"
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for missing_token in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deployment.toml");
        let config = managed_config().replace("spec='spec.json'", &format!("spec='{url}'"));
        // Lexically later invalid provider must also fail in preflight, before
        // the valid remote source has a chance to perform catalog I/O.
        let config = format!("{config}\n[sources.z_invalid]\nextends='missing-provider.toml'\n");
        std::fs::write(&path, config).unwrap();
        let mut env = env();
        if missing_token {
            env.remove("TOKEN");
        }
        let error = match Deployment::load_for_serving_with_relay_and_network(
            &path,
            &env,
            FundingRestriction::Ordinary,
            None,
        )
        .await
        {
            Ok(_) => panic!("invalid preflight accepted"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            error.contains(if missing_token {
                "TOKEN"
            } else {
                "No such file or directory"
            }),
            "{error}"
        );
        assert!(!dir.path().join("state").exists());
        assert!(!dir.path().join("key").exists());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    task.abort();
}

#[tokio::test]
async fn selected_static_initialization_intersects_effective_dynamic_and_relay_wallets() {
    let dir = tempfile::tempdir().unwrap();
    write_spec(dir.path());
    let path = dir.path().join("deployment.toml");
    let mut config = String::from("version=1\n");
    for name in ["overridden", "effective", "dynamic", "relay", "unused"] {
        config.push_str(&format!(
            "[wallets.{name}]\nmode='static'\nprivate_key_env='{name}'\n"
        ));
    }
    config.push_str(
        r#"
[sources.api]
spec='spec.json'
base_url='https://127.0.0.1:1'
wallet='effective'
[servers.api]
listen='127.0.0.1:0'
bearer_token_env='TOKEN'
wallet='overridden'
sources=['api']
[servers.dynamic]
listen='127.0.0.1:0'
bearer_token_env='TOKEN'
provider_management_remote=true
wallet='dynamic'
sources=[]
"#,
    );
    std::fs::write(&path, config).unwrap();
    let deployment = Deployment::load(&path).await.unwrap();
    let relays = BTreeSet::from(["relay".to_owned()]);
    for names in [
        vec!["effective", "dynamic", "relay"],
        vec!["dynamic", "relay"],
        vec!["unused"],
    ] {
        let only: BTreeSet<_> = names.iter().map(|n| (*n).to_owned()).collect();
        let env: BTreeMap<_, _> = names
            .iter()
            .filter(|n| **n != "unused")
            .map(|n| ((*n).to_owned(), format!("{:064x}", 1)))
            .collect();
        let initialized = deployment
            .initialize_wallets(
                &env,
                FundingRestriction::DenyNewFunding,
                Some(&only),
                &relays,
            )
            .await
            .unwrap();
        let expected: BTreeSet<_> = only.into_iter().filter(|n| n != "unused").collect();
        assert_eq!(
            initialized.wallets.keys().cloned().collect::<BTreeSet<_>>(),
            expected
        );
        assert!(matches!(initialized.runtime, ManagedRuntime::None));
        assert!(initialized.managed_pools.is_empty());
        initialized.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn late_static_wallet_help_uses_bootstrap_metadata_after_catalog_initialization() {
    use crate::discovery_relay::{self, document};
    use crate::network::acquisition::{Failure, FallbackPolicy};
    use crate::rotation::store::AllocationKind;
    let dir = tempfile::tempdir().unwrap();
    let owner = crate::treasury::Treasury::create(
        dir.path().join("state"),
        dir.path().join("key"),
        2_000_000,
        Some(zeroize::Zeroizing::new(SEED.into())),
    )
    .await
    .unwrap();
    let expected = owner
        .store_handle()
        .call(|s| {
            let pool = s.ensure_capacity_group(
                "unselected",
                &crate::rotation::test_capacity::small_reserve("5"),
                Some(alloy_primitives::U256::from(5_000_000)),
                0,
            )?;
            let id = s
                .allocate_capacity_kind(&pool, AllocationKind::Small, true)?
                .unwrap();
            let job = s.funding_job(&id)?.unwrap();
            s.record_credit(&job.wallet_id, "1000000", "fixture", 100)?;
            Ok(job.recipient.to_ascii_lowercase())
        })
        .await
        .unwrap();
    owner.close().await.unwrap();
    write_spec(dir.path());
    let path = dir.path().join("deployment.toml");
    let provider = Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/curl/provider.toml");
    std::fs::write(&path, format!("{}\n[wallets.late]\nmode='static'\nprivate_key_env='LATE'\n[wallet_bootstrap]\nbootstrap_group='unselected'\ndeferred_groups=['selected']\n[relay_fallback]\nrelays.GET=['{}']\n",
        managed_config().replace("spec='spec.json'", "spec='spec.json'\nwallet='late'"), provider.display())).unwrap();
    let mut env = env();
    env.insert("LATE".into(), format!("{:064x}", 7));
    let mut deployment =
        Deployment::load_for_serving_with_relay(&path, &env, FundingRestriction::Ordinary)
            .await
            .unwrap();
    assert!(
        !deployment
            .initialized
            .as_ref()
            .unwrap()
            .wallets
            .contains_key("late")
    );
    deployment
        .complete_reused_wallets(&env, FundingRestriction::Ordinary)
        .await
        .unwrap();
    let initialized = deployment.initialized.take().unwrap();
    let (client, _) = initialized.wallets["late"].pin_document_authority();
    assert!(client.shares_profile_with(&initialized.wallets["unselected"]));
    assert!(!initialized.wallets["late"].shares_profile_with(&initialized.wallets["unselected"]));
    let target = "https://example.com/help";
    let (relay, calls, task) = discovery_relay::tests::fixture(serde_json::json!({"url":target,"method":"GET","statusCode":200,"headers":{},"body":"help","redirectChain":[],"error":null}),false,false).await;
    let client = client.with_document_relay(Some(discovery_relay::tests::search_relay(&relay)));
    let options = document::Options::new(
        target,
        crate::network::IsolationId::discovery(target).unwrap(),
        4096,
        "max_help_bytes",
    );
    document::fallback(
        &client,
        &options,
        Failure::status(
            anyhow::anyhow!("fixture origin failed"),
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            &Default::default(),
            FallbackPolicy::BlockingFailures,
        ),
    )
    .await
    .unwrap();
    assert_eq!(calls.payers.lock().unwrap().as_slice(), &[expected]);
    relay.drain().await;
    task.abort();
    drop((client, relay, deployment));
    initialized.shutdown().await.unwrap();
}

#[tokio::test]
async fn managed_initialization_restricts_before_selected_pool_setup_and_releases_owner() {
    for (auto_fund, restriction) in [
        (false, FundingRestriction::Ordinary),
        (true, FundingRestriction::DenyNewFunding),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let owner = crate::treasury::Treasury::create(
            state.clone(),
            key.clone(),
            2_000_000,
            Some(zeroize::Zeroizing::new(SEED.into())),
        )
        .await
        .unwrap();
        let id = owner.status().await.unwrap().treasury_id;
        owner.close().await.unwrap();
        write_spec(dir.path());
        let path = dir.path().join("deployment.toml");
        std::fs::write(
            &path,
            managed_config().replace("auto_fund=false", &format!("auto_fund={auto_fund}")),
        )
        .unwrap();
        let deployment = Deployment::load(&path).await.unwrap();
        let only = BTreeSet::from(["selected".to_owned()]);
        for _ in 0..2 {
            let initialized = deployment
                .initialize_wallets(&env(), restriction, Some(&only), &BTreeSet::new())
                .await
                .unwrap();
            assert_eq!(
                initialized.wallets.keys().cloned().collect::<BTreeSet<_>>(),
                only
            );
            assert_eq!(initialized.managed_pools.len(), 1);
            assert!(initialized.runtime.funding_available());
            let status = initialized
                .runtime
                .store()
                .unwrap()
                .call(|s| s.status())
                .await
                .unwrap();
            assert_eq!(status.pools.len(), 1);
            assert_eq!(status.pools[0].name, "selected");
            assert!(
                status.pools[0].addresses.is_empty(),
                "restriction precedes reserve allocation"
            );
            assert!(status.funding_jobs.is_empty());
            initialized.shutdown().await.unwrap();
            let reopened = reopen(&state, &key, &id).await;
            assert_eq!(reopened.status().await.unwrap().pools[0].name, "selected");
            reopened.close().await.unwrap();
        }
    }
}

#[tokio::test]
async fn relay_method_bootstrap_validates_all_local_entries_before_network_or_wallet_io() {
    let dir = tempfile::tempdir().unwrap();
    let declaring = dir.path().join("deployment.toml");
    let network = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote = format!("https://{}/schema", network.local_addr().unwrap());
    let document = serde_json::json!({"openapi":"3.0.0","paths":{"/curl":{"post":{"operationId":"curl","responses":{"200":{"description":"complete"}}}}}});
    std::fs::write(
        dir.path().join("local.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    let provider = |format: &str, spec: &str, filters: &str| {
        format!(
            "spec='{spec}'\nbase_url='https://relay.example.com'\nhelp_url='{remote}'\n{format}\n{filters}\n"
        )
    };
    std::fs::write(
        dir.path().join("valid.toml"),
        provider("relay_format='curl'", "local.json", ""),
    )
    .unwrap();
    let valid: crate::discovery_relay::Policy =
        toml::from_str("[relays]\nGET=['valid.toml']").unwrap();
    crate::discovery_relay::SearchRelay::load(&valid, &declaring)
        .await
        .unwrap();
    for (metadata, spec, filters) in [
        ("", "local.json", ""),
        ("relay_format='unsupported'", "local.json", ""),
        ("relay_format='agproxy'", "local.json", ""),
        ("relay_format='readfetch'", "local.json", ""),
        (
            "relay_format='curl'",
            "local.json",
            "exclude_operations=['POST /curl']",
        ),
        ("relay_format='curl'", remote.as_str(), ""),
    ] {
        std::fs::write(
            dir.path().join("bad.toml"),
            provider(metadata, spec, filters),
        )
        .unwrap();
        // A valid GET entry must not hide an invalid entry authored for another method.
        let policy: crate::discovery_relay::Policy =
            toml::from_str("[relays]\nGET=['valid.toml']\nHEAD=['bad.toml']").unwrap();
        assert!(
            crate::discovery_relay::SearchRelay::load(&policy, &declaring)
                .await
                .is_err(),
            "{metadata} {spec} {filters}"
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(20), network.accept())
            .await
            .is_err(),
        "local bootstrap must not fetch schema, help or pricing"
    );
    assert!(!dir.path().join("state").exists());
}

#[tokio::test]
async fn relay_setup_preflight_failure_leaves_treasury_unmodified_without_allocations() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let key = dir.path().join("key");
    let owner = crate::treasury::Treasury::create(
        state.clone(),
        key.clone(),
        2_000_000,
        Some(zeroize::Zeroizing::new(SEED.into())),
    )
    .await
    .unwrap();
    let id = owner.status().await.unwrap().treasury_id;
    owner.close().await.unwrap();
    write_spec(dir.path());
    let path = dir.path().join("deployment.toml");
    std::fs::write(
        &path,
        format!(
            "{}\n[relay_fallback]\nrelays.GET=['missing-relay.toml']\nwallet='selected'\nsource_discovery=false\n",
            managed_config()
        ),
    )
    .unwrap();
    // Static relay bootstrap must run before state even when runtime search is
    // disabled; search enablement is not a bootstrap-validation prerequisite.
    let error = match Deployment::load_for_serving_with_relay(
        &path,
        &env(),
        FundingRestriction::DenyNewFunding,
    )
    .await
    {
        Ok(_) => panic!("missing relay provider accepted"),
        Err(error) => format!("{error:#}"),
    };
    assert!(error.contains("No such file or directory"), "{error}");
    // Local relay bootstrap rejects before any treasury or pool initialization.
    let owner = reopen(&state, &key, &id).await;
    let status = owner.status().await.unwrap();
    assert_eq!(status.treasury_id, id);
    assert!(status.pools.is_empty());
    assert!(status.pools.iter().all(|p| p.addresses.is_empty()));
    assert!(status.funding_jobs.is_empty());
    owner.close().await.unwrap();
}

#[tokio::test]
async fn managed_connection_preflight_fails_before_opening_missing_state() {
    let dir = tempfile::tempdir().unwrap();
    write_spec(dir.path());
    let path = dir.path().join("deployment.toml");
    std::fs::write(
        &path,
        managed_config().replace("[funding]", "[funding]\nnear_api_key_env='NEAR'"),
    )
    .unwrap();
    let deployment = Deployment::load(&path).await.unwrap();
    for missing in ["INDEXER", "SUBMIT", "BASE", "NEAR"] {
        let mut env = env();
        env.insert("NEAR".into(), "unfunded-test-key".into());
        env.remove(missing);
        let error = match deployment
            .initialize_wallets(&env, FundingRestriction::Ordinary, None, &BTreeSet::new())
            .await
        {
            Ok(_) => panic!("missing {missing} accepted"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            error.contains(if missing == "BASE" {
                "Base RPC"
            } else {
                missing
            }),
            "{missing}: {error}"
        );
        assert!(!dir.path().join("state").exists());
        assert!(!dir.path().join("key").exists());
    }
}

#[tokio::test]
async fn binding_completes_only_effective_static_payers_from_reused_relay_initialization() {
    for missing_effective in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        write_spec(dir.path());
        let path = dir.path().join("deployment.toml");
        let mut config = String::from("version=1\n");
        for name in ["overridden", "effective", "relay", "unused"] {
            config.push_str(&format!(
                "[wallets.{name}]\nmode='static'\nprivate_key_env='{name}'\n"
            ));
        }
        let listen = non_ephemeral_address().await;
        config.push_str(&format!(
            "[sources.api]\nspec='spec.json'\nbase_url='https://127.0.0.1:1'\nwallet='effective'\n[servers.api]\nlisten='{listen}'\nbearer_token_env='TOKEN'\nwallet='overridden'\nsources=['api']\n"
        ));
        std::fs::write(&path, config).unwrap();
        let mut deployment = Deployment::load(&path).await.unwrap();
        let selected = BTreeSet::from(["relay".to_owned()]);
        let mut env = BTreeMap::from([
            ("relay".to_owned(), format!("{:064x}", 1)),
            ("TOKEN".to_owned(), "fixture-token".to_owned()),
        ]);
        let initialized = deployment
            .initialize_wallets(
                &env,
                FundingRestriction::Ordinary,
                Some(&selected),
                &selected,
            )
            .await
            .unwrap();
        assert_eq!(
            initialized.wallets.keys().cloned().collect::<BTreeSet<_>>(),
            selected
        );
        deployment.initialized = Some(initialized);
        // Reuse must not read the already-initialized relay key again.
        env.remove("relay");
        if !missing_effective {
            env.insert("effective".into(), format!("{:064x}", 2));
        }
        match deployment.bind(&env).await {
            Ok(running) => {
                assert!(!missing_effective);
                assert_eq!(running.addresses().len(), 1);
                let address = running.addresses()[0].1;
                drop(running);
                TcpListener::bind(address).await.unwrap();
            }
            Err(error) => {
                assert!(missing_effective);
                assert!(format!("{error:#}").contains("effective"), "{error:#}");
            }
        }
        assert!(!dir.path().join("state").exists());
    }
}

#[tokio::test]
async fn binding_restricts_reused_managed_owner_and_socket_failure_releases_it() {
    for fail_bind in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let owner = crate::treasury::Treasury::create(
            state.clone(),
            key.clone(),
            2_000_000,
            Some(zeroize::Zeroizing::new(SEED.into())),
        )
        .await
        .unwrap();
        let id = owner.status().await.unwrap().treasury_id;
        owner.close().await.unwrap();
        write_spec(dir.path());
        let path = dir.path().join("deployment.toml");
        let listen = non_ephemeral_address().await;
        let config = managed_config()
            .replace("auto_fund=false", "auto_fund=true")
            .replace("listen='127.0.0.1:0'", &format!("listen='{listen}'"));
        std::fs::write(&path, config).unwrap();
        let mut deployment = Deployment::load(&path).await.unwrap();
        let initialized = deployment
            .initialize_wallets(&env(), FundingRestriction::Ordinary, None, &BTreeSet::new())
            .await
            .unwrap();
        let status = initialized
            .runtime
            .store()
            .unwrap()
            .call(|s| s.status())
            .await
            .unwrap();
        assert!(status.funding_jobs.is_empty());
        assert!(status.pools.iter().all(|pool| pool.addresses.is_empty()));
        initialized
            .runtime
            .store()
            .unwrap()
            .call(|store| store.require_preparation_available())
            .await
            .unwrap();
        deployment.initialized = Some(initialized);
        // Fail after owner reuse/restriction, rather than relying on a namespace
        // error that strict loading now rejects before wallet initialization.
        let occupied = if fail_bind {
            let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
            deployment.listeners.get_mut("one").unwrap().listen = socket.local_addr().unwrap();
            Some(socket)
        } else {
            None
        };
        match tokio::time::timeout(
            Duration::from_secs(5),
            deployment.bind_restricted(&env(), FundingRestriction::DenyNewFunding),
        )
        .await
        .expect("bind rollback must release announcement and wallet ownership")
        {
            Ok(mut running) => {
                assert!(!fail_bind);
                let ManagedRuntime::Treasury(treasury) =
                    std::mem::replace(&mut running.runtime, ManagedRuntime::None)
                else {
                    panic!("treasury runtime required")
                };
                let TreasuryRuntime {
                    owner,
                    funding,
                    direct,
                } = *treasury;
                drop(direct);
                drop(funding);
                let after = owner
                    .store_handle()
                    .call(|store| {
                        Ok(store
                            .require_preparation_available()
                            .unwrap_err()
                            .to_string())
                    })
                    .await
                    .unwrap();
                assert!(after.contains("qualification_funding_denied"), "{after}");
                let current = owner.status().await.unwrap();
                assert!(current.funding_jobs.is_empty());
                assert!(current.pools.iter().all(|pool| pool.addresses.is_empty()));
                let address = running.addresses()[0].1;
                drop(running);
                owner.close().await.unwrap();
                TcpListener::bind(address).await.unwrap();
            }
            Err(error) => {
                assert!(fail_bind, "{error:#}");
                assert!(
                    format!("{error:#}").contains("server one: cannot bind"),
                    "{error:#}"
                );
            }
        }
        drop(occupied);
        let owner = reopen(&state, &key, &id).await;
        let current = owner.status().await.unwrap();
        assert!(current.funding_jobs.is_empty());
        assert!(current.pools.iter().all(|pool| pool.addresses.is_empty()));
        owner.close().await.unwrap();
    }
}

#[tokio::test]
async fn ordinary_no_relay_serving_binds_without_bootstrap_or_payment_io() {
    for fail_second_bind in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let owner = crate::treasury::Treasury::create(
            state.clone(),
            key.clone(),
            2_000_000,
            Some(zeroize::Zeroizing::new(SEED.into())),
        )
        .await
        .unwrap();
        let id = owner.status().await.unwrap().treasury_id;
        owner.close().await.unwrap();
        write_spec(dir.path());
        let first_address = non_ephemeral_address().await;
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut provider = crate::test_tls::listener().await;
        let provider_url = format!("https://{}", provider.local_addr().unwrap());
        let mut config = managed_config()
            .replace("auto_fund=false", "auto_fund=true")
            .replace("listen='127.0.0.1:0'", &format!("listen='{first_address}'"))
            .replace("https://127.0.0.1:1", &provider_url);
        if fail_second_bind {
            config.push_str(&format!("\n[servers.two]\nlisten='{}'\nbearer_token_env='TOKEN'\nwallet='selected'\nsources=['api']\n", occupied.local_addr().unwrap()));
        }
        let path = dir.path().join("deployment.toml");
        std::fs::write(&path, config).unwrap();
        let deployment = tokio::time::timeout(
            Duration::from_secs(10),
            Deployment::load_for_serving_with_relay(&path, &env(), FundingRestriction::Ordinary),
        )
        .await
        .expect("ordinary loading waited for funding")
        .unwrap();
        assert!(deployment.initialized.is_none());
        let opened = reopen(&state, &key, &id).await;
        assert!(opened.status().await.unwrap().funding_jobs.is_empty());
        opened.close().await.unwrap();
        match deployment.bind(&env()).await {
            Ok(mut running) => {
                assert!(!fail_second_bind);
                assert!(running.runtime.funding_available());
                let payer = PaidClient::managed(running.managed_pools[0].clone());
                let error = tokio::time::timeout(
                    Duration::from_secs(2),
                    payer.execute(crate::catalog::RoutedRequest {
                        json_media_type: None,
                        headers: Default::default(),
                        method: "GET".into(),
                        url: provider_url,
                        query: Default::default(),
                        body: None,
                    }),
                )
                .await
                .expect("empty pool waited for funding")
                .unwrap_err();
                assert!(
                    matches!(
                        error.downcast_ref::<crate::rotation::error::AdmissionError>(),
                        Some(crate::rotation::error::AdmissionError::WalletNotReady(_))
                    ),
                    "{error:#}"
                );
                drop(payer);
                let ManagedRuntime::Treasury(treasury) =
                    std::mem::replace(&mut running.runtime, ManagedRuntime::None)
                else {
                    panic!("treasury runtime required")
                };
                let TreasuryRuntime {
                    owner,
                    funding,
                    direct,
                } = *treasury;
                drop(direct);
                drop(funding);
                drop(running);
                owner.close().await.unwrap();
            }
            Err(error) => {
                assert!(fail_second_bind, "{error:#}");
                assert!(format!("{error:#}").contains("server two"), "{error:#}");
            }
        }
        TcpListener::bind(first_address).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), provider.accept())
                .await
                .is_err(),
            "unready managed payer contacted provider"
        );
        let owner = crate::treasury::Treasury::open(state.clone(), key.clone(), id.clone())
            .await
            .expect("bind rollback must release ownership before returning");
        let status = owner.status().await.unwrap();
        assert!(status.funding_jobs.is_empty());
        assert!(status.pools.iter().all(|p| p.addresses.is_empty()));
        owner.close().await.unwrap();
    }
}

#[tokio::test]
async fn enabled_relay_binds_empty_managed_pool_without_starting_funding_or_provider_io() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let key = dir.path().join("key");
    let owner = crate::treasury::Treasury::create(
        state.clone(),
        key.clone(),
        2_000_000,
        Some(zeroize::Zeroizing::new(SEED.into())),
    )
    .await
    .unwrap();
    let id = owner.status().await.unwrap().treasury_id;
    owner.close().await.unwrap();
    write_spec(dir.path());
    let mut provider = crate::test_tls::listener().await;
    let provider_url = format!("https://{}", provider.local_addr().unwrap());
    let relay_provider = Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/curl/provider.toml");
    let config = format!(
        "{}\n[relay_fallback]\nrelays.GET=['{}']\nwallet='selected'\n",
        managed_config()
            .replace("auto_fund=false", "auto_fund=true")
            .replace("https://127.0.0.1:1", &provider_url),
        relay_provider.display()
    );
    let path = dir.path().join("deployment.toml");
    std::fs::write(&path, config).unwrap();
    let deployment = tokio::time::timeout(
        Duration::from_secs(10),
        Deployment::load_for_serving_with_relay(&path, &env(), FundingRestriction::Ordinary),
    )
    .await
    .expect("relay load waited for funding")
    .unwrap();
    let initialized = deployment.initialized.as_ref().unwrap();
    assert!(initialized.runtime.funding_available());
    assert!(
        initialized
            .runtime
            .store()
            .unwrap()
            .call(|s| s.status())
            .await
            .unwrap()
            .funding_jobs
            .is_empty()
    );
    let mut running = deployment.bind(&env()).await.unwrap();
    let payer = PaidClient::managed(running.managed_pools[0].clone());
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        payer.execute(crate::catalog::RoutedRequest {
            json_media_type: None,
            headers: Default::default(),
            method: "GET".into(),
            url: provider_url,
            query: Default::default(),
            body: None,
        }),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<crate::rotation::error::AdmissionError>(),
        Some(crate::rotation::error::AdmissionError::WalletNotReady(_))
    ));
    drop(payer);
    let ManagedRuntime::Treasury(treasury) =
        std::mem::replace(&mut running.runtime, ManagedRuntime::None)
    else {
        panic!("treasury runtime required")
    };
    let TreasuryRuntime {
        owner,
        funding,
        direct,
    } = *treasury;
    drop(direct);
    drop(funding);
    let status = owner.status().await.unwrap();
    assert!(status.funding_jobs.is_empty());
    assert!(status.treasury_operations.is_empty());
    assert!(status.pools.iter().all(|pool| pool.addresses.is_empty()));
    drop(running);
    owner.close().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), provider.accept())
            .await
            .is_err()
    );
    let owner = crate::treasury::Treasury::open(state, key, id)
        .await
        .unwrap();
    owner.close().await.unwrap();
}

use axum::serve::Listener as _;
