//! Destination constraints for managed runs. Rebuild after execution to include
//! newly allocated wallets, using durable addresses rather than observed tokens.
use super::*;
use x402_treazury::{deployment::MetaConfig, rotation::assignment};
fn target(url: &str) -> Result<String> {
    let url = reqwest::Url::parse(url)?;
    ensure!(
        matches!(url.scheme(), "https" | "http"),
        "unsupported managed network URL"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "managed endpoint has embedded credentials"
    );
    let host = url
        .domain()
        .context("Tor identity target requires a remote hostname")?;
    Ok(format!(
        "{}:{}",
        host,
        url.port_or_known_default()
            .context("endpoint port missing")?
    )
    .to_ascii_lowercase())
}
fn infrastructure_discovery(
    map: &mut IdentityMap,
    context: &NetworkContext,
    url: &str,
) -> Result<()> {
    let origin = reqwest::Url::parse(url)?.origin().ascii_serialization();
    insert(
        map,
        context,
        IdentityKey::Discovery(origin.clone()),
        IsolationId::discovery(&origin)?,
        BTreeSet::from([target(url)?]),
        true,
    )
}
#[cfg(test)]
pub fn managed_map(
    m: &Manifest,
    snapshot: &Value,
    state: &std::path::Path,
    lookup: impl Fn(&str) -> Option<String>,
    payments: &[Value],
) -> Result<Identities> {
    managed_map_inner(
        m,
        snapshot,
        &store::status(
            state,
            x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&m.treasury_id),
        )?,
        lookup,
        payments,
        true,
    )
}
fn validate_assignments(
    m: &Manifest,
    inventory: &[Value],
    resolution: &assignment::Resolution,
) -> Result<()> {
    for listener in inventory {
        let server = listener["server"]
            .as_str()
            .context("listener name missing")?;
        let bindings = resolution
            .bindings
            .get(server)
            .context("listener has no resolved bindings")?;
        ensure!(
            serde_json::to_value(bindings)? == listener["wallet_bindings"],
            "snapshot inventory wallet bindings differ from production resolution"
        );
    }
    for pool in &m.start.pools {
        ensure!(
            resolution.wallets.get(pool).is_some_and(|w| w.managed()),
            "selected managed pool missing from resolved execution config"
        );
    }
    Ok(())
}

fn infrastructure_targets(
    map: &mut IdentityMap,
    context: &NetworkContext,
    config: &MetaConfig,
    treasury: &x402_treazury::rotation::config::TreasuryConfig,
    treasury_id: &str,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<BTreeSet<String>> {
    let funding = config.funding.as_ref().context("funding config missing")?;
    let indexer = target(&treasury.indexer_endpoint(lookup)?)?;
    let submission = target(&treasury.submission_endpoint(lookup)?)?;
    let mut wallet_targets = BTreeSet::new();
    for url in funding.base_rpc_urls(lookup)? {
        let destination = target(&url)?;
        wallet_targets.insert(destination.clone());
        infrastructure_discovery(map, context, &url)?;
    }
    // The public token catalog is fetched before a wallet-bound quote. It uses
    // the origin discovery identity, independently of destination EVM wallets.
    infrastructure_discovery(map, context, x402_treazury::rotation::near::ORIGIN)?;
    // NEAR quotes and status, ZEC submission and lookup all bind to the
    // destination EVM identity; historical pending operations may reconcile too.
    wallet_targets.extend([
        target(x402_treazury::rotation::near::ORIGIN)?,
        indexer.clone(),
        submission.clone(),
    ]);
    insert(
        map,
        context,
        IdentityKey::Treasury,
        IsolationId::treasury(treasury_id),
        BTreeSet::from([indexer, submission]),
        true,
    )?;
    map.get_mut(&IdentityKey::Treasury).unwrap().required = true;
    Ok(wallet_targets)
}

fn add_provider_targets(
    destinations: &mut BTreeSet<String>,
    snapshot: &Value,
    inventory: &[Value],
    resolution: &assignment::Resolution,
    pool_name: &str,
) -> Result<()> {
    for listener in inventory {
        let server = listener["server"]
            .as_str()
            .context("listener name missing")?;
        for tool in listener["tools"].as_array().context("tools missing")? {
            let source = tool["source"].as_str().context("tool source missing")?;
            let binding = resolution
                .bindings
                .get(server)
                .and_then(|b| b.get(source))
                .context("tool source has no resolved wallet binding")?;
            if binding.wallet != pool_name {
                continue;
            }
            if tool["help_url"].is_string() {
                continue;
            }
            destinations.insert(target(tool_url(snapshot, tool)?)?);
        }
    }
    Ok(())
}

fn reviewed_payment_url<'a>(
    m: &Manifest,
    snapshot: &'a Value,
    resolution: &assignment::Resolution,
    payment: &Value,
    pool_name: &str,
) -> Result<&'a str> {
    let case = m
        .cases
        .iter()
        .find(|c| payment["case"] == c.id)
        .context("payment case missing")?;
    ensure!(
        !case.unsigned
            && resolution
                .bindings
                .get(&case.server)
                .and_then(|b| b.get(&case.source))
                .is_some_and(|b| b.wallet == pool_name),
        "payment differs from reviewed wallet assignment"
    );
    let listener = snapshot["inventory"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["server"] == case.server)
        .context("case listener missing")?;
    let tool = listener["tools"]
        .as_array()
        .context("case tools missing")?
        .iter()
        .find(|t| t["name"] == case.tool && t["source"] == case.source)
        .context("case tool missing")?;
    ensure!(tool["help_url"].is_null(), "payment names a help tool");
    tool_url(snapshot, tool)
}

