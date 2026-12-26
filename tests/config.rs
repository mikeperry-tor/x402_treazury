#[path = "config/host_policy.rs"]
mod host_policy;
#[path = "config/relay_shutdown.rs"]
mod relay_shutdown;

use serde_json::{Value, json};
use std::path::Path;
use x402_treazury::{config, deployment::Deployment};

#[tokio::test]
async fn exact_parameter_patch_wins_over_an_inherited_alias_for_the_same_field() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='catalog.json'\n[overrides.api_read.params]\nquery_body='Inherited note.'\n",
    )
    .unwrap();
    let local = "extends='provider.toml'\n[overrides_patch.api_read.params]\nquery='Local note.'\n";
    let declaring = dir.path().join("local.toml");
    let root = json!({"paths":{"/read":{"post":{"requestBody":{"content":{"application/json":{"schema":{
        "type":"object","properties":{"query":{"type":"string"},"child":{"type":"object"}}
    }}}}}}}});
    let compile = |settings: &x402_treazury::catalog::Config| {
        x402_treazury::catalog::build_catalog(settings, &root, "api").unwrap()
    };
    let resolved = config::resolve(toml::from_str(local).unwrap(), &declaring)
        .await
        .unwrap();
    let built = compile(&resolved.settings);
    let query = "/properties/body/properties/query";
    assert_eq!(
        built.tools[0].input_schema.pointer(query).unwrap()["description"],
        "Local note."
    );
    assert_eq!(
        built.override_issues[0].problem,
        x402_treazury::catalog::OverrideProblem::DuplicateTarget
    );
    assert_eq!(built.override_issues[0].selected.as_deref(), Some(query));
    assert!(built.check_overrides().is_err());

    let corrected = format!("{local}query_body=false\n");
    let resolved = config::resolve(toml::from_str(&corrected).unwrap(), &declaring)
        .await
        .unwrap();
    let built = compile(&resolved.settings);
    assert!(built.check_overrides().is_ok());
    assert_eq!(
        built.tools[0].input_schema.pointer(query).unwrap()["description"],
        "Local note."
    );
}

#[tokio::test]
async fn composition_replaces_fields_and_resolves_paths_at_their_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("provider.toml");
    std::fs::write(
        &provider,
        r#"
spec = "catalog.json"
prefix = "stable"
tags = ["A", "B"]
read_timeout_seconds = 90
allow_http1 = true
allow_tls12 = true
max_response_bytes = 100
max_help_bytes = 50
max_spec_bytes = 200
catalog_cache_ttl_seconds = 123
[overrides.stable_old]
description = "Old"
"#,
    )
    .unwrap();
    let deployment = dir.path().join("deploy/server.toml");
    std::fs::create_dir(deployment.parent().unwrap()).unwrap();
    let source = toml::from_str(
        r#"extends = "../provider.toml"
tags = []
read_timeout_seconds = 42
allow_http1 = false
http_cache_enabled = false
catalog_cache_ttl_seconds = 0
max_help_bytes = 80
[overrides.stable_new]
description = "New"
"#,
    )
    .unwrap();
    let resolved = config::resolve(source, &deployment).await.unwrap();
    assert!(!resolved.settings.allow_http1);
    assert!(!resolved.settings.http_cache_enabled);
    assert_eq!(
        resolved.settings.catalog_cache_ttl_seconds,
        x402_treazury::catalog::CacheLifetime::Seconds(0)
    );
    assert_eq!(
        resolved.origins["catalog_cache_ttl_seconds"],
        deployment.display().to_string()
    );
    assert_eq!(
        resolved.origins["http_cache_enabled"],
        deployment.display().to_string()
    );
    assert!(resolved.settings.allow_tls12);
    assert!(resolved.origins["allow_tls12"].ends_with("provider.toml"));
    assert_eq!(
        resolved.origins["allow_http1"],
        deployment.display().to_string()
    );
    assert!(resolved.settings.tags.is_empty());
    assert_eq!(resolved.settings.read_timeout_seconds, Some(42.0));
    assert_eq!(resolved.settings.max_response_bytes, 100);
    assert_eq!(resolved.settings.max_help_bytes, 80);
    assert_eq!(resolved.settings.max_spec_bytes, 200);
    assert!(resolved.origins["max_response_bytes"].ends_with("provider.toml"));
    assert_eq!(
        resolved.origins["max_help_bytes"],
        deployment.display().to_string()
    );
    assert_eq!(resolved.settings.prefix.as_deref(), Some("stable"));
    assert!(Path::new(&resolved.settings.spec).ends_with("catalog.json"));
    assert_eq!(
        Path::new(&resolved.settings.spec)
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap(),
        dir.path().canonicalize().unwrap()
    );
    assert_eq!(
        resolved.settings.overrides,
        json!({"stable_new":{"description":"New"}})
    );
    assert_eq!(
        resolved.origins["read_timeout_seconds"],
        deployment.display().to_string()
    );
    assert!(resolved.origins["spec"].ends_with("provider.toml"));
    let resolved = config::resolve(
        toml::from_str("extends = \"../provider.toml\"\nspec = \"local.json\"").unwrap(),
        &deployment,
    )
    .await
    .unwrap();
    assert_eq!(
        resolved.settings.catalog_cache_ttl_seconds,
        x402_treazury::catalog::CacheLifetime::Seconds(123)
    );
    assert_eq!(
        resolved.settings.spec,
        deployment
            .parent()
            .unwrap()
            .join("local.json")
            .display()
            .to_string()
    );
}

#[tokio::test]
async fn composition_rejects_json_unknown_fields_nested_extends_and_invalid_limits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.toml");
    for invalid in [
        r#"{"spec":"api.json"}"#,
        "spec = 'api.json'\nunknown = true",
        "spec = 'api.json'\ncatalog_cache_ttl_seconds = -1",
        "spec = 'api.json'\ncatalog_cache_ttl_seconds = 1.5",
        "spec = 'api.json'\nread_timeout_seconds = 0",
        "extends = ['a.toml']",
        "spec = 'api.json'\nmax_response_bytes = 0",
        "spec = 'api.json'\nmax_help_bytes = 0",
        "spec = 'api.json'\nmax_spec_bytes = 0",
        "spec = 'api.json'\nmax_response_bytes = -1",
        "spec = 'api.json'\nallow_http1 = 'yes'",
        "spec = 'api.json'\nallow_tls12 = 1",
    ] {
        std::fs::write(&path, invalid).unwrap();
        assert!(config::load(&path).await.is_err(), "{invalid}");
    }
    std::fs::write(
        dir.path().join("provider.toml"),
        "extends = 'source.toml'\nspec = 'api.json'",
    )
    .unwrap();
    std::fs::write(&path, "extends = 'provider.toml'").unwrap();
    assert!(format!("{:#}", config::load(&path).await.err().unwrap()).contains("nested extends"));
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='api.json'\nread_timeout_seconds='invalid'",
    )
    .unwrap();
    std::fs::write(&path, "extends='provider.toml'\nread_timeout_seconds=42").unwrap();
    assert!(config::load(&path).await.is_err());
}

#[tokio::test]
async fn every_bundled_provider_validates_offline() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("providers");
    let mut pending = vec![root];
    let mut definitions = 0;
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "toml") {
                let cfg = config::load(&path).await.unwrap().settings;
                if !cfg.spec.starts_with("https://") && !cfg.spec.starts_with("http://") {
                    assert!(Path::new(&cfg.spec).exists(), "{}", path.display());
                }
                definitions += 1;
            }
        }
    }
    assert!(definitions > 0);
}

#[tokio::test]
async fn research_desk_wallet_grouping_and_listener_ports_are_sequential() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/deployments/research_desk.toml");
    let shown = Deployment::show_config(&path).await.unwrap();
    for (index, name) in [
        "toolbox", "web", "science", "shopping", "world", "social", "property", "travel", "health",
        "business", "finance", "security",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            shown["servers"][name]["listen"],
            format!("127.0.0.1:{}", 3010 + index)
        );
    }
    for (endpoint, wallet) in [
        ("toolbox", "general"),
        ("web", "general"),
        ("science", "general"),
        ("shopping", "general"),
        ("world", "personal"),
        ("social", "personal"),
        ("property", "personal"),
        ("travel", "personal"),
        ("health", "health"),
        ("business", "financial"),
        ("finance", "financial"),
        ("security", "financial"),
    ] {
        assert_eq!(shown["servers"][endpoint]["wallet"], wallet);
    }
    for binding in shown["wallet_bindings"]["health"]
        .as_object()
        .unwrap()
        .values()
    {
        assert_eq!(binding["wallet"], "health");
        assert_eq!(binding["origin"], "servers.health.wallet");
    }
    assert_eq!(shown["wallet_summary"]["managed_pool_count"], 4);
    for (endpoint, source) in [
        ("finance", "banking_compliance"),
        ("finance", "blockchainmoneymap"),
        ("security", "blockchainmoneymap"),
    ] {
        assert_eq!(
            shown["wallet_bindings"][endpoint][source]["wallet"],
            "financial"
        );
    }
    assert!(shown["source_bindings"]["science"]["findmydirectdoctor"].is_null());
    assert!(shown["source_bindings"]["health"]["findmydirectdoctor"].is_array());
    assert!(shown["source_bindings"]["toolbox"]["blockchainmoneymap"].is_null());
    assert!(shown["source_bindings"]["social"]["banking_compliance"].is_null());
}

fn deployment_text() -> &'static str {
    r#"
version = 1
[sources.shared]
spec = "api.json"
prefix = "api"
base_url = "https://127.0.0.1:1"
[wallets.default]
mode = "static"
private_key_env = "PRIVATE_ENV_REFERENCE"
[servers.a]
listen = "127.0.0.1:0"
bearer_token_env = "AUTH_ENV_REFERENCE"
wallet = "default"
sources = ["shared"]
tags = ["A", "B"]
exclude_tags = ["B"]
[servers.b]
listen = "127.0.0.1:0"
bearer_token_env = "AUTH_ENV_REFERENCE"
wallet = "default"
sources = ["shared"]
tags = ["B"]
"#
}