pub(super) fn managed_map_inner(
    m: &Manifest,
    snapshot: &Value,
    status: &store::Status,
    lookup: impl Fn(&str) -> Option<String>,
    payments: &[Value],
    fetched: bool,
) -> Result<Identities> {
    let mut map = discovery_catalogs(m, snapshot, fetched)?;
    ensure!(
        status.treasury_id == m.treasury_id,
        "identity export treasury mismatch"
    );
    // This is the actual execution config, not `config show` inspection JSON.
    // Resolve named/generated wallets through production assignment and check
    // the stored inventory against that resolution before granting any identity.
    let config: MetaConfig = x402_treazury::config_io::decode_json(&snapshot["deployment"])?;
    let resolution = assignment::resolve(&config)?;
    let context = NetworkContext::new(config.network.clone())?;
    let treasury = config
        .treasury
        .as_ref()
        .context("treasury config missing")?;
    let inventory = snapshot["inventory"]
        .as_array()
        .context("inventory missing")?;
    validate_assignments(m, inventory, &resolution)?;
    ensure!(
        treasury.id.is_empty() || treasury.id == status.treasury_id,
        "configured treasury differs from durable identity"
    );
    let wallet_targets = infrastructure_targets(
        &mut map,
        &context,
        &config,
        treasury,
        &status.treasury_id,
        &lookup,
    )?;
    for pool in &status.pools {
        let declared = resolution
            .wallets
            .get(&pool.name)
            .is_some_and(|w| w.managed());
        let mut destinations = if declared {
            wallet_targets.clone()
        } else {
            BTreeSet::new()
        };
        if declared {
            add_provider_targets(
                &mut destinations,
                snapshot,
                inventory,
                &resolution,
                &pool.name,
            )?;
        }
        for wallet in &pool.addresses {
            let label = IdentityKey::Evm(pool.name.clone(), wallet.id.clone());
            insert(
                &mut map,
                &context,
                label.clone(),
                IsolationId::evm(&wallet.address)?,
                destinations.clone(),
                declared,
            )?;
            for payment in payments.iter().filter(|p| p["wallet"] == wallet.id) {
                ensure!(
                    declared
                        && payment["pool"] == pool.id
                        && payment["address"]
                            .as_str()
                            .is_some_and(|a| a.eq_ignore_ascii_case(&wallet.address)),
                    "payment identity differs from durable wallet"
                );
                let url = reviewed_payment_url(m, snapshot, &resolution, payment, &pool.name)?;
                let entry = map.get_mut(&label).unwrap();
                entry.required = true;
                entry.required_targets.insert(target(url)?);
            }
        }
    }
    ensure!(
        payments.iter().all(|p| status
            .pools
            .iter()
            .any(|pool| pool.addresses.iter().any(|wallet| p["wallet"] == wallet.id))),
        "payment wallet absent from final identity export"
    );
    export(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_catalog_discovery_is_distinct_and_destination_constrained() {
        let context = NetworkContext::new(NetworkPolicy::default()).unwrap();
        let mut map = IdentityMap::new();
        let origin = x402_treazury::rotation::near::ORIGIN;
        infrastructure_discovery(&mut map, &context, origin).unwrap();
        infrastructure_discovery(&mut map, &context, &format!("{origin}/v0/tokens")).unwrap();
        assert_eq!(map.len(), 1);
        let identity = map.values().next().unwrap();
        let credentials = context.credentials(&IsolationId::discovery(origin).unwrap());
        assert_eq!(
            (&identity.user, &identity.password),
            (&credentials.0, &credentials.1)
        );
        assert_eq!(identity.kind, "discovery");
        assert!(identity.permitted);
        assert!(!identity.required);
        assert_eq!(identity.targets, BTreeSet::from([target(origin).unwrap()]));
        let wallet = context
            .credentials(&IsolationId::evm("0x0000000000000000000000000000000000000001").unwrap());
        assert_ne!(credentials, wallet);
        assert_ne!(
            credentials,
            context.credentials(&IsolationId::treasury("test"))
        );
        assert!(infrastructure_discovery(&mut map, &context, "https://127.0.0.1").is_err());
        assert!(infrastructure_discovery(&mut map, &context, "https://user@near.invalid").is_err());
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        state: std::path::PathBuf,
        manifest: Manifest,
        snapshot: Value,
        payment: Value,
        wallets: Vec<(String, String, String)>,
    }
    impl Fixture {
        fn new() -> Self {
            use serde_json::json;
            use x402_treazury::rotation::{
                config::{ReserveConfig, ReservesConfig},
                store::{AllocationKind, Store},
            };
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            let mut store = Store::create(
                &state,
                &dir.path().join("key"),
                1,
                b"unfunded-identity-fixture",
            )
            .unwrap();
            let reserves = ReservesConfig {
                small: ReserveConfig {
                    funding_amount_usdc: Some("2".into()),
                    min_funding_amount_usdc: None,
                    max_funding_amount_usdc: None,
                },
                large: None,
            };
            for name in ["pool", "historical"] {
                let pool = store
                    .ensure_capacity_group(
                        name,
                        &reserves,
                        Some(alloy_primitives::U256::from(20000)),
                        0,
                    )
                    .unwrap();
                store
                    .allocate_capacity_kind(&pool, AllocationKind::Small, true)
                    .unwrap();
            }
            let status = store.status().unwrap();
            let mut manifest = crate::tests::manifest();
            manifest.treasury_id = status.treasury_id.clone();
            let wallets = status
                .pools
                .iter()
                .flat_map(|p| {
                    p.addresses
                        .iter()
                        .map(|a| (p.name.clone(), a.id.clone(), a.address.clone()))
                })
                .collect();
            let pool = status.pools.iter().find(|p| p.name == "pool").unwrap();
            let payment = json!({"case":"call","pool":pool.id,"wallet":pool.addresses[0].id,"address":pool.addresses[0].address});
            drop(store);
            let config: MetaConfig = serde_json::from_value(json!({
                "version":1,"network":NetworkPolicy::default(),
                "treasury":{"id":manifest.treasury_id,"state_dir":state,
                    "indexer_url_env":"INDEXER","submission_url_env":"SUBMIT"},
                "funding":{"base_rpc_url_env":"BASE","base_rpc_fallback_url_envs":[]},
                "wallets":{"pool":{"mode":"zcash_rotation","reserves":{"small":{"funding_amount_usdc":"2"}},
                    "max_api_payment_usdc":"0.02"}},
                "sources":{"api":{"spec":"https://catalog.invalid/spec"},"other":{"spec":"local.json"}},
                "servers":{"main":{"listen":"127.0.0.1:0","bearer_token_env":"TOKEN","wallet":"pool","sources":["api","other"]}}
            })).unwrap();
            let resolution = assignment::resolve(&config).unwrap();
            let snapshot = json!({"deployment":config,
                "sources":{"api":{"settings":{"spec":"https://catalog.invalid/spec"},"base_url":"https://api.invalid"},
                    "other":{"settings":{"spec":"local.json"},"base_url":"https://other.invalid"}},
                "inventory":[{"server":"main","wallet_bindings":resolution.bindings["main"],"tools":[
                    {"source":"api","name":"api_read","path":"/read"},
                    {"source":"other","name":"other_read","path":"https://absolute.invalid:8443/read"},
                    {"source":"api","name":"api_help","path":"https://help.invalid/read","help_url":"https://help.invalid/read"}]}]});
            Self {
                _dir: dir,
                state,
                manifest,
                snapshot,
                payment,
                wallets,
            }
        }
        fn lookup(name: &str) -> Option<String> {
            match name {
                "INDEXER" => Some("https://indexer.invalid".into()),
                "SUBMIT" => Some("https://submit.invalid".into()),
                "BASE" => Some("https://base.invalid".into()),
                _ => None,
            }
        }
        fn map(&self, fetched: bool, payments: &[Value]) -> Result<Identities> {
            managed_map_inner(
                &self.manifest,
                &self.snapshot,
                &store::status(
                    &self.state,
                    x402_treazury::rotation::store::ExpectedIdentity::Unbound,
                )?,
                Self::lookup,
                payments,
                fetched,
            )
        }
    }

    #[test]
    fn identity_collision_rules_hold_for_both_modes() {
        let f = Fixture::new();
        let mut status = store::status(&f.state, store::ExpectedIdentity::Unbound).unwrap();
        let mut snapshot = f.snapshot.clone();
        snapshot["deployment"]["funding"] = Value::Null;
        let maps = |s: &store::Status| {
            [
                unsigned_map_catalogs(&f.manifest, &snapshot, s, false),
                managed_map_inner(&f.manifest, &f.snapshot, s, Fixture::lookup, &[], false),
            ]
        };
        let wallet = status.pools[0].addresses[0].clone();
        let original = maps(&status);
        status.pools[0].addresses.push(wallet.clone());
        for (expected, actual) in original.into_iter().zip(maps(&status)) {
            assert_eq!(
                serde_json::to_value(expected.unwrap()).unwrap(),
                serde_json::to_value(actual.unwrap()).unwrap()
            );
        }
        status.pools[0]
            .addresses
            .last_mut()
            .unwrap()
            .id
            .push_str("_alias");
        for result in maps(&status) {
            assert!(result.is_err());
        }
        let changed = status.pools[0].addresses.last_mut().unwrap();
        changed.id = wallet.id;
        changed.address = format!("0x{:040x}", 789);
        for result in maps(&status) {
            assert!(result.is_err());
        }
    }
    #[test]
    fn lonestar_payment_requires_the_rates_host_and_keeps_the_gateway_for_discovery() {
        let mut f = Fixture::new();
        use_lonestar_rates(&mut f.manifest, &mut f.snapshot);
        let map = for_interval(
            &f.manifest,
            &f.snapshot,
            &f.state,
            Fixture::lookup,
            std::slice::from_ref(&f.payment),
            false,
        )
        .unwrap();
        let id = f.payment["wallet"].as_str().unwrap();
        let payer = &map[&format!("evm_pool_{id}")];
        let gateway = &map[&format!("discovery_{}", files::hash("https://lonestaroracle.xyz"))];
        assert!(!gateway.required && gateway.targets.contains("lonestaroracle.xyz:443"));
        assert!(!payer.targets.contains("lonestaroracle.xyz:443"));
        assert!(payer.targets.contains("rates.lonestaroracle.xyz:443"));
        assert_eq!(
            payer.required_targets,
            BTreeSet::from(["rates.lonestaroracle.xyz:443".into()])
        );
        let treasury = &map["treasury"];
        let streams = |destination: &str| {
            vec![
                format!(
                    "650 STREAM 1 NEW 0 indexer.invalid:443 SOCKS_USERNAME=\"{}\" SOCKS_PASSWORD=\"{}\"",
                    treasury.user, treasury.password
                ),
                "650 STREAM 1 SUCCEEDED 1 192.0.2.1:443".into(),
                format!(
                    "650 STREAM 2 NEW 0 {destination} SOCKS_USERNAME=\"{}\" SOCKS_PASSWORD=\"{}\"",
                    payer.user, payer.password
                ),
                "650 STREAM 2 SUCCEEDED 2 192.0.2.2:443".into(),
            ]
        };
        crate::tor::audit::verify(&map, &streams("rates.lonestaroracle.xyz:443")).unwrap();
        for host in ["lonestaroracle.xyz:443", "base.invalid:443"] {
            assert!(crate::tor::audit::verify(&map, &streams(host)).is_err());
        }
    }

    #[test]
    fn managed_mapping_preserves_exact_destinations_and_historical_prohibition() {
        let f = Fixture::new();
        let before = serde_json::to_value(
            x402_treazury::rotation::store::status(
                &f.state,
                x402_treazury::rotation::store::ExpectedIdentity::Unbound,
            )
            .unwrap(),
        )
        .unwrap();
        let context = NetworkContext::new(NetworkPolicy::default()).unwrap();
        for fetched in [false, true] {
            let map = f
                .map(fetched, &[f.payment.clone(), f.payment.clone()])
                .unwrap();
            let catalog = &map[&format!("discovery_{}", files::hash("https://catalog.invalid"))];
            assert_eq!(catalog.required, fetched);
            assert_eq!(
                catalog.targets,
                BTreeSet::from(["catalog.invalid:443".into()])
            );
            assert!(map["treasury"].required);
            assert_eq!(
                map["treasury"].targets,
                BTreeSet::from(["indexer.invalid:443".into(), "submit.invalid:443".into()])
            );
            for (pool, id, address) in &f.wallets {
                let entry = &map[&format!("evm_{pool}_{id}")];
                let credentials = context.credentials(&IsolationId::evm(address).unwrap());
                assert!(entry.user == credentials.0 && entry.password == credentials.1);
                if pool == "historical" {
                    assert!(!entry.permitted && !entry.required);
                    assert!(entry.targets.is_empty() && entry.required_targets.is_empty());
                } else {
                    assert!(entry.permitted && entry.required);
                    assert_eq!(
                        entry.targets,
                        BTreeSet::from([
                            "api.invalid:443".into(),
                            "absolute.invalid:8443".into(),
                            "base.invalid:443".into(),
                            "indexer.invalid:443".into(),
                            "submit.invalid:443".into(),
                            target(x402_treazury::rotation::near::ORIGIN).unwrap()
                        ])
                    );
                    assert_eq!(
                        entry.required_targets,
                        BTreeSet::from(["api.invalid:443".into()])
                    );
                }
            }
            assert_eq!(map.len(), 7);
        }
        let no_payments = f.map(false, &[]).unwrap();
        for (pool, id, _) in &f.wallets {
            let entry = &no_payments[&format!("evm_{pool}_{id}")];
            assert!(!entry.required && entry.required_targets.is_empty());
        }
        assert_eq!(
            serde_json::to_value(
                x402_treazury::rotation::store::status(
                    &f.state,
                    x402_treazury::rotation::store::ExpectedIdentity::Unbound
                )
                .unwrap()
            )
            .unwrap(),
            before
        );
    }

    #[test]
    fn managed_mapping_rejects_changed_authority_and_payment_bindings() {
        use serde_json::json;
        let f = Fixture::new();
        for (field, value, expected) in [
            (
                "pool",
                json!("wrong"),
                "payment identity differs from durable wallet",
            ),
            (
                "address",
                json!("0x0000000000000000000000000000000000000001"),
                "payment identity differs from durable wallet",
            ),
            ("case", json!("missing"), "payment case missing"),
            (
                "wallet",
                json!(format!("pool_{}", f.payment["wallet"].as_str().unwrap())),
                "payment wallet absent from final identity export",
            ),
            (
                "wallet",
                json!("missing"),
                "payment wallet absent from final identity export",
            ),
        ] {
            let mut payment = f.payment.clone();
            payment[field] = value;
            assert_eq!(
                f.map(false, &[payment]).err().unwrap().to_string(),
                expected
            );
        }
        let mut upper = f.payment.clone();
        upper["address"] = json!(upper["address"].as_str().unwrap().to_ascii_uppercase());
        assert!(f.map(false, &[upper]).is_ok());
        let check = |m: &Manifest, snapshot: &Value, expected: &str| {
            let error = managed_map_inner(
                m,
                snapshot,
                &store::status(
                    &f.state,
                    x402_treazury::rotation::store::ExpectedIdentity::Unbound,
                )
                .unwrap(),
                Fixture::lookup,
                std::slice::from_ref(&f.payment),
                false,
            )
            .err()
            .unwrap();
            assert_eq!(error.to_string(), expected);
        };
        let mut m = f.manifest.clone();
        m.treasury_id = "different".into();
        check(&m, &f.snapshot, "identity export treasury mismatch");
        let mut snapshot = f.snapshot.clone();
        snapshot["deployment"]["treasury"]["id"] = json!("different");
        check(
            &f.manifest,
            &snapshot,
            "configured treasury differs from durable identity",
        );
        let mut snapshot = f.snapshot.clone();
        snapshot["inventory"][0]["wallet_bindings"]["api"]["wallet"] = json!("different");
        check(
            &f.manifest,
            &snapshot,
            "snapshot inventory wallet bindings differ from production resolution",
        );
        let mut m = f.manifest.clone();
        m.start.pools = vec!["missing".into()];
        check(
            &m,
            &f.snapshot,
            "selected managed pool missing from resolved execution config",
        );
        let mut m = f.manifest.clone();
        m.cases[0].unsigned = true;
        check(
            &m,
            &f.snapshot,
            "payment differs from reviewed wallet assignment",
        );
        let mut snapshot = f.snapshot.clone();
        snapshot["deployment"]["wallets"]["static_payer"] = json!({
            "mode":"static","private_key_env":"UNUSED","max_api_payment_usdc":"0.02"});
        snapshot["deployment"]["sources"]["api"]["wallet"] = json!("static_payer");
        let config: MetaConfig =
            x402_treazury::config_io::decode_json(&snapshot["deployment"]).unwrap();
        snapshot["inventory"][0]["wallet_bindings"] =
            serde_json::to_value(assignment::resolve(&config).unwrap().bindings["main"].clone())
                .unwrap();
        check(
            &f.manifest,
            &snapshot,
            "payment differs from reviewed wallet assignment",
        );
        let mut m = f.manifest.clone();
        m.start.pools = vec!["static_payer".into()];
        check(
            &m,
            &snapshot,
            "selected managed pool missing from resolved execution config",
        );
        let status = x402_treazury::rotation::store::status(
            &f.state,
            x402_treazury::rotation::store::ExpectedIdentity::Unbound,
        )
        .unwrap();
        let historical = status
            .pools
            .iter()
            .find(|p| p.name == "historical")
            .unwrap();
        let payment = json!({"case":"call","pool":historical.id,
            "wallet":historical.addresses[0].id,"address":historical.addresses[0].address});
        assert_eq!(
            f.map(false, &[payment]).err().unwrap().to_string(),
            "payment identity differs from durable wallet"
        );
        let mut snapshot = f.snapshot.clone();
        snapshot["inventory"][0]["tools"] = json!([]);
        check(&f.manifest, &snapshot, "tool missing");
    }

    #[test]
    fn duplicate_lookup_entries_keep_first_payment_case_and_tool() {
        use serde_json::json;
        let mut f = Fixture::new();
        let mut later_case = f.manifest.cases[0].clone();
        later_case.unsigned = true;
        f.manifest.cases.push(later_case);
        f.snapshot["inventory"][0]["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({
            "source":"api","name":"api_read","path":"https://later.invalid/other"}));
        let mut later_listener = f.snapshot["inventory"][0].clone();
        later_listener["tools"][0]["path"] = json!("https://later-listener.invalid/read");
        f.snapshot["inventory"]
            .as_array_mut()
            .unwrap()
            .push(later_listener);
        let map = f.map(false, std::slice::from_ref(&f.payment)).unwrap();
        let id = f.payment["wallet"].as_str().unwrap();
        let payer = &map[&format!("evm_pool_{id}")];
        assert_eq!(
            payer.required_targets,
            BTreeSet::from(["api.invalid:443".into()])
        );
        assert!(payer.targets.contains("later.invalid:443"));
        assert!(payer.targets.contains("later-listener.invalid:443"));
    }
}