#[tokio::test]
async fn listeners_select_tags_from_one_shared_inline_source() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("api.json"),
        json!({"paths":{
            "/a":{"get":{"tags":["A"]}},"/b":{"get":{"tags":["B"]}},"/untagged":{"get":{}}
        }})
        .to_string(),
    )
    .unwrap();
    let path = dir.path().join("deployment.toml");
    std::fs::write(&path, deployment_text()).unwrap();
    let deployment = Deployment::load(&path).await.unwrap();
    let inventory = deployment.inventory();
    assert_eq!(inventory[0].tools.len(), 1);
    assert_eq!(inventory[0].tools[0].tool.name, "api_a");
    assert_eq!(inventory[1].tools.len(), 1);
    assert_eq!(inventory[1].tools[0].tool.name, "api_b");
    let running = deployment
        .bind(&std::collections::BTreeMap::from([
            ("PRIVATE_ENV_REFERENCE".into(), format!("{:064x}", 1)),
            ("AUTH_ENV_REFERENCE".into(), "test-token".into()),
        ]))
        .await
        .unwrap();
    assert_eq!(running.addresses().len(), 2);
}

#[test]
fn show_config_is_offline_reports_origins_and_never_resolves_secret_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deployment.toml");
    // api.json intentionally does not exist: inspecting composition never loads specs.
    std::fs::write(&path, deployment_text()).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .env("PRIVATE_ENV_REFERENCE", "do-not-expose-this")
        .args(["config", "show", "--config", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("do-not-expose-this"));
    let shown: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(shown["sources"]["shared"]["settings"]["prefix"], "api");
    assert_eq!(
        shown["sources"]["shared"]["origins"]["read_timeout_seconds"],
        "default"
    );
    assert!(
        shown["sources"]["shared"]["origins"]["spec"]
            .as_str()
            .unwrap()
            .ends_with("deployment.toml")
    );
}

#[tokio::test]
async fn discovery_relay_policy_is_offline_explicit_and_validates_bindings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deployment.toml");
    let text = deployment_text();
    let relay = "\n[relay_fallback]\nrelays.GET=['missing-local-provider.toml']\nwallet='default'\nsources=['shared']\n";
    std::fs::write(&path, format!("{text}{relay}")).unwrap();
    let shown = x402_treazury::deployment::Deployment::show_config(&path)
        .await
        .unwrap();
    assert_eq!(shown["relay_fallback"]["wallet"], "default");
    assert_eq!(shown["relay_fallback"]["provider_metadata"], true);
    assert_eq!(
        shown["relay_fallback"]["relays"],
        json!({"GET":["missing-local-provider.toml"]})
    );
    assert!(shown["relay_fallback"].get("provider").is_none());
    let text_with_registry = text.replace(
        "[servers.a]",
        "[servers.a]\nprovider_management_remote=true\nsource_registry_file='missing-local-provider.toml'",
    );
    std::fs::write(&path, format!("{text_with_registry}{relay}")).unwrap();
    let error = x402_treazury::deployment::Deployment::show_config(&path)
        .await
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("aliases a protected"));
    for invalid in [
        relay.replace("wallet='default'", "wallet='missing'"),
        relay.replace("sources=['shared']", "sources=['missing']"),
        format!("{relay}max_spend='1'\n"),
    ] {
        std::fs::write(&path, format!("{text}{invalid}")).unwrap();
        assert!(
            x402_treazury::deployment::Deployment::show_config(&path)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn relay_method_lists_are_inspected_offline_and_every_provider_path_is_protected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deployment.toml");
    let text = deployment_text();
    let relay = "\n[relay_fallback]\nwallet='default'\n[relay_fallback.relays]\nGET=['missing-first.toml','missing-second.toml']\nHEAD=[]\nPOST=['missing-post.toml']\n";
    std::fs::write(&path, format!("{text}{relay}")).unwrap();
    let shown = Deployment::show_config(&path).await.unwrap();
    assert_eq!(
        shown["relay_fallback"]["relays"],
        json!({"GET":["missing-first.toml","missing-second.toml"],"HEAD":[],"POST":["missing-post.toml"]})
    );
    assert_eq!(shown["relay_fallback"]["source_discovery"], true);
    assert!(shown["relay_fallback"].get("provider").is_none());
    for provider in [
        "missing-first.toml",
        "missing-second.toml",
        "missing-post.toml",
    ] {
        assert!(!dir.path().join(provider).exists());
        std::fs::write(
            &path,
            format!(
                "{}{relay}",
                text.replace(
                    "[servers.a]",
                    &format!(
                        "[servers.a]\nprovider_management_remote=true\nsource_registry_file='{provider}'"
                    )
                )
            ),
        )
        .unwrap();
        let error = Deployment::show_config(&path).await.err().unwrap();
        assert!(format!("{error:#}").contains("aliases a protected"));
    }
    for invalid in [
        "\n[relay_fallback.relays]\nPUT=['missing.toml']\n",
        "\n[relay_fallback]\nrelays.GET=['old.toml']\nfallbacks={}\n",
    ] {
        std::fs::write(&path, format!("{text}{invalid}")).unwrap();
        assert!(Deployment::show_config(&path).await.is_err());
    }
    assert!(!dir.path().join("state").exists());
}

#[tokio::test]
async fn relay_serving_loads_only_its_static_key_before_catalog_selection() {
    use std::collections::BTreeMap;
    use x402_treazury::deployment::Deployment;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("api.json"),
        r#"{"operations":[{"method":"GET","path":"/read"}]}"#,
    )
    .unwrap();
    let provider = Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/curl/provider.toml");
    let path = dir.path().join("deployment.toml");
    std::fs::write(
        &path,
        format!(
            r#"
version=1
[relay_fallback]
relays.GET=['{}']
wallet='relay'
[wallets.relay]
mode='static'
private_key_env='RELAY_FIXTURE_KEY'
[wallets.used]
mode='static'
private_key_env='USED_FIXTURE_KEY'
[wallets.unused]
mode='static'
private_key_env='NEVER_LOAD_THIS_KEY'
[sources.api]
spec='api.json'
base_url='https://example.com'
wallet='used'
[servers.test]
listen='127.0.0.1:0'
bearer_token_env='AUTH_FIXTURE_TOKEN'
wallet='unused'
sources=['api']
"#,
            provider.display()
        ),
    )
    .unwrap();
    // Inspection ignores the paid relay, without any credentials.
    Deployment::load(&path).await.unwrap();
    let env = BTreeMap::from([
        (
            "RELAY_FIXTURE_KEY".into(),
            "0000000000000000000000000000000000000000000000000000000000000001".into(),
        ),
        ("AUTH_FIXTURE_TOKEN".into(), "fixture-token".into()),
    ]);
    let deployment = Deployment::load_for_serving_with_relay(&path, &env, Default::default())
        .await
        .unwrap();
    let error = deployment.bind(&env).await.err().unwrap();
    assert!(format!("{error:#}").contains("USED_FIXTURE_KEY"));
    let mut env = env;
    env.insert(
        "USED_FIXTURE_KEY".into(),
        "0000000000000000000000000000000000000000000000000000000000000002".into(),
    );
    let deployment = Deployment::load_for_serving_with_relay(&path, &env, Default::default())
        .await
        .unwrap();
    let running = deployment.bind(&env).await.unwrap();
    assert_eq!(running.addresses().len(), 1);
    // With no override, only the source-assigned key is required for discovery.
    let automatic = std::fs::read_to_string(&path)
        .unwrap()
        .replace("wallet='relay'\n", "");
    std::fs::write(&path, automatic).unwrap();
    env.remove("RELAY_FIXTURE_KEY");
    let deployment = Deployment::load_for_serving_with_relay(&path, &env, Default::default())
        .await
        .unwrap();
    let running = deployment.bind(&env).await.unwrap();
    assert_eq!(running.addresses().len(), 1);
}

#[tokio::test]
async fn comprehensive_example_enables_source_wallet_discovery_offline() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let shown = x402_treazury::deployment::Deployment::show_config(
        &root.join("examples/deployments/comprehensive.toml"),
    )
    .await
    .unwrap();
    let toolbox = &shown["servers"]["toolbox"];
    for capability in [
        "provider_management_local",
        "provider_management_remote",
        "raw_url_calls",
    ] {
        assert_eq!(toolbox[capability], true);
    }
    assert_eq!(
        toolbox["remote_provider_directories"],
        json!(["coinbase", "x402-list", "agents-trust"])
    );
    assert_eq!(shown["relay_fallback"]["provider_metadata"], true);
    assert_eq!(shown["relay_fallback"]["source_discovery"], true);
    assert!(shown["relay_fallback"]["wallet"].is_null());
    assert_eq!(shown["discovery_wallets"]["exa"], "web");
    // The deferred company group has no discovery payer until first credit, so all
    // source discovery uses web's bootstrap wallet while paid bindings remain company.
    for source in [
        "social_botsmith",
        "social_glim",
        "social_twos",
        "social_shopsocial",
        "social_companyrecords",
    ] {
        assert_eq!(shown["discovery_wallets"][source], "web");
        assert_eq!(
            shown["wallet_bindings"]["social"][source]["wallet"],
            "company"
        );
    }
    assert!(shown["discovery_wallets"].get("socialfetch").is_none());
    assert!(shown["discovery_wallets"].get("webinfo").is_none());
    assert_eq!(shown["wallet_bindings"]["web"]["exa"]["wallet"], "web");
    assert!(
        shown["wallet_bindings"]
            .get("company")
            .and_then(|bindings| bindings.get("exa"))
            .is_none()
    );
    let social = &shown["servers"]["social"];
    assert_eq!(social["discover_on_demand"], true);
    let instructions = social["instructions_text"].as_str().unwrap();
    let search = social["discovery_search_tool_instructions_text"]
        .as_str()
        .unwrap();
    assert_eq!(instructions, "Social and people research.");
    assert!(search.starts_with("Social tool keywords to search for:"));
    for keyword in [
        "Twitter",
        "GitHub",
        "Reddit",
        "Hacker News",
        "Instagram",
        "TikTok",
        "YouTube",
        "person enrichment",
        "LinkedIn",
        "Telegram",
    ] {
        assert!(
            search.contains(keyword),
            "missing social search keyword: {keyword}"
        );
    }
    assert!(!search.contains("SocialFetch"));
    assert!(shown["sources"].get("social").is_none());
    assert!(social["providers_search_remote_tool_instructions_text"].is_null());
}

#[tokio::test]
async fn recommendation_composition_is_typed_offline_and_lists_replace() {
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("provider.toml");
    std::fs::write(&provider, "spec='https://offline.invalid/spec'\nprefix='api'\nrecommended_tools=['api_read']\nuse_recommended_tools=true\n").unwrap();
    let source = dir.path().join("source.toml");
    let resolve = |text: &str| toml::from_str(text).unwrap();
    let inherited = config::resolve(resolve("extends='provider.toml'"), &source)
        .await
        .unwrap();
    assert_eq!(inherited.settings.recommended_tools, ["api_read"]);
    assert!(inherited.settings.use_recommended_tools);
    assert!(inherited.origins["recommended_tools"].ends_with("provider.toml"));
    let replaced = config::resolve(resolve("extends='provider.toml'\nrecommended_tools=['alias_other']\nprefix='alias'\nuse_recommended_tools=false"), &source).await.unwrap();
    assert_eq!(replaced.settings.recommended_tools, ["alias_other"]);
    assert!(!replaced.settings.use_recommended_tools);
    assert!(replaced.origins["recommended_tools"].ends_with("source.toml"));
    let cleared = config::resolve(
        resolve("extends='provider.toml'\nrecommended_tools=[]"),
        &source,
    )
    .await
    .unwrap();
    assert!(cleared.settings.recommended_tools.is_empty());
    assert!(
        cleared.settings.use_recommended_tools,
        "offline inspection retains invalid empty opt-in for diagnosis"
    );
    for invalid in [
        "recommended_tools=true",
        "recommended_tools=[1]",
        "use_recommended_tools='true'",
        "recommended_tools=['']",
    ] {
        assert!(
            config::resolve(
                resolve(&format!("spec='https://offline.invalid/spec'\n{invalid}")),
                &source
            )
            .await
            .is_err(),
            "{invalid}"
        );
    }
}

#[tokio::test]
async fn recommendations_preserve_source_alias_listener_filters_and_wallet_bindings() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("api.json"),
        json!({"paths":{"/read":{"get":{}},"/other":{"get":{}},"/hidden":{"get":{}}}}).to_string(),
    )
    .unwrap();
    std::fs::write(dir.path().join("provider.toml"), "spec='api.json'\nbase_url='https://api.example'\nprefix='api'\nrecommended_tools=['api_read']\nuse_recommended_tools=true\nexclude_tools=['api_hidden']").unwrap();
    let path = dir.path().join("deployment.toml");
    std::fs::write(
        &path,
        r#"
version=1
[sources.first]
extends='provider.toml'
[sources.second]
extends='provider.toml'
recommended_tools=['api_other']
[wallets.one]
mode='static'
private_key_env='UNREAD_ONE'
[wallets.two]
mode='static'
private_key_env='UNREAD_TWO'
[servers.a]
listen='127.0.0.1:0'
bearer_token_env='UNREAD_TOKEN'
wallet='one'
sources=['first']
include_tools=['api_read']
[servers.b]
listen='127.0.0.1:0'
bearer_token_env='UNREAD_TOKEN'
wallet='two'
sources=['second']
"#,
    )
    .unwrap();
    let selected = Deployment::load(&path).await.unwrap();
    let all = Deployment::load_for_inspection(&path, true).await.unwrap();
    let selected = serde_json::to_value(selected.inventory()).unwrap();
    let all = serde_json::to_value(all.inventory()).unwrap();
    assert_eq!(selected[0]["tools"][0]["name"], "api_read");
    assert_eq!(selected[1]["tools"][0]["name"], "api_other");
    assert_eq!(selected[0]["tools"][0]["source"], "first");
    assert_eq!(selected[1]["tools"][0]["source"], "second");
    assert_eq!(selected[0]["wallet_bindings"], all[0]["wallet_bindings"]);
    assert_eq!(selected[1]["wallet_bindings"], all[1]["wallet_bindings"]);
    assert_eq!(
        all[0]["tools"].as_array().unwrap().len(),
        1,
        "listener narrowing remains"
    );
    assert_eq!(
        all[1]["tools"].as_array().unwrap().len(),
        2,
        "source exclusion remains"
    );
    assert!(
        all[1]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "api_read" && t["recommended"] == false)
    );
    assert!(
        selected
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["tools"].as_array().unwrap().len() == 1)
    );
    let shown = Deployment::show_config(&path).await.unwrap();
    assert_eq!(
        shown["sources"]["first"]["settings"]["use_recommended_tools"],
        true
    );
    assert_eq!(
        shown["sources"]["second"]["settings"]["recommended_tools"],
        json!(["api_other"])
    );
}

#[tokio::test]
async fn provider_description_inherits_and_replaces_with_field_origins() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='schema.json'\ndescription='Corporate registry search'\n",
    )
    .unwrap();
    let source = dir.path().join("source.toml");
    let inherited = config::resolve(toml::from_str("extends='provider.toml'").unwrap(), &source)
        .await
        .unwrap();
    assert_eq!(
        inherited.settings.description.as_deref(),
        Some("Corporate registry search")
    );
    assert!(inherited.origins["description"].ends_with("provider.toml"));
    let replaced = config::resolve(
        toml::from_str("extends='provider.toml'\ndescription='Local research view'").unwrap(),
        &source,
    )
    .await
    .unwrap();
    assert_eq!(
        replaced.settings.description.as_deref(),
        Some("Local research view")
    );
    assert_eq!(
        replaced.origins["description"],
        source.display().to_string()
    );
    let serialized = serde_json::to_value(&replaced.settings).unwrap();
    assert_eq!(serialized["description"], "Local research view");
    assert!(
        toml::from_str::<x402_treazury::catalog::Config>("spec='schema.json'")
            .unwrap()
            .description
            .is_none()
    );
}

#[tokio::test]
async fn search_relay_defaults_on_without_static_bindings_and_can_be_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deployment.toml");
    let text = r#"version=1
[wallets.payer]
mode="static"
private_key_env="UNUSED_PUBLIC_TEST_KEY"
[servers.tools]
wallet="payer"
listen="127.0.0.1:0"
bearer_token_env="UNUSED_TEST_TOKEN"
provider_management_remote=true
sources=[]
[relay_fallback]
relays.GET=["missing-local-provider.toml"]
"#;
    std::fs::write(&path, text).unwrap();
    let shown = Deployment::show_config(&path).await.unwrap();
    assert_eq!(shown["relay_fallback"]["source_discovery"], true);
    assert_eq!(shown["relay_fallback"]["provider_metadata"], true);
    assert_eq!(shown["relay_fallback"]["api_requests"], false);
    assert_eq!(shown["discovery_wallets"], json!({}));
    assert_eq!(shown["servers"]["tools"]["wallet"], "payer");
    // Config-only inspection never loads the relay catalog or wallet key; strict
    // loading validates local bootstrap configuration before serving can use it.
    assert!(Deployment::load(&path).await.is_err());
    assert!(!dir.path().join("state").exists());
    for setting in ["source_discovery=true", "source_discovery=false"] {
        std::fs::write(&path, format!("{text}{setting}\n")).unwrap();
        let shown = Deployment::show_config(&path).await.unwrap();
        assert_eq!(
            shown["relay_fallback"]["source_discovery"],
            setting == "source_discovery=true"
        );
        // Every configured adapter is validated locally, including when search
        // is disabled. Invalid bootstrap fails before secrets or network work.
        assert!(Deployment::load(&path).await.is_err());
    }
    let no_relay = text.split("[relay_fallback]").next().unwrap();
    std::fs::write(&path, no_relay).unwrap();
    let shown = Deployment::show_config(&path).await.unwrap();
    assert!(
        shown
            .get("relay_fallback")
            .is_none_or(serde_json::Value::is_null)
    );
    assert!(Deployment::load(&path).await.is_ok());
    let provider = format!(
        "spec={:?}\nbase_url='https://spec.example.com'\nrelay_format='curl'\n",
        Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/curl/openapi.json")
    );
    std::fs::write(dir.path().join("relay.toml"), provider).unwrap();
    std::fs::write(
        &path,
        text.replace("missing-local-provider.toml", "relay.toml"),
    )
    .unwrap();
    let loaded = Deployment::load(&path).await.unwrap();
    let bound = loaded
        .bind(&std::collections::BTreeMap::from([
            ("UNUSED_PUBLIC_TEST_KEY".into(), format!("{:064x}", 1)),
            ("UNUSED_TEST_TOKEN".into(), "fixture-token".into()),
        ]))
        .await
        .unwrap();
    assert_eq!(bound.addresses().len(), 1);
    drop(bound);
    assert!(!dir.path().join("state").exists());
    std::fs::write(&path, format!("{text}search=\"yes\"\n")).unwrap();
    assert!(Deployment::show_config(&path).await.is_err());
}

#[test]
fn toml_value_roundtrip_preserves_overrides_header_aliases_and_managed_idempotency() {
    use x402_treazury::catalog::{Config, build_tools};
    let text = r#"
spec = 'fixture.json'
prefix = 'fixture'
read_timeout_seconds = 0.5
max_help_bytes = 42
prefer_post = false
[overrides.fixture_purchase]
description = 'Purchase with an authored description'
[overrides.fixture_purchase.params]
shared_header = 'Exact quote identifier'
"#;
    let direct: Config = toml::from_str(text).unwrap();
    let value: toml::Value = toml::from_str(text).unwrap();
    let restored: Config = value.clone().try_into().unwrap();
    let serialized: Config = toml::from_str(&toml::to_string(&value).unwrap()).unwrap();
    let document = json!({"paths":{"/purchase":{"post":{
        "operationId":"purchase",
        "parameters":[
            {"name":"shared","in":"query","schema":{"type":"string"}},
            {"name":"shared","in":"header","required":true,"schema":{"type":"string"}},
            {"name":"Idempotency-Key","in":"header","required":true,"schema":{"type":"string","format":"uuid"}}
        ]
    }}}});
    for cfg in [direct, restored, serialized] {
        assert_eq!(cfg.read_timeout_seconds, Some(0.5));
        assert_eq!(cfg.max_help_bytes, 42);
        assert!(!cfg.prefer_post);
        let tool = build_tools(&cfg, &document, "fixture").unwrap().remove(0);
        assert_eq!(
            tool.description,
            "Purchase with an authored description Cost: unknown."
        );
        assert_eq!(
            tool.input_schema["properties"]["shared_header"]["description"],
            "Exact quote identifier"
        );
        assert!(
            tool.input_schema["properties"]
                .get("Idempotency-Key")
                .is_none()
        );
        let args = json!({"shared":"query value","shared_header":"quote value"});
        let first = tool
            .route("https://example.com", args.as_object().unwrap())
            .unwrap();
        let second = tool
            .route("https://example.com", args.as_object().unwrap())
            .unwrap();
        assert_eq!(first.query["shared"], "query value");
        assert_eq!(first.headers["shared"], "quote value");
        assert!(uuid::Uuid::parse_str(&first.headers["idempotency-key"]).is_ok());
        assert_ne!(
            first.headers["idempotency-key"],
            second.headers["idempotency-key"]
        );
    }
    for invalid in [
        "spec='fixture.json'\nunknown_setting=true",
        "spec='fixture.json'\nprefer_post='false'",
        "spec='fixture.json'\nread_timeout_seconds='0.5'",
    ] {
        assert!(toml::from_str::<Config>(invalid).is_err());
        let value: toml::Value = toml::from_str(invalid).unwrap();
        assert!(value.try_into::<Config>().is_err());
    }
    assert!(toml::from_str::<Config>("spec='one'\nspec='two'").is_err());
}

#[tokio::test]
async fn pricing_composition_replaces_legacy_and_typed_declarations_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("provider.toml");
    let source = dir.path().join("source.toml");
    std::fs::write(&provider, "spec='local.json'\npricing_key='x-old'\n").unwrap();
    let resolved=config::resolve(toml::from_str("extends='provider.toml'\n[pricing]\nsource='catalog'\nformat='payment-info'\nunit='call'\nusd_as_usdc=true").unwrap(),&source).await.unwrap();
    assert!(resolved.settings.pricing_key.is_none());
    assert_eq!(
        resolved.settings.pricing.as_ref().unwrap().catalog_key(),
        Some("x-payment-info")
    );
    assert_eq!(resolved.origins["pricing"], source.display().to_string());
    assert_eq!(resolved.origins["pricing_key"], "default");
    std::fs::write(&provider,"spec='local.json'\n[pricing]\nsource='catalog'\nformat='x402'\nunit='call'\nusd_as_usdc=true").unwrap();
    let resolved = config::resolve(
        toml::from_str("extends='provider.toml'\npricing_key='x-other'").unwrap(),
        &source,
    )
    .await
    .unwrap();
    assert!(resolved.settings.pricing.is_none());
    assert_eq!(
        resolved
            .settings
            .effective_pricing()
            .unwrap()
            .unwrap()
            .catalog_key(),
        Some("x-other")
    );
    for body in [
        "spec='local.json'\npricing_key='x-other'\n[pricing]\nsource='catalog'\nformat='payment-info'",
        "spec='local.json'\n[pricing]\nsource='catalog'\nformat='x402-resources'",
        "spec='local.json'\n[pricing]\nsource='catalog'\nformat='payment-info'\nunit='record'",
        "spec='local.json'\n[pricing]\nsource='catalog'\nformat='payment-info'\nunknown=true",
    ] {
        assert!(
            config::resolve(toml::from_str(body).unwrap(), &source)
                .await
                .is_err(),
            "{body}"
        );
    }
    let compatible = "spec='local.json'\npricing_key='x-payment-info'\n[pricing]\nsource='catalog'\nformat='payment-info'\nunit='call'\nusd_as_usdc=true";
    config::resolve(toml::from_str(compatible).unwrap(), &source)
        .await
        .unwrap();
    for url in [
        "https://127.0.0.1/prices",
        "https://catalog.internal/prices",
    ] {
        let body = format!("spec='local.json'\n[pricing]\nsource='{url}'\nformat='x402-resources'");
        config::resolve(toml::from_str(&body).unwrap(), &source)
            .await
            .unwrap();
    }
}

#[test]
fn catalog_lifetime_accepts_indefinite_seconds_and_zero() {
    use x402_treazury::catalog::{CacheLifetime, Config};
    for (text, expected) in [
        ("", CacheLifetime::Indefinite),
        (
            "catalog_cache_ttl_seconds='indefinite'",
            CacheLifetime::Indefinite,
        ),
        ("catalog_cache_ttl_seconds=0", CacheLifetime::Seconds(0)),
        ("catalog_cache_ttl_seconds=120", CacheLifetime::Seconds(120)),
    ] {
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.catalog_cache_ttl_seconds, expected);
        let roundtrip: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(roundtrip.catalog_cache_ttl_seconds, expected);
    }
    for text in [
        "catalog_cache_ttl_seconds='forever'",
        "catalog_cache_ttl_seconds=-1",
        "catalog_cache_ttl_seconds=1.5",
    ] {
        assert!(toml::from_str::<Config>(text).is_err());
    }
}

#[tokio::test]
async fn source_patches_compose_named_fields_and_keep_operation_mappings_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("provider.toml");
    let source = dir.path().join("deployment.toml");
    std::fs::write(
        &provider,
        r#"
spec = 'catalog.json'
prefix = 'api'
base_url = 'https://example.com'

[overrides.api_one]
description = 'Inherited first tool'
pricing_description = 'Billed per request.'

[overrides.api_one.params]
'q/r' = 'Inherited first input'
keep = 'Inherited second input'
removed = 'Inherited third input'

[overrides.api_two]
description = 'Inherited second tool'

[response_mappings.'GET /one']
images = [{pointer = '/image', mime_type = 'image/png'}]
omit = ['/before']

[response_mappings.'GET /two']
omit = ['/two']
"#,
    )
    .unwrap();

    let patch = r#"
extends = 'provider.toml'

[overrides_patch.api_one]
description = false

[overrides_patch.api_one.params]
'q/r' = 'Local first input'
removed = false

[overrides_patch.never_created.params]
missing = false

[response_mappings_patch.'GET /one']
omit = ['/local', '/ordered']
"#;
    let local = toml::from_str(patch).unwrap();
    let resolved = config::resolve(local, &source).await.unwrap();
    assert_eq!(
        resolved.settings.overrides,
        json!({
            "api_one":{"pricing_description":"Billed per request.","params":{
                "q/r":"Local first input","keep":"Inherited second input"
            }},
            "api_two":{"description":"Inherited second tool"}
        })
    );
    let settings = serde_json::to_value(&resolved.settings).unwrap();
    assert_eq!(
        settings["response_mappings"],
        json!({"GET /one":{"omit":["/local","/ordered"]},"GET /two":{"omit":["/two"]}})
    );
    assert_eq!(resolved.origins["overrides"], "mixed");
    assert_eq!(resolved.origins["response_mappings"], "mixed");
    for (pointer, owner) in [
        ("/overrides/api_one/params/q~1r", &source),
        ("/overrides/api_one/params/keep", &provider),
        ("/overrides/api_two/description", &provider),
        ("/response_mappings/GET ~1one", &source),
        ("/response_mappings/GET ~1two", &provider),
    ] {
        assert_eq!(resolved.origins[pointer], owner.display().to_string());
    }
    assert!(
        !resolved
            .origins
            .contains_key("/overrides/api_one/description")
    );
    assert!(
        !resolved
            .origins
            .contains_key("/overrides/api_one/params/removed")
    );

    let body = patch
        .lines()
        .map(|line| {
            if line.starts_with('[') {
                line.replacen('[', "[sources.api.", 1)
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let deployment = format!(
        "version=1\n[sources.api]\n{body}\n[wallets.primary]\nmode='static'\nprivate_key_env='FIXTURE_KEY'\n[servers.api]\nlisten='127.0.0.1:19092'\nwallet='primary'\nsources=['api']\nbearer_token_env='FIXTURE_TOKEN'\n"
    );
    std::fs::write(&source, deployment).unwrap();
    let shown = Deployment::show_config(&source).await.unwrap();
    assert_eq!(
        shown["sources"]["api"]["settings"]["overrides"],
        settings["overrides"]
    );
    assert_eq!(
        shown["sources"]["api"]["origins"]["/overrides/api_one/params/q~1r"],
        source.display().to_string()
    );

    let schema = json!({"paths":{
        "/one":{"get":{"description":"Catalog prose.","parameters":[
            {"name":"q/r","in":"query","schema":{"type":"string"}},
            {"name":"keep","in":"query","schema":{"type":"integer"}}
        ]}},
        "/two":{"get":{"summary":"Second operation."}}
    }});
    std::fs::write(dir.path().join("catalog.json"), schema.to_string()).unwrap();
    let tools = Deployment::load(&source)
        .await
        .unwrap()
        .inventory()
        .remove(0)
        .tools;
    assert_eq!(
        tools[0].tool.description,
        "Catalog prose. Billed per request."
    );
    assert_eq!(
        tools[0].tool.input_schema["properties"]["q/r"]["description"],
        "Local first input"
    );
    assert_eq!(
        tools[1].tool.description,
        "Inherited second tool Cost: unknown."
    );

    for (patch, overrides_expected) in [
        ("overrides_patch = {}", true),
        ("overrides = {}", false),
        (
            "overrides_patch = { api_one = false, api_two = false }",
            false,
        ),
    ] {
        let local = toml::from_str(&format!("extends='provider.toml'\n{patch}")).unwrap();
        let effective = config::resolve(local, &source).await.unwrap();
        assert_eq!(
            !effective.settings.overrides.as_object().unwrap().is_empty(),
            overrides_expected
        );
    }
    let removed = config::resolve(
        toml::from_str("extends='provider.toml'\noverrides_patch = { api_one = false }").unwrap(),
        &source,
    )
    .await
    .unwrap();
    assert_eq!(removed.origins["overrides"], provider.display().to_string());
    assert_eq!(
        removed.settings.overrides,
        json!({"api_two":{"description":"Inherited second tool"}})
    );

    for patch in [
        "overrides = {}\noverrides_patch = {}",
        "overrides_patch = { api_one = { description = true } }",
        "overrides_patch = { api_one = { unknown = false } }",
    ] {
        let local = toml::from_str(&format!("extends='provider.toml'\n{patch}")).unwrap();
        assert!(config::resolve(local, &source).await.is_err());
    }
}
