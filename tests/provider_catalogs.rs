//! Focused captured provider regressions; no live vendor access.
#[path = "provider_catalogs/deployment_provider_updates.rs"]
mod deployment_provider_updates;
#[path = "provider_catalogs/provider_contract_repairs.rs"]
mod provider_contract_repairs;
#[path = "provider_catalogs/provider_defaults.rs"]
mod provider_defaults;
#[path = "provider_catalogs/remote_provider_updates.rs"]
mod remote_provider_updates;
#[path = "provider_catalogs/socialfetch.rs"]
mod socialfetch;

use serde_json::Value;
use std::path::Path;

#[tokio::test]
async fn carredge_bundles_documented_patent_arguments_and_v1_pin() {
    use x402_treazury::{catalog, config, payment::X402Version, providers};
    let provider = providers::get("carredge").unwrap();
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/carredge.toml");
    let settings = config::load(&file).await.unwrap().settings;
    assert_eq!(settings.x402_version, Some(X402Version::V1));
    assert_eq!(provider.config.x402_version, settings.x402_version);
    assert_eq!(
        tokio::fs::read_to_string(&settings.spec).await.unwrap(),
        provider.local_schema.unwrap()
    );
    let document = serde_json::from_str(provider.local_schema.unwrap()).unwrap();
    let tools = catalog::build_tools(&settings, &document, "carredge").unwrap();
    assert_eq!(tools.len(), 1);
    let tool = &tools[0];
    assert_eq!(tool.name, "carredge_patents");
    assert_eq!(tool.input_schema["required"], serde_json::json!(["q"]));
    assert_eq!(tool.input_schema["properties"]["limit"]["default"], 10);
    assert_eq!(
        tool.advertised_pricing.amount(),
        Some(alloy_primitives::U256::from(10_000))
    );
    let args = serde_json::json!({"q":"patent title","limit":5});
    let request = tool
        .route("https://api.carredge.com", args.as_object().unwrap())
        .unwrap();
    assert_eq!(request.method, "GET");
    assert_eq!(request.url, "https://api.carredge.com/v1/patents");
    assert_eq!(request.query["q"], "patent title");
    assert_eq!(request.query["limit"], 5);
}

// Named regressions below inspect the original body constraints independently
// of whether those constraints live at the MCP root or an explicit body argument.
fn body_schema(tool: &x402_treazury::catalog::ToolSpec) -> &Value {
    match &tool.whole_body {
        None => &tool.input_schema,
        Some(body) => {
            assert!(tool.has_body, "whole-body metadata requires an HTTP body");
            tool.input_schema
                .get("properties")
                .and_then(|properties| properties.get(&body.name))
                .expect("whole-body metadata must point to the advertised input property")
        }
    }
}

fn assert_observed_tariff(
    tool: &x402_treazury::catalog::ToolSpec,
    tariff: &str,
    retained: &[&str],
) {
    tool.advertised_pricing.set_fresh_until(None);
    let fallback = tool.description.clone();
    assert!(fallback.contains(tariff), "{}: {fallback}", tool.name);
    let observed = Some(x402_treazury::output::ObservedPrice {
        amount: alloy_primitives::U256::from(5_000),
    });
    let rendered = tool.render_description(observed);
    assert_eq!(
        rendered
            .matches("Sample offer: $0.005 for one request.")
            .count(),
        1
    );
    assert!(rendered.contains(tariff), "{}: {rendered}", tool.name);
    for text in retained {
        assert!(rendered.contains(text), "{}: {rendered}", tool.name);
    }
    assert_eq!(tool.render_description(observed), rendered);
    assert_eq!(tool.render_description(None), fallback);
    assert_eq!(tool.description, fallback);
}

#[tokio::test]
async fn authored_tariffs_preserve_unmatched_billing_and_other_tool_prices() {
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));

    // HALOWERK's authored override is its only usable structured display tariff.
    let cfg = config::load(&root.join("providers/halowerk.toml"))
        .await
        .unwrap()
        .settings;
    assert!(cfg.pricing_key.is_none());
    let doc = serde_json::json!({"paths":{"/v1/geocode":{"post":{"summary":"Geocode"}}}});
    let tools = catalog::build_tools(&cfg, &doc, "halowerk").unwrap();
    let geocode = tools
        .iter()
        .find(|tool| tool.name == "halowerk_geocode")
        .unwrap();
    assert!(!geocode.description.contains("Cost: unknown."));
    assert_observed_tariff(
        geocode,
        "Cost: ~$0.001/call [spec].",
        &[
            "reverse-geocode lat/lon",
            "normalized address components, coordinates and confidence",
        ],
    );

    // PDL's unmatched-result billing condition survives replacement of its tariff.
    let cfg = config::load(&root.join("providers/pdl.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value = serde_json::from_str(include_str!("fixtures/pdl_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "pdl").unwrap();
    let enrich = tools
        .iter()
        .find(|tool| tool.name == "pdl_company_enrich")
        .unwrap();
    assert_observed_tariff(
        enrich,
        "$0.10 per match.",
        &[
            "Billed per match; requests with no match are free.",
            "Provide at least one identifier",
        ],
    );

    // Kronos's own free tariff is distinct from the other tool's paid alternative.
    let cfg = config::load(&root.join("providers/kronos.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value = serde_json::from_str(include_str!("fixtures/kronos_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "kronos").unwrap();
    let record = tools
        .iter()
        .find(|tool| tool.name == "kronos_track_record")
        .unwrap();
    assert_observed_tariff(record, "Free.", &["Brier score"]);
    let ledger = tools
        .iter()
        .find(|tool| tool.path == "/api/v1/forecast-ledger")
        .unwrap();
    assert!(ledger.description.contains("$0.02/call"));
}

#[tokio::test]
async fn banking_compliance_projects_typed_post_bodies_and_excludes_unmodeled_campaign() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/banking-compliance/provider.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value =
        serde_json::from_str(include_str!("../providers/banking-compliance/openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "banking_compliance").unwrap();
    assert_eq!(tools.len(), 3);
    assert!(doc["paths"]["/api/campaign"]["post"].is_object());
    assert!(!tools.iter().any(|tool| tool.path == "/api/campaign"));
    for (name, payload, price) in [
        (
            "check",
            json!({"text":"Earn 4.50% APY.","product_type":"savings_account",
                "industry":"banking","include_warnings":false}),
            "0.005",
        ),
        (
            "lookup",
            json!({"query":"APY","category":"required_disclosure",
                "regulation":"Reg DD","product_type":"savings_account","limit":3}),
            "0.003",
        ),
        (
            "generate",
            json!({"institution_name":"Example Credit Union","product_type":"savings_account",
                "product_details":{"apy":"4.50%","fdic_insured":false,"is_credit_union":true},
                "platform":"general","tone":"professional","quantity":2}),
            "0.10",
        ),
    ] {
        let tool = tools
            .iter()
            .find(|tool| tool.name == format!("banking_compliance_{name}"))
            .unwrap();
        let args = match &tool.whole_body {
            Some(body) => serde_json::json!({body.name.clone(): payload.clone()}),
            None => payload.clone(),
        };
        let route = tool
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.method, "POST");
        assert_eq!(route.body, Some(payload));
        assert!(route.query.is_empty());
        assert_eq!(
            doc["paths"][&tool.path]["post"]["x-payment-info"]["price"]["amount"],
            price
        );
        assert!(tool.description.contains(&format!("${price}/call [spec]")));
    }
    let check = &tools.iter().find(|t| t.path == "/api/check").unwrap();
    assert_eq!(body_schema(check)["required"], json!(["text"]));
    assert_eq!(body_schema(check)["properties"]["text"]["minLength"], 1);
    assert_eq!(
        body_schema(check)["properties"]["include_warnings"]["type"],
        "boolean"
    );
    assert!(check.description.contains("misidentified subsections"));
    let lookup = &tools.iter().find(|t| t.path == "/api/lookup").unwrap();
    assert_eq!(body_schema(lookup)["required"], json!(["query"]));
    assert!(
        lookup
            .description
            .contains("Reg DD filter returned no APY matches")
    );
    let generate = &tools.iter().find(|t| t.path == "/api/generate").unwrap();
    let mut required: Vec<_> = body_schema(generate)["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| field.as_str().unwrap())
        .collect();
    required.sort_unstable();
    assert_eq!(
        required,
        ["institution_name", "product_details", "product_type"]
    );
    assert_eq!(
        body_schema(generate)["properties"]["product_details"]["properties"]["fdic_insured"]["type"],
        "boolean"
    );
    assert!(generate.description.contains("fdic_insured=false"));
    // MCP discovery documents options/ranges in prose, without structural enums or bounds.
    for (tool, field) in [(lookup, "limit"), (generate, "quantity")] {
        let schema = &body_schema(tool)["properties"][field];
        assert_eq!(schema["type"], "number");
        assert!(schema.get("minimum").is_none());
        assert!(schema.get("maximum").is_none());
        assert!(schema.get("default").is_none());
    }
    for tool in &tools {
        let schema = &body_schema(tool)["properties"]["product_type"];
        assert_eq!(schema["type"], "string");
        assert!(schema.get("enum").is_none());
    }
}

#[tokio::test]
async fn blockchainmoneymap_keeps_namespace_names_public_fallback_and_usdc_prices() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/blockchainmoneymap.toml"))
        .await
        .unwrap()
        .settings;
    // Small captured request/pricing witnesses; the extra root route is synthetic
    // to verify that naming anchors do not become editorial catalog restrictions.
    let doc = json!({"paths":{
        "/api/x402/wallet-snapshot":{"post":{
            "description":"Wallet snapshot.",
            "requestBody":{"required":true,"content":{"application/json":{"schema":{
                "type":"object","required":["address"],"properties":{
                    "address":{"type":"string","description":"Public EVM wallet or contract address."},
                    "chain":{"type":"string","enum":["ethereum","base","polygon","arbitrum","optimism"],"default":"ethereum"}
                }
            }}}},
            "x-payment-info":{"price":{"mode":"fixed","amount":"0.01","currency":"USDC",
                "amountUsd":"0.01","displayCurrency":"USD","settlementCurrency":"USDC"}}
        }},
        "/api/devagentpal/revocation-propagation":{"post":{
            "description":"Revocation propagation.",
            "requestBody":{"required":true,"content":{"application/json":{"schema":{
                "type":"object","required":["authorizationProof","revocation","targets","policy"],
                "properties":{"authorizationProof":{"type":"object"},"revocation":{"type":"object"},
                    "targets":{"type":"array","maxItems":25},"policy":{"type":"object"}}
            }}}}
        }},
        "/api/x402/x402-failure-fact-classifier":{"post":{
            "description":"Classify supplied failure facts.",
            "x-payment-info":{"price":{"mode":"fixed","amount":"0.01","currency":"USDC",
                "amountUsd":"0.01","displayCurrency":"USD","settlementCurrency":"USDC"}}
        }},
        "/api/agents/workflows/manifest":{"get":{"description":"Public workflow discovery."}},
        "/public-future":{"get":{"description":"Synthetic future public discovery."}}
    }});
    let tools = catalog::build_tools(&cfg, &doc, "bmm").unwrap();
    for (path, name) in [
        ("/api/x402/wallet-snapshot", "bmm_wallet_snapshot"),
        (
            "/api/devagentpal/revocation-propagation",
            "bmm_revocation_propagation",
        ),
        (
            "/api/x402/x402-failure-fact-classifier",
            "bmm_x402_failure_fact_classifier",
        ),
        ("/api/agents/workflows/manifest", "bmm_workflows_manifest"),
        ("/public-future", "bmm_public_future"),
    ] {
        assert!(
            tools
                .iter()
                .any(|tool| tool.path == path && tool.name == name)
        );
    }
    let wallet = tools
        .iter()
        .find(|t| t.name == "bmm_wallet_snapshot")
        .unwrap();
    assert!(wallet.description.contains("$0.01/call [spec]"));
    assert!(wallet.description.contains("partial response"));
    let diagnostic = tools
        .iter()
        .find(|t| t.name == "bmm_x402_failure_fact_classifier")
        .unwrap();
    assert!(
        diagnostic
            .description
            .contains("Listed: ~$0.01/call [spec].")
    );
    let payload = json!({"address":"0x0000000000000000000000000000000000000001","chain":"base"});
    let route = wallet
        .route(cfg.base_url.as_ref().unwrap(), payload.as_object().unwrap())
        .unwrap();
    assert_eq!(route.method, "POST");
    assert_eq!(route.body, Some(payload));
    assert!(route.query.is_empty());
    let revocation = tools
        .iter()
        .find(|t| t.name == "bmm_revocation_propagation")
        .unwrap();
    assert!(
        revocation
            .description
            .contains("separately supplied authorization proof")
    );
    assert_eq!(
        body_schema(revocation)["required"],
        json!(["authorizationProof", "policy", "revocation", "targets"])
    );
    assert_eq!(
        body_schema(revocation)["properties"]["targets"]["maxItems"],
        25
    );
}

#[tokio::test]
async fn strale_polish_lookup_describes_only_the_supported_krs_input() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let cfg = config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/strale.toml"))
        .await
        .unwrap()
        .settings;
    // Small captured contract: the vendor incorrectly advertises name lookup.
    let doc = json!({"paths":{"/x402/v2/polish-company-data":{"get":{
        "description":"Look up a Polish company by its 10-digit KRS number or name.",
        "x-payment-info":{"price":{"mode":"fixed","currency":"USD","amount":"0.054000"}},
        "parameters":[{"name":"krs_number","in":"query","required":true,
            "description":"KRS number (10 digits) or company name",
            "schema":{"type":"string"}}]
    }}}});
    let tools = catalog::build_tools(&cfg, &doc, "strale").unwrap();
    let tool = tools
        .iter()
        .find(|tool| tool.name == "strale_polish_company_data")
        .unwrap();
    assert!(
        tool.description
            .contains("Company-name search is unavailable")
    );
    assert!(tool.description.contains("$0.054/call [spec]"));
    assert!(
        body_schema(tool)["properties"]["krs_number"]["description"]
            .as_str()
            .unwrap()
            .contains("company names are unsupported")
    );
    let args = json!({"krs_number":"0000028860"});
    let route = tool
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.query["krs_number"], "0000028860");
}

#[tokio::test]
async fn daedalus_materializes_identity_security_without_putting_identity_in_the_body() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/daedalus/provider.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value =
        serde_json::from_str(include_str!("../providers/daedalus/openapi.json")).unwrap();
    for operation in doc["x-treazury-provenance"]["identity_header_operations"]
        .as_array()
        .unwrap()
    {
        let (method, path) = operation.as_str().unwrap().split_once(' ').unwrap();
        let op = &doc["paths"][path][method.to_lowercase()];
        assert!(
            op["security"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s.get("AgentIdentity").is_some())
        );
        assert_eq!(
            op["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["in"] == "header" && p["name"] == "X-Agent-Id")
                .count(),
            1
        );
    }
    let tools = catalog::build_tools(&cfg, &doc, "daedalus").unwrap();
    for name in ["daedalus_site_audit", "daedalus_security_audit_deep"] {
        let tool = tools.iter().find(|tool| tool.name == name).unwrap();
        let payload = if name == "daedalus_site_audit" {
            json!({"url":"https://example.com"})
        } else {
            json!({"code":"let answer = 42;", "focus":"injection"})
        };
        let mut arguments = json!({"body":payload}).as_object().unwrap().clone();
        arguments.insert("X-Agent-Id".into(), json!("fixture-agent"));
        let route = tool
            .route(cfg.base_url.as_ref().unwrap(), &arguments)
            .unwrap();
        assert_eq!(route.headers["x-agent-id"], "fixture-agent");
        assert_eq!(route.body, Some(payload));
        arguments.remove("X-Agent-Id");
        assert!(
            tool.route(cfg.base_url.as_ref().unwrap(), &arguments)
                .is_err()
        );
    }
    // These audits have automated prose but an operator-queue backend.
    for path in ["/v1/prompt-injection-scan", "/v1/mcp-tool-security-audit"] {
        assert_eq!(doc["paths"][path]["post"]["x-backend"], "operator_queue");
        assert!(!tools.iter().any(|tool| tool.path == path));
    }
    for path in [
        "/v1/order-status/{order_id}",
        "/v1/inbox/register",
        "/v1/im/send",
        "/v1/heartbeat/register",
        "/v1/reputation/alert",
        "/v1/sla/monitor",
        "/a2a",
    ] {
        assert!(
            doc["paths"].get(path).is_some(),
            "missing lifecycle witness {path}"
        );
        assert!(!tools.iter().any(|tool| tool.path == path));
    }
    for path in [
        "/v1/inbox/lookup",
        "/v1/mail/keys/lookup",
        "/v1/heartbeat/leaderboard",
        "/v1/tine/key-bind",
        "/v1/pgp/keys/publish",
    ] {
        assert!(
            tools.iter().any(|tool| tool.path == path),
            "public or inline workflow hidden: {path}"
        );
    }
    assert!(!tools.iter().any(|tool| tool.path.starts_with("/v1/wake/")));
}

#[tokio::test]
async fn lonestar_routes_to_the_direct_challenge_resource_instead_of_the_redirecting_gateway() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/lonestar.toml"))
        .await
        .unwrap()
        .settings;
    let document: Value =
        serde_json::from_str(include_str!("fixtures/lonestar_unified_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &document, "lonestar").unwrap();
    let rates = tools.iter().find(|t| t.name == "lonestar_rates").unwrap();
    assert_eq!(rates.path, "/rates/rates");
    let request = rates
        .route(
            cfg.base_url.as_deref().unwrap(),
            json!({}).as_object().unwrap(),
        )
        .unwrap();
    assert_eq!(request.url, "https://rates.lonestaroracle.xyz/rates");
    assert_eq!(request.method, "GET");
    assert!(request.query.is_empty());
    assert!(request.body.is_none());
    assert!(rates.description.contains("$0.05"));
}

#[tokio::test]
async fn stabletravel_repairs_literal_path_slots_without_changing_vendor_operations() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/stabletravel/provider.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value =
        serde_json::from_str(include_str!("../providers/stabletravel/openapi.json")).unwrap();
    let witness: Value =
        serde_json::from_str(include_str!("fixtures/catalogs/stabletravel-paths.json")).unwrap();
    for (original_path, original_item) in witness["paths"].as_object().unwrap() {
        let repaired_path = doc["x-treazury-provenance"]["path_repairs"][original_path]
            .as_str()
            .unwrap();
        assert!(doc["paths"].get(original_path).is_none());
        let mut repaired_item = doc["paths"][repaired_path].clone();
        for (method, operation) in repaired_item.as_object_mut().unwrap() {
            let params = operation["parameters"].as_array_mut().unwrap();
            let slots: Vec<_> = params.iter().filter(|p| p["in"] == "path").collect();
            assert!(!slots.is_empty());
            for param in slots {
                assert_eq!(param["required"], true);
                assert!(
                    repaired_path.contains(&format!("{{{}}}", param["name"].as_str().unwrap()))
                );
            }
            params.retain(|p| p["in"] != "path");
            if original_item[method].get("parameters").is_none() {
                assert!(params.is_empty());
                operation.as_object_mut().unwrap().remove("parameters");
            }
        }
        assert_eq!(&repaired_item, original_item);
    }
    let tools = catalog::build_tools(&cfg, &doc, "stabletravel").unwrap();
    for (path, args, suffix) in [
        (
            "/api/flightaware/flights/{ident}",
            json!({"ident":"UAL123"}),
            "/api/flightaware/flights/UAL123",
        ),
        (
            "/api/flightaware/airports/{id}/routes/{dest_id}",
            json!({"id":"KJFK", "dest_id":"KLAX"}),
            "/api/flightaware/airports/KJFK/routes/KLAX",
        ),
        (
            "/api/seats-aero/trips/{id}",
            json!({"id":"availability/123"}),
            "/api/seats-aero/trips/availability%2F123",
        ),
        (
            "/api/flightaware/history/aircraft/{registration}/last-flight",
            json!({"registration":"N12345"}),
            "/api/flightaware/history/aircraft/N12345/last-flight",
        ),
        (
            "/api/flightaware/disruption-counts/{entity_type}/{id}",
            json!({"entity_type":"origin", "id":"KJFK"}),
            "/api/flightaware/disruption-counts/origin/KJFK",
        ),
    ] {
        let tool = tools.iter().find(|t| t.path == path).unwrap();
        let route = tool
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.url, format!("https://stabletravel.dev{suffix}"));
        assert!(route.query.is_empty());
        assert!(
            tool.route(
                cfg.base_url.as_ref().unwrap(),
                json!({}).as_object().unwrap()
            )
            .is_err()
        );
    }
    let intent = tools
        .iter()
        .find(|t| t.name == "stabletravel_flightaware_flights_ident_intents")
        .unwrap();
    let route = intent
        .route(
            cfg.base_url.as_ref().unwrap(),
            json!({"ident":"UAL123", "body":{"ident":"UAL123", "intent":"departed"}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        route.url,
        "https://stabletravel.dev/api/flightaware/flights/UAL123/intents"
    );
    assert_eq!(
        route.body.unwrap(),
        json!({"ident":"UAL123", "intent":"departed"})
    );
    assert!(intent.description.contains("write operation"));
    let search = tools
        .iter()
        .find(|t| t.name == "stabletravel_google_flights_search")
        .unwrap();
    assert!(
        body_schema(search)["properties"]["return_date"]["description"]
            .as_str()
            .unwrap()
            .contains("default")
    );
    let route = search.route(cfg.base_url.as_ref().unwrap(),
        json!({"departure_id":"JFK", "arrival_id":"LAX", "outbound_date":"2026-12-01", "type":"2"}).as_object().unwrap()).unwrap();
    assert_eq!(route.query["type"], "2");
    assert!(search.description.contains("$0.02"));
    for tool in tools.iter().filter(|t| t.path.ends_with("/map")) {
        assert!(tool.response_mapping.is_none());
    }
}

#[tokio::test]
async fn coinmarketcap_projects_keyless_paths_without_losing_dex_request_contracts() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/coinmarketcap/provider.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value =
        serde_json::from_str(include_str!("../providers/coinmarketcap/openapi.json")).unwrap();
    let witness: Value = serde_json::from_str(include_str!(
        "fixtures/catalogs/coinmarketcap-projection.json"
    ))
    .unwrap();
    for path in ["/v1/dex/search", "/v4/dex/pairs/quotes/latest"] {
        assert_eq!(
            doc["paths"][format!("/x402{path}")]["get"]["parameters"],
            witness["standard"]["paths"][path]["get"]["parameters"]
        );
        assert_eq!(
            doc["paths"][format!("/x402{path}")]["get"]["security"],
            json!([])
        );
    }
    let holder_path = "/v1/dex/holders/list";
    assert_eq!(
        doc["paths"][format!("/public-api{holder_path}")]["post"]["requestBody"],
        witness["public"]["paths"][holder_path]["post"]["requestBody"]
    );
    let tools = catalog::build_tools(&cfg, &doc, "coinmarketcap").unwrap();
    for tool in tools.iter().filter(|tool| tool.path.starts_with("/x402/")) {
        assert!(tool.description.contains("$0.01"));
        let public_path = tool.path.replacen("/x402/", "/public-api/", 1);
        assert!(tools.iter().any(|public| public.path == public_path));
        assert!(!tool.description.contains("Plan credit use"));
        assert!(!tool.description.contains("API plans"));
    }
    let dex = tools
        .iter()
        .find(|t| t.name == "coinmarketcap_v4_dex_pairs_quotes_latest")
        .unwrap();
    assert!(body_schema(dex)["properties"].get("pair_address").is_none());
    let args =
        json!({"contract_address":"0x0000000000000000000000000000000000000001", "network_id":"1"});
    let route = dex
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(
        route.url,
        "https://pro-api.coinmarketcap.com/x402/v4/dex/pairs/quotes/latest"
    );
    assert_eq!(serde_json::to_value(route.query).unwrap(), args);
    assert!(dex.description.contains("$0.01"));
    let public = tools
        .iter()
        .find(|t| t.path == "/public-api/v3/cryptocurrency/listings/latest")
        .unwrap();
    assert!(public.description.contains("free [spec]"));
    assert!(
        tools
            .iter()
            .any(|t| t.path == "/x402/v3/cryptocurrency/listings/latest")
    );
    for path in [
        "/public-api/v1/dex/holders/list",
        "/public-api/v1/dex/holders/detail",
    ] {
        let tool = tools.iter().find(|t| t.path == path).unwrap();
        assert_eq!(tool.method, "POST");
        assert!(tool.has_body);
    }
    assert!(!tools.iter().any(|t| !t.path.starts_with("/x402/")
        && !t.path.starts_with("/public-api/")
        && t.help_url.is_none()));
}

#[tokio::test]
async fn ax1_projects_external_request_and_preserves_free_receipt_routing() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/ax1/provider.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value = serde_json::from_str(include_str!("../providers/ax1/openapi.json")).unwrap();
    let witness: Value =
        serde_json::from_str(include_str!("fixtures/catalogs/ax1-request-branches.json")).unwrap();
    let path = "/api/dashboard/q-verdict/resource";
    assert_eq!(
        doc["paths"][path]["post"]["requestBody"]["content"]["application/json"]["schema"],
        witness["anyOf"][0]
    );
    assert_eq!(witness["anyOf"][0]["required"], json!(["tokenAddress"]));
    assert_eq!(
        witness["anyOf"][1]["required"],
        json!(["requestKey", "tokenAddress"])
    );
    let tools = catalog::build_tools(&cfg, &doc, "ax1").unwrap();
    let buy = tools.iter().find(|t| t.name == "ax1_resource").unwrap();
    assert!(
        buy.description
            .contains("No account or Privy session is required")
    );
    assert!(buy.description.contains("requestKey is optional"));
    assert!(buy.description.contains("new purchase"));
    assert!(!buy.description.contains("Console mode"));
    assert!(!buy.description.contains("Paid execution still requires"));
    assert_eq!(body_schema(buy)["required"], json!(["tokenAddress"]));
    assert!(
        body_schema(buy)["properties"]
            .get("PAYMENT-SIGNATURE")
            .is_none()
    );
    assert_eq!(
        body_schema(buy)["properties"]["chain"]["enum"],
        json!(["base", "solana"])
    );
    let payload =
        json!({"tokenAddress":"So11111111111111111111111111111111111111112", "chain":"solana"});
    let args = json!({"body":payload});
    let route = buy
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(
        route.url,
        "https://www.ax1.vc/api/dashboard/q-verdict/resource"
    );
    assert_eq!(route.body.unwrap(), payload);
    let poll = tools
        .iter()
        .find(|t| t.name == "ax1_operations_operationid")
        .unwrap();
    assert_eq!(poll.method, "GET");
    let route = poll
        .route(
            cfg.base_url.as_ref().unwrap(),
            json!({"operationId":"00000000-0000-0000-0000-000000000001"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        route.url,
        "https://www.ax1.vc/api/q-verdict/operations/00000000-0000-0000-0000-000000000001"
    );
    assert!(route.headers.is_empty());
    assert!(
        !tools
            .iter()
            .any(|t| t.path.starts_with("/api/dashboard/q-verdict/runs"))
    );
}

#[tokio::test]
async fn nansen_keeps_keyless_analytics_without_api_key_or_sse_lifecycles() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/nansen.toml"))
        .await
        .unwrap()
        .settings;
    let mut doc: Value = serde_json::from_str(include_str!(
        "fixtures/catalogs/nansen-keyless-contracts.json"
    ))
    .unwrap();
    // Keep future keyless search outside the three authenticated helper exclusions.
    doc["paths"]["/api/v1/search/synthetic-keyless"] =
        json!({"post":{"summary":"Synthetic future keyless research"}});
    let tools = catalog::build_tools(&cfg, &doc, "nansen").unwrap();
    let holdings = tools
        .iter()
        .find(|t| t.path == "/api/v1/smart-money/holdings")
        .unwrap();
    let args = json!({"chains":["ethereum"],"pagination":{"page":1,"per_page":10}});
    let route = holdings
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(
        route.url,
        "https://api.nansen.ai/api/v1/smart-money/holdings"
    );
    assert_eq!(route.body.unwrap(), args);
    assert!(route.headers.is_empty());
    assert!(holdings.description.contains("$0.05"));
    assert!(tools.iter().any(|t| t.path == "/api/v1/perp-screener"));
    assert!(
        tools
            .iter()
            .any(|t| t.path == "/api/v1/search/synthetic-keyless")
    );
    let holders = tools
        .iter()
        .find(|t| t.path == "/api/v1/tgm/holders")
        .unwrap();
    assert!(
        body_schema(holders)["properties"]["premium_labels"]["description"]
            .as_str()
            .unwrap()
            .contains("paid plan")
    );
    for path in [
        "/api/v1/account",
        "/api/v1/feedback",
        "/api/v1/smart-alert",
        "/api/v1/trade/execute",
        "/api/v1/perp/order",
        "/api/v1/agent/fast",
        "/api/v1/profiler/address/labels",
        "/api/v1/portfolio/defi-holdings",
        "/api/v1/search/general",
    ] {
        assert!(doc["paths"][path].is_object());
        assert!(!tools.iter().any(|t| t.path == path), "{path}");
    }
}

#[tokio::test]
async fn blockrun_adds_completed_model_gateways_without_transaction_broadcasts() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/blockrun.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value =
        serde_json::from_str(include_str!("fixtures/catalogs/blockrun-gateways.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "blockrun").unwrap();
    for (name, args) in [
        (
            "blockrun_messages",
            json!({"model":"anthropic/claude-haiku-4.5", "max_tokens":16,
            "messages":[{"role":"user","content":"Hello"}], "stream":false}),
        ),
        (
            "blockrun_responses",
            json!({"model":"openai/gpt-4.1-mini", "input":"Hello", "stream":false}),
        ),
    ] {
        let tool = tools.iter().find(|t| t.name == name).unwrap();
        assert!(
            body_schema(tool)["properties"]["stream"]["description"]
                .as_str()
                .unwrap()
                .contains("false")
        );
        let route = tool
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.body.unwrap(), args);
        assert_eq!(route.url, format!("https://blockrun.ai{}", tool.path));
    }
    assert!(doc["paths"]["/api/v1/rpc/ethereum"].is_object());
    assert!(!tools.iter().any(|t| t.path.starts_with("/api/v1/rpc/")));
}

#[tokio::test]
async fn new_intelligence_providers_preserve_paid_and_public_workflows() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (provider, captured) in [
        (
            "agdata",
            include_str!("fixtures/catalogs/agdata-contracts.json"),
        ),
        (
            "degenscan",
            include_str!("fixtures/catalogs/degenscan-contracts.json"),
        ),
        (
            "marketintelligence",
            include_str!("fixtures/catalogs/marketintelligence-contracts.json"),
        ),
    ] {
        let cfg = config::load(&root.join(format!("providers/{provider}.toml")))
            .await
            .unwrap()
            .settings;
        let doc: Value = serde_json::from_str(captured).unwrap();
        let tools = catalog::build_tools(&cfg, &doc, provider).unwrap();
        let by_name = |name: &str| tools.iter().find(|tool| tool.name == name).unwrap();
        match provider {
            "agdata" => {
                for name in ["agdata_screenshot", "agdata_mpp_screenshot"] {
                    let tool = by_name(name);
                    assert!(
                        body_schema(tool)["properties"]["format"]["enum"]
                            .as_array()
                            .unwrap()
                            .contains(&json!("pdf"))
                    );
                    assert!(
                        body_schema(tool)["properties"]["format"]["description"]
                            .as_str()
                            .unwrap()
                            .contains("imageBase64")
                    );
                    assert!(tool.response_mapping.is_none());
                    let route = tool
                        .route(
                            cfg.base_url.as_ref().unwrap(),
                            json!({"url":"https://example.com", "format":"pdf"})
                                .as_object()
                                .unwrap(),
                        )
                        .unwrap();
                    assert_eq!(route.url, format!("https://agdata.shveik.dev{}", tool.path));
                    assert_eq!(route.body.unwrap()["format"], "pdf");
                    assert!(route.headers.contains_key("idempotency-key"));
                }
                assert_eq!(by_name("agdata_endpoints").path, "/endpoints");
            }
            "degenscan" => {
                for (suffix, price) in [
                    ("funding_matrix", "$0.03"),
                    ("xdex", "$0.05"),
                    ("spot_perp", "$0.03"),
                    ("history_coin", "$0.02"),
                    ("naked", "$0.01"),
                    ("watchdog", "$0.01"),
                ] {
                    let tool = by_name(&format!("degenscan_carry_{suffix}"));
                    assert!(tool.description.contains(price));
                    assert!(tool.input_schema["properties"].get("X-API-KEY").is_none());
                }
                assert_eq!(by_name("degenscan_oracle_forecast").method, "POST");
                let poll = by_name("degenscan_oracle_forecast_id");
                let route = poll
                    .route(
                        cfg.base_url.as_ref().unwrap(),
                        json!({"id":"forecast/123"}).as_object().unwrap(),
                    )
                    .unwrap();
                assert_eq!(
                    route.url,
                    "https://intel.degenscan.io/v1/oracle/forecast/forecast%2F123"
                );
                assert!(
                    !tools
                        .iter()
                        .any(|tool| tool.path.starts_with("/v1/keys") || tool.path == "/mcp")
                );
            }
            "marketintelligence" => {
                let scan = by_name("marketintelligence_intelligence_opportunities");
                assert_eq!(scan.method, "POST");
                assert!(scan.description.contains("$0.03"));
                let args = json!({"objective":"unusual_buying", "universe":["ETHUSD"],
                    "constraints":{"window":"15m", "minIndependentSources":2}});
                let route = scan
                    .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
                    .unwrap();
                assert_eq!(route.body.unwrap(), args);
                assert!(route.query.is_empty());
                assert_eq!(by_name("marketintelligence_feedback").method, "GET");
                assert_eq!(by_name("marketintelligence_alerts").method, "GET");
                assert_eq!(by_name("marketintelligence_gifts_config").method, "GET");
                assert!(!tools.iter().any(|tool| {
                    tool.path.starts_with("/api/v1/alerts/subscriptions")
                        || tool.path.starts_with("/api/v1/credits/buy")
                        || tool.path.starts_with("/mcp")
                }));
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn voipstore_routes_purchases_with_managed_keys_and_excludes_prepaid_topups() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/voipstore.toml"))
        .await
        .unwrap()
        .settings;
    let mut doc: Value =
        serde_json::from_str(include_str!("fixtures/voipstore_openapi.json")).unwrap();
    for path in ["/agent/v1/orders", "/agent/v1/topup"] {
        assert!(
            doc["paths"][path]["post"]["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["in"] == "header" && p["required"] == true)
        );
    }
    // Keep future compatible routes while excluding the prepaid funding namespace.
    for path in [
        "/agent/v1/orders/history",
        "/agent/v1/topup-info",
        "/public/status",
        "/agent/v1/topup/status",
    ] {
        doc["paths"][path] = json!({"get":{"summary":"Public read"}});
    }
    doc["paths"]["/agent/v1/topup"]["get"] = json!({"summary":"Future prepaid workflow"});
    let tools = catalog::build_tools(&cfg, &doc, "voipstore").unwrap();
    for path in ["/agent/v1/topup", "/agent/v1/topup/status"] {
        assert!(!tools.iter().any(|t| t.path == path));
    }
    for path in [
        "/agent/v1/orders/history",
        "/agent/v1/topup-info",
        "/public/status",
    ] {
        assert!(tools.iter().any(|t| t.path == path && t.method == "GET"));
    }
    let catalog = tools
        .iter()
        .find(|t| t.name == "voipstore_catalog")
        .unwrap();
    let route = catalog
        .route(
            cfg.base_url.as_ref().unwrap(),
            json!({"service":"whatsapp","country":"IT"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(route.url, "https://api.voipstore.xyz/agent/v1/catalog");
    assert_eq!(route.query["country"], "IT");
    assert!(catalog.description.contains("$0.002"));
    let quote = tools.iter().find(|t| t.name == "voipstore_quote").unwrap();
    let route = quote
        .route(
            cfg.base_url.as_ref().unwrap(),
            json!({"service_id":1012,"country_id":1,"operator":"any"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(route.url, "https://api.voipstore.xyz/agent/v1/quote");
    assert_eq!(route.query["service_id"], 1012);
    assert_eq!(route.query["country_id"], 1);
    assert_eq!(route.query["operator"], "any");
    let purchase = tools.iter().find(|t| t.name == "voipstore_orders").unwrap();
    assert_eq!(purchase.method, "POST");
    assert!(
        purchase.input_schema["properties"]
            .get("X-Quote-Id")
            .is_some()
    );
    assert!(
        purchase.input_schema["properties"]
            .get("Idempotency-Key")
            .is_none()
    );
    let args =
        json!({"service_id":1012,"country_id":1,"operator":"any","X-Quote-Id":"q_from_quote"});
    let route = purchase
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.url, "https://api.voipstore.xyz/agent/v1/orders");
    assert_eq!(
        serde_json::to_value(&route.query).unwrap(),
        json!({"service_id":1012,"country_id":1,"operator":"any"})
    );
    assert_eq!(route.headers["x-quote-id"], "q_from_quote");
    assert!(uuid::Uuid::parse_str(&route.headers["idempotency-key"]).is_ok());
    assert!(route.body.is_none());
    assert!(
        purchase
            .route(
                cfg.base_url.as_ref().unwrap(),
                json!({"service_id":1012,"country_id":1})
                    .as_object()
                    .unwrap()
            )
            .is_err()
    );
    let status = tools
        .iter()
        .find(|t| t.name == "voipstore_orders_order_id")
        .unwrap();
    let route = status
        .route(
            cfg.base_url.as_ref().unwrap(),
            json!({"order_id":"external/order"}).as_object().unwrap(),
        )
        .unwrap();
    assert_eq!(
        route.url,
        "https://api.voipstore.xyz/agent/v1/orders/external%2Forder"
    );
    assert!(route.query.is_empty());
    assert!(route.body.is_none());
    assert!(status.description.contains("$0.001"));
    assert!(
        tools
            .iter()
            .find(|t| t.name == "voipstore_help")
            .unwrap()
            .description
            .contains("unavailable through this provider")
    );
}

#[test]
fn reviewed_provider_scope_matches_explicit_paid_preset() {
    use std::collections::BTreeSet;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let coverage: Vec<Value> = serde_json::from_str(include_str!("live/coverage.json")).unwrap();
    let exclusions: Vec<Value> =
        serde_json::from_str(include_str!("live/coverage_exclusions.json")).unwrap();
    let preset: toml::Value =
        toml::from_str(include_str!("live/integration/providers.example.toml")).unwrap();
    let cases: BTreeSet<_> = preset["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| case["id"].as_str().unwrap())
        .collect();
    let mut accounted = BTreeSet::new();
    let mut paid = BTreeSet::new();
    for row in coverage.iter().chain(&exclusions) {
        assert!(!row["reason"].as_str().unwrap().trim().is_empty());
        let config = row["config"].as_str().unwrap();
        assert!(
            root.join(config).is_file(),
            "missing scoped config {config}"
        );
        assert!(accounted.insert(config));
        if let Some(case) = row["case"].as_str() {
            assert!(
                cases.contains(case),
                "missing reviewed provider case {case}"
            );
            assert!(paid.insert(case));
        }
    }
    let selected: BTreeSet<_> = cases
        .into_iter()
        .filter(|id| id.starts_with("sweep_"))
        .collect();
    assert_eq!(
        paid, selected,
        "provider scope must match the paid preset exactly"
    );
    assert_eq!(paid.len(), 21);
}

#[tokio::test]
async fn directory_defaults_include_public_operations_and_exclude_ownership() {
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/x402-list.toml"))
        .await
        .unwrap()
        .settings;
    let mut doc: Value =
        serde_json::from_str(include_str!("fixtures/x402_list_openapi.json")).unwrap();
    doc["paths"]["/services"]["post"] = serde_json::json!({"description":"new supported request"});
    doc["paths"]["/services/new-public-read"] =
        serde_json::json!({"get":{"description":"new route"}});
    let tools = catalog::build_tools(&cfg, &doc, "x402_list").unwrap();
    assert!(tools.iter().any(|t| t.path == "/services/new-public-read"));
    for path in ["/assess", "/suggestions", "/submit"] {
        assert!(tools.iter().any(|t| t.path == path && t.method == "POST"));
    }
    let submit = tools.iter().find(|tool| tool.path == "/submit").unwrap();
    assert!(submit.whole_body.as_ref().unwrap().required);
    assert_eq!(
        body_schema(submit)["oneOf"],
        serde_json::json!([
            doc["components"]["schemas"]["ServiceSubmissionRequest"],
            doc["components"]["schemas"]["FacilitatorSubmissionRequest"]
        ])
    );
    for payload in [
        serde_json::json!({"url":"https://api.example.com","email":"operator@example.com","service_name":"Example","description":"Public API","website_url":"https://example.com","category":"AI","endpoints":["/read"]}),
        serde_json::json!({"type":"facilitator","email":"operator@example.com","facilitator_name":"Example","website_url":"https://example.com","settler_addresses":["0x1111111111111111111111111111111111111111"],"networks":["base"]}),
    ] {
        let request = submit
            .route(
                cfg.base_url.as_deref().unwrap(),
                serde_json::json!({"body":payload}).as_object().unwrap(),
            )
            .unwrap();
        assert_eq!(request.url, "https://x402-list.com/api/v1/submit");
        assert_eq!(request.method, "POST");
        assert_eq!(request.body, Some(payload));
        assert!(request.query.is_empty() && request.headers.is_empty());
    }
    assert!(submit.description.contains("nonrefundable $1"));
    assert!(
        !cfg.recommended_tools
            .iter()
            .any(|name| name == "x402_list_submit")
    );
    for path in [
        "/services/{slug}/verify-ownership",
        "/services/{slug}/request-update",
        "/services/{slug}/reissue-token",
    ] {
        assert!(
            doc["paths"][path].is_object(),
            "missing ownership witness {path}"
        );
        assert!(!tools.iter().any(|t| t.path == path), "{path}");
    }
    assert!(tools.iter().any(|t| t.path == "/services/{slug}/scores"));
    let details = tools.iter().find(|t| t.path == "/services/{slug}").unwrap();
    let route = details
        .route(
            cfg.base_url.as_ref().unwrap(),
            serde_json::json!({"slug":"vendor/test"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        route.url,
        "https://x402-list.com/api/v1/services/vendor%2Ftest"
    );
    let search = tools.iter().find(|t| t.path == "/services").unwrap();
    let route = search
        .route(
            cfg.base_url.as_ref().unwrap(),
            serde_json::json!({"network":"BSE","limit":2})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(route.query["network"], "BSE");
    assert_eq!(route.query["limit"], 2);
}

#[tokio::test]
async fn exa_curates_paid_operations_and_preserves_request_contracts() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let cfg = config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/exa.toml"))
        .await
        .unwrap()
        .settings;
    let mut doc: Value = serde_json::from_str(include_str!("fixtures/exa_openapi.json")).unwrap();
    // New diagnostic methods and same-prefix subroutes must not enlarge the default catalog.
    doc["paths"]["/search"]["get"] = json!({"summary":"Diagnostic"});
    doc["paths"]["/search/debug"] = json!({"post":{"summary":"Diagnostic"}});
    doc["paths"]["/health"] = json!({"get":{"summary":"Health"}});
    let tools = catalog::build_tools(&cfg, &doc, "exa").unwrap();
    assert_eq!(
        tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["exa_contents", "exa_search", "exa_help"]
    );
    for path in ["/answer", "/batches", "/batches/{id}"] {
        assert!(
            doc["paths"][path].is_object(),
            "missing auth/job witness {path}"
        );
        assert!(!tools.iter().any(|t| t.path == path));
    }
    let contents = &tools[0];
    assert_eq!(
        body_schema(contents)["oneOf"],
        json!([{"required":["ids"]},{"required":["urls"]}])
    );
    assert_eq!(body_schema(contents)["properties"]["urls"]["minItems"], 1);
    assert!(contents.description.contains("exactly one"));
    let args = json!({"urls":["https://example.com/a?b=1"],"highlights":{"query":"context"},"maxAgeHours":0});
    let routed = contents
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(routed.url, "https://api.exa.ai/contents");
    assert_eq!(routed.method, "POST");
    assert_eq!(routed.body, Some(args));
    assert!(routed.query.is_empty());
    let search = &tools[1];
    assert!(search.description.contains("$0.007"));
    assert!(search.description.contains("$0.015"));
    assert!(
        search
            .description
            .contains("Lite and legacy instant start at $0.004 per request")
    );
    assert!(
        search
            .description
            .contains("$0.001 per requested result, up to 10")
    );
    assert_eq!(body_schema(search)["required"], json!(["query"]));
    assert!(
        body_schema(search)["properties"]["stream"]["description"]
            .as_str()
            .unwrap()
            .contains("false")
    );
    let args = json!({"query":"rust","numResults":3,"contents":{"highlights":true},"stream":false});
    assert_eq!(
        search
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap()
            .body,
        Some(args)
    );
    assert_eq!(
        tools[2].help_url.as_deref(),
        Some("https://exa.ai/docs/integrations/payments/x402/quickstart.md")
    );
    assert!(
        tools
            .iter()
            .all(|t| !t.input_schema.to_string().contains("$ref"))
    );
}

#[test]
fn optional_body_presence_alternatives_stay_body_local_beside_query_inputs() {
    use serde_json::json;
    use x402_treazury::catalog::{self, Config};
    for keyword in ["oneOf", "anyOf", "allOf"] {
        let mut schema = json!({"type":"object","properties":{"ids":{"type":"array","items":{"type":"string"}},"urls":{"type":"array","items":{"type":"string"}}}});
        schema[keyword] = json!([{"required":["ids"]},{"required":["urls"]}]);
        let doc = json!({"openapi":"3.1.0","paths":{"/contents":{"post":{
            "parameters":[{"name":"ids","in":"query","schema":{"type":"string"}}],
            "requestBody":{"content":{"application/json":{"schema":schema}}}
        }}}});
        let tools = catalog::build_tools(&Config::default(), &doc, "test").unwrap();
        let tool = &tools[0];
        assert_eq!(
            body_schema(tool)[keyword],
            json!([{"required":["ids"]},{"required":["urls"]}])
        );
        let args = json!({"ids":"query value","body":{"ids":["document"]}});
        let route = tool
            .route("https://example.com", args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.query["ids"], "query value");
        assert_eq!(route.body, Some(json!({"ids":["document"]})));
    }
}

#[tokio::test]
async fn oneshot_keeps_synchronous_search_without_authenticated_job_workflows() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let cfg = config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/oneshot.toml"))
        .await
        .unwrap()
        .settings;
    let mut doc: Value =
        serde_json::from_str(include_str!("fixtures/oneshot_openapi.json")).unwrap();
    // A new diagnostic method or nested paid route must not expand the catalog.
    doc["paths"]["/v1/tools/search"]["get"] = json!({"summary":"Search diagnostics"});
    doc["paths"]["/v1/tools/search/jobs"] = json!({"post":{"summary":"New public read"}});
    let tools = catalog::build_tools(&cfg, &doc, "oneshot").unwrap();
    assert!(tools.iter().any(|t| t.name == "oneshot_health"));
    assert!(tools.iter().any(|t| t.path == "/v1/soul/{wallet}"));
    assert!(
        tools
            .iter()
            .any(|t| t.path == "/.well-known/acp/manifest.json")
    );
    assert!(
        !tools.iter().any(
            |t| t.path.contains("/jobs") || (t.path == "/v1/tools/search" && t.method == "GET")
        )
    );
    for path in [
        "/.well-known/acp/manifest.json",
        "/health",
        "/v1/soul",
        "/v1/soul/browse",
        "/v1/soul/search",
        "/v1/soul/service-types",
        "/v1/soul/stats",
        "/v1/soul/templates",
        "/v1/soul/{wallet}",
        "/v1/stats",
        "/v1/status",
    ] {
        assert!(doc["paths"][path].is_object());
        assert!(
            tools.iter().any(|t| t.path == path && t.method == "GET"),
            "{path}"
        );
    }
    for path in ["/v1/tools/research", "/v1/requests/{id}"] {
        assert!(doc["paths"][path].is_object());
        assert!(!tools.iter().any(|t| t.path == path));
    }
    let search = tools.iter().find(|t| t.name == "oneshot_search").unwrap();
    assert_eq!(body_schema(search)["required"], json!(["query"]));
    assert_eq!(body_schema(search)["properties"]["query"]["minLength"], 1);
    assert_eq!(body_schema(search)["properties"]["query"]["maxLength"], 500);
    assert_eq!(
        body_schema(search)["properties"]["max_results"]["maximum"],
        20
    );
    assert_eq!(
        body_schema(search)["properties"]["max_results"]["default"],
        5
    );
    assert!(search.param_routes.is_empty());
    assert_eq!(search.whole_body.as_ref().unwrap().name, "body");
    assert!(!search.whole_body.as_ref().unwrap().required);
    let body = json!({"query":"Rust MCP integration","max_results":3});
    let args = json!({"body":body});
    let routed = search
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(routed.url, "https://win.oneshotagent.com/v1/tools/search");
    assert_eq!(routed.method, "POST");
    assert_eq!(routed.body, Some(body));
    assert!(routed.query.is_empty());
    assert!(search.description.contains("$0.001"));
    assert!(!search.description.contains("securitySchemes"));
    assert_eq!(
        tools.last().unwrap().help_url.as_deref(),
        Some("https://docs.oneshotagent.com/api-reference/web-search.md")
    );
}

#[tokio::test]
async fn stableenrich_keeps_sync_images_and_json_without_async_workflows() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let mut cfg =
        config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/stableenrich.toml"))
            .await
            .unwrap()
            .settings;
    let mut doc: Value =
        serde_json::from_str(include_str!("fixtures/stableenrich_openapi.json")).unwrap();
    doc["paths"]["/api/health"] = json!({"get":{"summary":"Health"}});
    doc["paths"]["/api/exa/search"]["get"] = json!({"summary":"Search diagnostics"});
    doc["paths"]["/api/exa/new-read"] = json!({"post":{"summary":"New public read"}});
    // Synthetic public metadata witnesses, not claims about the captured inventory.
    for path in [
        "/api/hunter/new-read",
        "/api/cloudflare/public-info",
        "/api/google-maps/aerial-view/public-info",
    ] {
        doc["paths"][path] = json!({"get":{"summary":"Public metadata","security":[]}});
    }
    let tools = catalog::build_tools(&cfg, &doc, "stableenrich").unwrap();
    assert!(tools.iter().any(|t| t.path == "/api/health"));
    assert!(tools.iter().any(|t| t.path == "/api/exa/new-read"));
    for path in [
        "/api/hunter/new-read",
        "/api/cloudflare/public-info",
        "/api/google-maps/aerial-view/public-info",
    ] {
        assert!(tools.iter().any(|t| t.path == path), "{path}");
    }
    for path in [
        "/api/cloudflare/crawl",
        "/api/cloudflare/jobs",
        "/api/hunter/email-verifier",
        "/api/hunter/email-verifier/jobs/{jobId}",
        "/api/google-maps/aerial-view/render-video",
        "/api/google-maps/aerial-view/lookup-video",
    ] {
        assert!(doc["paths"][path].is_object());
        assert!(!tools.iter().any(|t| t.path == path), "{path}");
    }
    for path in [
        "/api/google-maps/solar/rgb-image",
        "/api/google-maps/solar/data-layers",
    ] {
        let tool = tools.iter().find(|t| t.path == path).unwrap();
        assert!(tool.response_mapping.is_none()); // Hosted URLs remain ordinary JSON metadata.
    }
    let details = tools
        .iter()
        .find(|t| t.name == "stableenrich_google_maps_place_details_partial")
        .unwrap();
    let routed = details
        .route(
            cfg.base_url.as_ref().unwrap(),
            json!({"placeId":"place/with space"}).as_object().unwrap(),
        )
        .unwrap();
    assert_eq!(routed.method, "GET");
    assert_eq!(
        routed.url,
        "https://stableenrich.dev/api/google-maps/place-details/partial"
    );
    assert_eq!(routed.query["placeId"], "place/with space");
    assert!(routed.body.is_none());
    let search = tools
        .iter()
        .find(|t| t.name == "stableenrich_google_maps_text_search_partial")
        .unwrap();
    let args = json!({"textQuery":"cafes","maxResultCount":3,"locationBias":{"circle":{"center":{"latitude":37.4,"longitude":-122.1},"radius":500.0}}});
    assert_eq!(
        search
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap()
            .body,
        Some(args)
    );
    assert!(search.description.contains("$0.02"));
    let scrape = tools
        .iter()
        .find(|t| t.name == "stableenrich_firecrawl_scrape")
        .unwrap();
    assert!(scrape.description.contains("$0.0126"));
    let exa = tools
        .iter()
        .find(|t| t.name == "stableenrich_exa_search")
        .unwrap();
    assert!(
        body_schema(exa)["properties"]["stream"]["description"]
            .as_str()
            .unwrap()
            .contains("false")
    );
    assert_eq!(
        tools.last().unwrap().help_url.as_deref(),
        Some("https://stableenrich.dev/llms.txt")
    );
    cfg.tags = vec!["Google Maps".into()];
    let selected = catalog::build_tools(&cfg, &doc, "stableenrich").unwrap();
    // Source tag selection keeps the generated help tool; listener positive tags may remove it.
    assert!(
        selected
            .iter()
            .any(|t| t.name == "stableenrich_google_maps_text_search_partial")
    );
    assert!(
        selected
            .iter()
            .all(|t| t.help_url.is_some() || t.path.starts_with("/api/google-maps/"))
    );
}

#[tokio::test]
async fn agent402_exposes_supported_media_json_and_preserves_request_contracts() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let cfg = config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/agent402.toml"))
        .await
        .unwrap()
        .settings;
    assert!(cfg.tags.is_empty());
    let mut doc: Value =
        serde_json::from_str(include_str!("fixtures/agent402_openapi.json")).unwrap();
    doc["paths"]["/api/future-public-read"] = json!({"get":{"tags":["web"]}});
    let tools = catalog::build_tools(&cfg, &doc, "agent402").unwrap();
    for path in [
        "/api/future-public-read",
        "/api/image-resize",
        "/api/image-convert",
        "/api/image-thumbnail",
        "/api/pdf-extract-pages",
        "/api/pdf-rotate",
        "/api/images-to-pdf",
        "/api/audio-normalize",
        "/api/tts",
        "/api/tts-hd",
        "/api/tts-lite",
        "/v1/videos/generations",
        "/api/favicon-grab",
        "/v1/linkedin-article",
        "/api/skill/pdf-pipeline",
        "/api/decide",
        "/api/pdf-merge",
        "/api/audio-convert",
        "/api/onramp-link",
        "/api/skill/media-pipeline",
        "/api/feedback/summary",
    ] {
        assert!(tools.iter().any(|t| t.path == path), "missing {path}");
    }
    for path in [
        "/api/feedback",
        "/api/testnet-fund",
        "/api/my-usage",
        "/api/memory",
        "/api/decide/execute",
        "/v1/audio/speech",
        "/v1/audio/transcriptions",
        "/v1/pro/audio/transcriptions",
    ] {
        assert!(
            doc["paths"][path].is_object(),
            "missing negative witness {path}"
        );
        assert!(!tools.iter().any(|t| t.path == path), "unsupported {path}");
    }
    for path in [
        "/api/image-resize",
        "/api/image-convert",
        "/api/image-thumbnail",
    ] {
        let tool = tools.iter().find(|t| t.path == path).unwrap();
        assert!(
            body_schema(tool)["properties"]["format"]["description"]
                .as_str()
                .unwrap()
                .contains("Choose png or jpeg")
        );
    }
    let messages = tools.iter().find(|t| t.path == "/v1/messages").unwrap();
    assert!(
        body_schema(messages)["properties"]["stream"]["description"]
            .as_str()
            .unwrap()
            .contains("false")
    );
    let search = tools.iter().find(|t| t.name == "agent402_search").unwrap();
    let routed = search
        .route(
            cfg.base_url.as_ref().unwrap(),
            json!({"q":"Rust & MCP","count":3}).as_object().unwrap(),
        )
        .unwrap();
    assert_eq!(routed.method, "GET");
    assert_eq!(routed.query["q"], "Rust & MCP");
    assert!(routed.body.is_none());
    let chat = tools
        .iter()
        .find(|t| t.name == "agent402_chat_completions")
        .unwrap();
    let payload = json!({"messages":[{"role":"user","content":"Hello"}],"max_tokens":32});
    let args = json!({"body":payload});
    assert_eq!(
        chat.route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap()
            .body,
        Some(payload)
    );
    for path in [
        "/api/image-crop",
        "/api/image-gen",
        "/api/image-gen-hd",
        "/api/image-gen-premium",
        "/v1/images/generations",
        "/v1/images/fast",
        "/v1/images/pro",
    ] {
        assert!(
            tools
                .iter()
                .find(|t| t.path == path)
                .unwrap()
                .response_mapping
                .is_some()
        );
    }
    // Encoded media in an ordinary JSON envelope stays readable JSON; it is not
    // automatically decoded into an MCP image or treated as raw binary.
    let pdf = tools.iter().find(|t| t.path == "/api/pdf-merge").unwrap();
    let output = x402_treazury::output::HttpOutput {
        observed_price: None,
        advisories: vec![],
        bytes: serde_json::to_vec(&json!({"pages":2,"bytes":3,"pdfBase64":"YWJj"})).unwrap(),
        mime_type: Some("application/json".into()),
        paid_submission: false,
        relay_payment_may_have_occurred: false,
    }
    .render(pdf.response_mapping.as_ref(), &pdf.image_limits)
    .unwrap();
    assert!(output.text.contains("YWJj"));
    assert!(output.images.is_empty());
    let mut alias = cfg.clone();
    alias.prefix = Some("custom".into());
    alias.tags = vec!["payments".into()];
    let selected = catalog::build_tools(&alias, &doc, "custom").unwrap();
    assert!(selected.iter().any(|t| t.path == "/api/feedback/summary"));
    assert!(!selected.iter().any(|t| t.path == "/api/feedback"));
}

#[tokio::test]
async fn agentutility_preserves_aliases_json_modes_and_explicit_recommendations() {
    use x402_treazury::{catalog, config, output::HttpOutput};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut cfg = config::load(&root.join("providers/agentutility/provider.toml"))
        .await
        .unwrap()
        .settings;
    let mut doc: Value =
        serde_json::from_str(include_str!("../providers/agentutility/openapi.json")).unwrap();
    doc["paths"]["/future-public-read"] =
        serde_json::json!({"get":{"summary":"Synthetic public diagnostic"}});
    let all = catalog::build_tools(&cfg, &doc, "agentutility").unwrap();
    for path in [
        "/future-public-read",
        "/dns-lookup",
        "/browser-session",
        "/browser-render",
        "/ipfs-fetch",
        "/ipfs-gateway",
        "/qr-code-generate",
        "/qr-maker",
    ] {
        assert!(all.iter().any(|t| t.path == path), "{path}");
    }
    assert!(!all.iter().any(|t| t.path == "/watch-page"));
    for path in ["/web-search", "/search-web"] {
        let tool = all.iter().find(|t| t.path == path).unwrap();
        let args = serde_json::json!({"query":"Rust MCP","num_results":2,"recency":"week"});
        let route = tool
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.url, format!("https://x402.agentutility.ai{path}"));
        assert_eq!(route.body, Some(args));
        assert!(route.query.is_empty());
        assert_eq!(
            body_schema(tool)["required"],
            doc["paths"][path]["post"]["requestBody"]["content"]["application/json"]["schema"]["required"]
        );
        assert!(tool.description.contains("$0.006"));
    }
    assert_eq!(
        doc["paths"]["/search-web"]["post"]["x-agentutility-alias-of"],
        "web-search"
    );
    cfg.use_recommended_tools = true;
    let selected = catalog::build_tools(&cfg, &doc, "agentutility").unwrap();
    assert!(selected.iter().any(|t| t.path == "/web-search"));
    assert!(
        !selected
            .iter()
            .any(|t| t.path == "/dns-lookup" || t.path == "/search-web")
    );
    cfg.use_recommended_tools = false;
    let keywords = all.iter().find(|t| t.path == "/keyword-suggest").unwrap();
    assert_eq!(
        body_schema(keywords)["anyOf"],
        serde_json::json!([{"required":["query"]},{"required":["keyword"]}])
    );
    cfg.tags = vec!["synthforge".into()];
    let images = catalog::build_tools(&cfg, &doc, "agentutility").unwrap();
    // Hosted URL results require no automatic asset download.
    assert!(
        images
            .iter()
            .any(|t| t.path == "/image-generate" && t.response_mapping.is_none())
    );
    let satellite = all.iter().find(|t| t.path == "/satellite-change").unwrap();
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aP8sAAAAASUVORK5CYII=";
    let body = serde_json::json!({"before":{"data_base64":png,"anchor_date":"2025-05-15"},"after":{"data_base64":png,"anchor_date":"2026-05-15"},"content_type":"image/png","attribution":"Copernicus fixture","license":"CC BY-SA 3.0 IGO"});
    let output = HttpOutput {
        observed_price: None,
        advisories: vec![],
        bytes: serde_json::to_vec(&body).unwrap(),
        mime_type: Some("application/json".into()),
        paid_submission: false,
        relay_payment_may_have_occurred: false,
    }
    .render(satellite.response_mapping.as_ref(), &satellite.image_limits)
    .unwrap();
    assert_eq!(output.images.len(), 2);
    assert!(output.text.contains("Copernicus fixture"));
    assert!(output.text.contains("2025-05-15"));
    assert!(!output.text.contains(png));
}

#[tokio::test]
async fn added_help_tools_build_offline_without_changing_api_routes() {
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for provider in [
        "botsmith",
        "brazilayer",
        "kronos",
        "otto",
        "regimeshift",
        "socialfetch",
        "x402-list",
    ] {
        let mut cfg = config::load(&root.join(format!("providers/{provider}.toml")))
            .await
            .unwrap()
            .settings;
        // Inventory generation never loads the remote help document. Keep a tiny
        // local operation independent of each provider's real selection filters.
        cfg.include.clear();
        cfg.exclude.clear();
        cfg.include_operations.clear();
        cfg.tags.clear();
        cfg.exclude_tags.clear();
        let doc = serde_json::json!({"paths":{"/fixture":{"get":{"summary":"Fixture"}}}});
        let tools = catalog::build_tools(&cfg, &doc, cfg.prefix.as_deref().unwrap()).unwrap();
        assert_eq!(tools.len(), 2, "{provider}");
        assert_eq!(tools[0].path, "/fixture");
        let help = &tools[1];
        assert_eq!(help.help_url, cfg.help_url);
        assert!(
            body_schema(help)["properties"]
                .as_object()
                .unwrap()
                .is_empty()
        );
        assert!(help.param_routes.is_empty());
        assert!(!help.has_body);
        assert!(help.description.contains("cached for this process"));
    }
}

#[tokio::test]
async fn blockrun_fixed_targets_and_hosted_audio_preserve_boundaries() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let name = "blockrun";
    let cfg = config::load(&root.join(format!("providers/{name}.toml")))
        .await
        .unwrap()
        .settings;
    assert!(!cfg.allow_http1 && !cfg.allow_tls12);
    let mut doc: Value = serde_json::from_slice(
        &std::fs::read(root.join(format!("tests/fixtures/{name}_openapi.json"))).unwrap(),
    )
    .unwrap();
    doc["paths"]["/health"] = json!({"get":{"summary":"New diagnostic"}});
    doc["paths"]["/api/v1/new-research"] = json!({"post":{"summary":"New synchronous research"}});
    // Synthetic free image metadata; absent from the captured vendor input.
    doc["paths"]["/api/v1/images/models"] =
        json!({"get":{"summary":"Public image model metadata","security":[]}});
    let tools = catalog::build_tools(&cfg, &doc, name).unwrap();
    assert!(tools.iter().any(|t| t.path == "/api/v1/images/models"));
    assert!(tools.iter().any(|t| t.path == "/health"));
    assert!(tools.iter().any(|t| t.path == "/api/v1/new-research"));
    let help = tools
        .iter()
        .find(|t| t.name == format!("{name}_help"))
        .unwrap();
    assert_eq!(help.help_url, cfg.help_url);
    let t = tools
        .iter()
        .find(|t| t.name == "blockrun_exa_search")
        .unwrap();
    let args = json!({"query":"API documentation","numResults":1});
    let routed = t
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(routed.url, "https://blockrun.ai/api/v1/exa/search");
    assert_eq!(routed.body, Some(args));
    assert!(routed.query.is_empty());
    let chat = tools
        .iter()
        .find(|t| t.name == "blockrun_chat_completions")
        .unwrap();
    assert!(
        body_schema(chat)["properties"]["stream"]["description"]
            .as_str()
            .unwrap()
            .contains("false")
    );
    assert!(
        tools
            .iter()
            .any(|t| t.path == "/api/v1/phone/lookup" && t.has_body)
    );
    for path in [
        "/api/v1/images/generations",
        "/api/v1/images/image2image",
        "/api/v1/audio/generations",
        "/api/v1/videos/generations",
        "/api/v1/modal/sandbox/create",
        "/api/v1/modal/sandbox/status",
        "/api/v1/phone/numbers/buy",
        "/api/v1/zerox/gasless/submit",
        "/api/v1/pm/polymarket/candlesticks/token/0",
    ] {
        assert!(doc["paths"][path].is_object());
        assert!(!tools.iter().any(|t| t.path == path), "{path}");
    }
    assert!(
        !tools
            .iter()
            .any(|t| t.path == "/api/v1/modal/sandbox"
                || t.path.starts_with("/api/v1/modal/sandbox/"))
    );
    for (path, args) in [
        ("/api/v1/audio/speech", json!({"input":"Public fixture"})),
        (
            "/api/v1/audio/sound-effects",
            json!({"text":"Public fixture"}),
        ),
    ] {
        let audio = tools.iter().find(|t| t.path == path).unwrap();
        let route = audio
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.body, Some(args));
        assert!(audio.response_mapping.is_none());
    }
    assert!(!tools.iter().any(|t| t.path == "/api/v1/audio/generations"
        || t.path == "/api/v1/pm/polymarket/candlesticks/token/0"));
    for path in [
        "/api/v1/crypto/price/BTC-USD",
        "/api/v1/crypto/history/BTC-USD",
        "/api/v1/commodity/price/XAU-USD",
        "/api/v1/commodity/history/XAU-USD",
        "/api/v1/fx/price/EUR-USD",
        "/api/v1/fx/history/EUR-USD",
        "/api/v1/pm/binance/candles/BTCUSDT",
        "/api/v1/pm/binance/ticks/BTCUSDT",
    ] {
        let literal = tools.iter().find(|t| t.path == path).unwrap();
        let route = literal
            .route(
                cfg.base_url.as_ref().unwrap(),
                json!({}).as_object().unwrap(),
            )
            .unwrap();
        assert_eq!(route.url, format!("https://blockrun.ai{path}"));
        assert!(
            !body_schema(literal)["properties"]
                .as_object()
                .unwrap()
                .contains_key("symbol")
        );
    }
}

#[tokio::test]
async fn claw402_open_rootdata_bodies_preserve_prose_guided_arguments() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let name = "claw402";
    let cfg = config::load(&root.join(format!("providers/{name}.toml")))
        .await
        .unwrap()
        .settings;
    assert!(!cfg.allow_http1 && !cfg.allow_tls12);
    let mut doc: Value = serde_json::from_slice(
        &std::fs::read(root.join(format!("tests/fixtures/{name}_openapi.json"))).unwrap(),
    )
    .unwrap();
    doc["paths"]["/health"] = json!({"get":{"summary":"New diagnostic"}});
    doc["paths"]["/api/v1/new-research"] = json!({"post":{"summary":"New synchronous research"}});
    let tools = catalog::build_tools(&cfg, &doc, name).unwrap();
    assert!(tools.iter().any(|t| t.path == "/health"));
    assert!(tools.iter().any(|t| t.path == "/api/v1/new-research"));
    let help = tools
        .iter()
        .find(|t| t.name == format!("{name}_help"))
        .unwrap();
    assert_eq!(help.help_url, cfg.help_url);
    let t = tools
        .iter()
        .find(|t| t.name == "claw402_nofx_price_ranking")
        .unwrap();
    let args = json!({"duration":"1h"});
    let routed = t
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(routed.url, "https://claw402.ai/api/v1/nofx/price/ranking");
    assert_eq!(routed.query["duration"], "1h");
    assert!(routed.body.is_none());
    for (suffix, args) in [
        ("search", json!({"query":"Acme", "precise_x_search":true})),
        (
            "project",
            json!({"project_id":42,"include_team":true,"include_investors":true}),
        ),
        (
            "org",
            json!({"org_id":7,"include_team":true,"include_investments":true}),
        ),
        (
            "funding",
            json!({"start_time":1700000000,"end_time":1800000000,"min_amount":100,"max_amount":100000,"project_id":42,"page":1,"page_size":5}),
        ),
    ] {
        let tool = tools
            .iter()
            .find(|t| t.name == format!("claw402_crypto_rootdata_{suffix}"))
            .unwrap();
        assert!(tool.has_body);
        let route = tool
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.body, Some(args));
        assert!(route.query.is_empty());
    }
    let mut selected = cfg.clone();
    selected.tags = vec!["Price".into()];
    let filtered = catalog::build_tools(&selected, &doc, name).unwrap();
    assert_eq!(filtered[0].name, "claw402_nofx_price_ranking");
}

#[tokio::test]
async fn relayshield_catalog_and_phone_companion_preserve_contracts() {
    use std::collections::BTreeSet;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/relayshield.toml"))
        .await
        .unwrap()
        .settings;
    assert_eq!(cfg.prefix.as_deref(), Some("relayshield"));
    assert_eq!(
        cfg.effective_pricing().unwrap().unwrap().catalog_key(),
        Some("x-payment-info")
    );
    assert_eq!(cfg.read_timeout_seconds, Some(90.0));
    let mut doc: Value =
        serde_json::from_str(include_str!("fixtures/relayshield_openapi.json")).unwrap();
    // Actual lifecycle/authenticated contracts stay excluded; new compatible checks remain visible.
    assert!(doc["paths"]["/v1/payg/scan-file"].is_object());
    assert!(doc["paths"]["/v1/metered/breach"].is_object());
    assert!(doc["paths"]["/v1/account/info"].is_object());
    assert!(doc["paths"]["/v1/payg/phone-reputation"].is_null());
    doc["paths"]["/v1/payg/new-public-check"] =
        serde_json::json!({"post":{"description":"new supported request"}});
    let tools = catalog::build_tools(&cfg, &doc, "relayshield").unwrap();
    let ip_intel = tools
        .iter()
        .find(|tool| tool.name == "relayshield_ip_intel")
        .unwrap();
    assert_observed_tariff(
        ip_intel,
        "Listed: ~$0.10/call [spec].",
        &[
            "passive DNS resolution history",
            "Vendor bills successful calls.",
        ],
    );
    let link_check = tools
        .iter()
        .find(|tool| tool.name == "relayshield_v1_link_check")
        .unwrap();
    assert_observed_tariff(
        link_check,
        "Vendor contract: free; no payment required.",
        &["per-IP daily allowance", "a batch counts once per URL"],
    );
    for suffix in ["email_check", "link_check", "wallet_risk"] {
        let public = tools
            .iter()
            .find(|t| t.name == format!("relayshield_v1_{suffix}"))
            .unwrap();
        assert!(public.has_body);
        assert!(public.description.contains("free"));
        let args = match suffix {
            "email_check" => {
                serde_json::json!({"from_address":"sender@example.com","subject":"Public fixture"})
            }
            "link_check" => serde_json::json!({"url":"https://example.com/"}),
            _ => serde_json::json!({"address":"0x0000000000000000000000000000000000000001"}),
        };
        let route = public
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(
            route.url,
            format!("https://api.relayshield.net{}", public.path)
        );
        assert_eq!(route.body, Some(args));
        assert!(route.query.is_empty());
    }
    assert!(tools.iter().any(|t| t.name == "relayshield_wallet_risk"));
    assert!(tools.iter().any(|t| t.path == "/v1/payg/new-public-check"));
    assert!(!tools.iter().any(
        |t| (t.path == "/v1/metered" || t.path.starts_with("/v1/metered/"))
            || t.path == "/v1/payg/scan-file"
            || (t.path == "/v1/account" || t.path.starts_with("/v1/account/"))
    ));
    let scan = tools
        .iter()
        .find(|tool| tool.name == "relayshield_scan_url")
        .unwrap();
    let args = serde_json::json!({"url":"https://example.com/"});
    let route = scan
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.url, "https://api.relayshield.net/v1/payg/scan-url");
    assert_eq!(route.body, Some(args));
    assert!(route.query.is_empty());
    assert!(scan.description.contains("cannot be polled"));

    let companion = config::load(&root.join("providers/relayshield/phone-reputation.toml"))
        .await
        .unwrap()
        .settings;
    assert_eq!(companion.prefix, cfg.prefix);
    assert_eq!(companion.base_url, cfg.base_url);
    assert_eq!(
        companion.effective_pricing().unwrap(),
        cfg.effective_pricing().unwrap()
    );
    assert_eq!(companion.read_timeout_seconds, cfg.read_timeout_seconds);
    assert!(companion.help_url.is_none());
    // Read the resolved relative local path, with no catalog HTTP request.
    let phone_doc: Value =
        serde_json::from_slice(&std::fs::read(&companion.spec).unwrap()).unwrap();
    let phone_tools = catalog::build_tools(&companion, &phone_doc, "relayshield").unwrap();
    assert_eq!(phone_tools.len(), 1);
    let phone = &phone_tools[0];
    assert_eq!(phone.name, "relayshield_phone_reputation");
    assert_eq!(body_schema(phone)["required"], serde_json::json!(["phone"]));
    assert_eq!(body_schema(phone)["properties"]["phone"]["type"], "string");
    // The authored closed body remains closed in the advertised caller schema.
    assert_eq!(body_schema(phone)["additionalProperties"], false);
    assert_eq!(
        phone_doc["paths"]["/v1/payg/phone-reputation"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"]["additionalProperties"],
        false
    );
    assert!(phone.description.contains("$0.05"));
    let args = serde_json::json!({"phone":"+14155552671"});
    let route = phone
        .route(
            companion.base_url.as_ref().unwrap(),
            args.as_object().unwrap(),
        )
        .unwrap();
    assert_eq!(route.method, "POST");
    assert_eq!(
        route.url,
        "https://api.relayshield.net/v1/payg/phone-reputation"
    );
    assert_eq!(route.body, Some(args));
    assert!(route.query.is_empty());
    let names: BTreeSet<_> = tools
        .iter()
        .chain(&phone_tools)
        .map(|tool| &tool.name)
        .collect();
    assert_eq!(names.len(), tools.len() + phone_tools.len());
}

#[tokio::test]
async fn ipintel_preserves_paid_post_contracts_and_arbitrary_json() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/ipintel.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value = serde_json::from_str(include_str!("fixtures/ipintel_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "ipintel").unwrap();
    let find = |name: &str| tools.iter().find(|t| t.name == name).unwrap();
    let dns = find("ipintel_dns_lookup");
    assert_eq!(body_schema(dns)["required"], json!(["domain"]));
    assert_eq!(
        body_schema(dns)["properties"]["types"]["items"]["enum"],
        json!(["A", "AAAA", "MX", "NS", "TXT", "CAA", "SOA"])
    );
    let args = json!({"domain":"example.com","types":["MX","TXT"]});
    let route = dns
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.url, "https://tools.ipintel.ai/dns-lookup");
    assert_eq!(route.body, Some(args));
    assert!(route.query.is_empty());
    let satellite = find("ipintel_satellite");
    assert_eq!(
        body_schema(satellite)["properties"]["date"]["type"],
        json!(["string", "null"])
    );
    assert_eq!(
        body_schema(satellite)["properties"]["fallback"]["default"],
        true
    );
    assert!(satellite.response_mapping.is_none());
    let validator = find("ipintel_json_schema_validator");
    assert!(
        body_schema(validator)["properties"]["data"]
            .get("type")
            .is_none()
    );
    for data in [json!(null), json!([1, "two"]), json!(false)] {
        let args = json!({"schema":{},"data":data});
        let route = validator
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.body, Some(args));
    }
    assert_eq!(
        find("ipintel_http_latency").input_schema["properties"]["method"]["enum"],
        json!(["HEAD", "GET"])
    );
    assert!(
        find("ipintel_jwt_decode")
            .description
            .contains("without verifying")
    );
    assert_eq!(
        find("ipintel_help").help_url.as_deref(),
        Some("https://tools.ipintel.ai/llms.txt")
    );
}

#[tokio::test]
async fn newsgurus_uses_catalog_templates_and_preserves_parameter_contracts() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/newsgurus/provider.toml"))
        .await
        .unwrap()
        .settings;
    let raw: Value =
        serde_json::from_str(include_str!("fixtures/newsgurus_x402_catalog.json")).unwrap();
    let mut doc: Value =
        serde_json::from_str(include_str!("../providers/newsgurus/openapi.json")).unwrap();
    for resource in raw["resources"].as_array().unwrap() {
        let path = resource["resource"].as_str().unwrap();
        let op = &doc["paths"][path]["get"];
        assert_eq!(op["description"], resource["description"]);
        assert_eq!(
            op["responses"]["200"]["content"]["application/json"]["example"],
            resource["extensions"]["bazaar"]["info"]["output"]["example"]
        );
        assert!(
            op["responses"]["200"]["content"]["application/json"]
                .get("schema")
                .is_none()
        );
        let properties =
            &resource["extensions"]["bazaar"]["schema"]["properties"]["input"]["properties"];
        let mut expected = vec![];
        for (key, location) in [("pathParams", "path"), ("queryParams", "query")] {
            if let Some(fields) = properties[key]["properties"].as_object() {
                for (name, schema) in fields {
                    let required = location == "path"
                        || properties[key]["required"]
                            .as_array()
                            .is_some_and(|required| required.contains(&json!(name)));
                    expected.push(
                        json!({"name":name,"in":location,"required":required,"schema":schema}),
                    );
                }
            }
        }
        let mut actual = op["parameters"].as_array().unwrap().clone();
        expected.sort_by_key(|p| (p["in"].to_string(), p["name"].to_string()));
        actual.sort_by_key(|p| (p["in"].to_string(), p["name"].to_string()));
        assert_eq!(actual, expected, "{path}");
        let price = op["x-payment-info"]["price"]["amount"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap();
        assert_eq!(price, resource["price_usd"].as_f64().unwrap());
    }
    doc["paths"]["/x402/new-action"] = json!({"post":{"summary":"New action"}});
    doc["paths"]["/x402/brain/recent"]["delete"] = json!({"summary":"New method"});
    let tools = catalog::build_tools(&cfg, &doc, "newsgurus").unwrap();
    assert!(tools.iter().any(|t| t.path == "/x402/new-action"));
    let status = tools
        .iter()
        .find(|t| t.name == "newsgurus_agents_status")
        .unwrap();
    let route = status
        .route(
            cfg.base_url.as_ref().unwrap(),
            json!({}).as_object().unwrap(),
        )
        .unwrap();
    assert_eq!(route.method, "GET");
    assert_eq!(route.url, "https://api.newsgurus.ai/x402/agents/status");
    assert!(route.query.is_empty() && route.body.is_none());
    assert!(status.description.contains("$0.002"));
    let institutions = tools
        .iter()
        .find(|t| t.name == "newsgurus_institutions_symbol")
        .unwrap();
    let args = json!({"symbol":"MSFT","limit":3});
    let route = institutions
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.url, "https://api.newsgurus.ai/x402/institutions/MSFT");
    assert_eq!(route.query["limit"], 3);
    assert!(route.body.is_none());
    assert!(institutions.description.contains("$0.1"));
    let brain = tools
        .iter()
        .find(|t| t.name == "newsgurus_api_v1_brain_symbol")
        .unwrap();
    assert_eq!(brain.path, "/api/v1/brain/{symbol}");
    let fantasy = tools
        .iter()
        .find(|t| t.name == "newsgurus_fantasy_lineup")
        .unwrap();
    assert_eq!(
        body_schema(fantasy)["required"],
        json!(["game_date", "roster_player_ids", "scoring_system", "sport"])
    );
    assert_eq!(
        tools
            .iter()
            .find(|t| t.name == "newsgurus_help")
            .unwrap()
            .help_url,
        cfg.help_url
    );
}

#[tokio::test]
async fn vaaya_selects_synchronous_x402_research_and_routes_json_filters() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/vaaya.toml"))
        .await
        .unwrap()
        .settings;
    assert!(!cfg.allow_http1 && !cfg.allow_tls12);
    assert!(cfg.additional_properties.is_none());
    let mut doc: Value = serde_json::from_str(include_str!("fixtures/vaaya_openapi.json")).unwrap();
    doc["paths"]["/api/run/edgar/new-action"] = json!({"post":{"summary":"New action"}});
    let tools = catalog::build_tools(&cfg, &doc, "vaaya").unwrap();
    for path in [
        "/api/run/edgar/new-action",
        "/api/run/cueframe/validate",
        "/api/run/vaaya/supersearch",
        "/api/run/akta/social-posts",
        "/api/run/openai/image-generate",
    ] {
        assert!(tools.iter().any(|t| t.path == path), "missing {path}");
    }
    for excluded in [
        "/api/run/colors/generate",
        "/api/run/cueframe/render",
        "/api/run/agentmail/send",
        "/api/run/crw/extract",
        "/api/run/crw/extract_status",
        "/api/run/files/upload",
        "/api/run/vaaya/fetch",
    ] {
        assert!(doc["paths"][excluded].is_object());
        assert!(!tools.iter().any(|t| t.path == excluded));
    }
    for (path, args) in [
        (
            "/api/run/firecrawl/crawl",
            json!({"url":"https://example.com/"}),
        ),
        (
            "/api/run/firecrawl/extract",
            json!({"urls":["https://example.com/"],"prompt":"Extract public title"}),
        ),
    ] {
        let tool = tools.iter().find(|t| t.path == path).unwrap();
        let route = tool
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.body, Some(args));
        assert!(route.query.is_empty());
    }
    let search = tools.iter().find(|t| t.name == "vaaya_onesearch").unwrap();
    let args = json!({"query":"Acme filings","facets":["public-filings"],"fidelityRequired":true});
    let route = search
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.url, "https://vaaya.ai/api/run/vaaya/onesearch");
    assert_eq!(route.body, Some(args));
    assert!(route.query.is_empty());
    let companies = tools
        .iter()
        .find(|t| t.name == "vaaya_theirstack_companies")
        .unwrap();
    let args = json!({"limit":2,"company_domain_or":["example.com"],"job_filters":{"job_title_or":["Rust"]},"vendor_future_filter":true});
    assert_eq!(
        companies
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap()
            .body,
        Some(args)
    );
    let fulltext = tools
        .iter()
        .find(|t| t.name == "vaaya_edgar_fulltext")
        .unwrap();
    assert_eq!(
        body_schema(fulltext)["properties"]["startdt"]["pattern"],
        r"^\d{4}-\d{2}-\d{2}$"
    );
    let funding = tools
        .iter()
        .find(|t| t.name == "vaaya_signalbase_funding")
        .unwrap();
    assert!(
        body_schema(funding)["properties"]["date_preset"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("last_30d"))
    );
    let scrape = tools
        .iter()
        .find(|t| t.name == "vaaya_firecrawl_scrape")
        .unwrap();
    assert_eq!(body_schema(scrape)["properties"]["waitFor"]["minimum"], 0);
    let fundable = tools
        .iter()
        .find(|t| t.name == "vaaya_fundable_company")
        .unwrap();
    assert!(fundable.description.contains("mismatched 1 of 10"));
    assert_eq!(
        tools
            .iter()
            .find(|t| t.name == "vaaya_help")
            .unwrap()
            .help_url,
        cfg.help_url
    );
}

#[tokio::test]
async fn vaaya_tako_and_recallradar_keep_research_bodies_and_structured_prices() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/vaaya.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value = serde_json::from_str(include_str!("fixtures/vaaya_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "vaaya").unwrap();
    for (name, args, path, price) in [
        (
            "vaaya_tako_search",
            json!({"query":"Acme revenue","source_indexes":["data"]}),
            "/api/run/tako/search",
            "$0.03",
        ),
        (
            "vaaya_tako_answer",
            json!({"query":"Acme revenue","effort":"fast"}),
            "/api/run/tako/answer",
            "$0.03",
        ),
        (
            "vaaya_tako_contents",
            json!({"url":"https://example.com/card"}),
            "/api/run/tako/contents",
            "$0.05",
        ),
        (
            "vaaya_recallradar_search",
            json!({"q":"Acme kettle"}),
            "/api/run/recallradar/search",
            "$0.12",
        ),
        (
            "vaaya_recallradar_get",
            json!({"id":"public-fixture-id"}),
            "/api/run/recallradar/get",
            "$0.03",
        ),
    ] {
        let tool = tools.iter().find(|t| t.name == name).unwrap();
        let route = tool
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.url, format!("https://vaaya.ai{path}"));
        assert_eq!(route.method, "POST");
        assert_eq!(route.body, Some(args));
        assert!(route.query.is_empty());
        assert!(tool.description.contains(price));
    }
    let recall = tools
        .iter()
        .find(|t| t.name == "vaaya_recallradar_search")
        .unwrap();
    assert!(
        body_schema(recall)["properties"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    assert_ne!(body_schema(recall)["additionalProperties"], false);
    let search = tools
        .iter()
        .find(|t| t.name == "vaaya_tako_search")
        .unwrap();
    assert_eq!(body_schema(search)["required"], json!(["query"]));
    assert_eq!(body_schema(search)["properties"]["effort"]["const"], "fast");
    assert!(tools.iter().any(|t| t.path == "/api/run/tako/visualize"));
    assert!(
        tools
            .iter()
            .any(|t| t.path == "/api/run/tako/thinviz-create")
    );
}

#[tokio::test]
async fn comprehensive_company_catalog_keeps_separate_relayshield_sources() {
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = root.join("examples/deployments/comprehensive.toml");
    let deployment = config::read_table(&path).await.unwrap();
    let sources = deployment["sources"].as_table().unwrap();
    let company = deployment["servers"]["company"]["sources"]
        .as_array()
        .unwrap();
    assert!(!company.iter().any(|source| source.as_str() == Some("exa")));
    assert!(
        deployment["servers"]["web"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source.as_str() == Some("exa"))
    );
    let cfg = config::resolve(
        sources["company_relayshield"].as_table().unwrap().clone(),
        &path,
    )
    .await
    .unwrap()
    .settings;
    assert_eq!(cfg.spec, "https://api.relayshield.net/openapi.json");
    let original: Value =
        serde_json::from_str(include_str!("fixtures/relayshield_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &original, "relayshield").unwrap();
    assert_eq!(tools.len(), 11);
    assert!(
        !tools
            .iter()
            .any(|tool| tool.name == "relayshield_phone_reputation")
    );
    let companion = config::resolve(
        sources["company_relayshield_phone"]
            .as_table()
            .unwrap()
            .clone(),
        &path,
    )
    .await
    .unwrap()
    .settings;
    let phone: Value = serde_json::from_slice(&std::fs::read(&companion.spec).unwrap()).unwrap();
    let phone_tools = catalog::build_tools(&companion, &phone, "relayshield").unwrap();
    assert_eq!(phone_tools.len(), 1);
    assert_eq!(phone_tools[0].name, "relayshield_phone_reputation");
    for source in ["company_relayshield", "company_relayshield_phone"] {
        assert!(
            company
                .iter()
                .any(|selected| selected.as_str() == Some(source))
        );
    }
    let netintel = config::resolve(
        sources["company_netintel"].as_table().unwrap().clone(),
        &path,
    )
    .await
    .unwrap()
    .settings;
    assert_eq!(netintel.include_tools.len(), 7);
    for removed in [
        "netintel_ip_risk_score",
        "netintel_asn_lookup_analyze",
        "netintel_domain_vendor_risk",
    ] {
        assert!(!netintel.include_tools.iter().any(|name| name == removed));
    }
}

#[tokio::test]
async fn netintel_post_bodies_aliases_and_canonical_image_mapping() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let cfg = config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/netintel.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value = serde_json::from_str(include_str!("fixtures/netintel_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "netintel").unwrap();
    for (path, args) in [
        (
            "/breach-check/password",
            json!({"password":"public-unfunded-fixture"}),
        ),
        (
            "/exa/search",
            json!({"query":"Acme", "includeDomains":["example.com"]}),
        ),
        ("/exa/contents", json!({"urls":["https://example.com/"]})),
    ] {
        let tool = tools.iter().find(|t| t.path == path).unwrap();
        assert_eq!(tool.method, "POST");
        assert!(!tool.name.ends_with("_post"));
        let route = tool
            .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
            .unwrap();
        assert_eq!(route.body, Some(args));
        assert!(route.query.is_empty());
        assert!(!tools.iter().any(|t| t.path == path && t.method == "GET"));
    }
    for name in [
        "netintel_api_v1_chat_completions",
        "netintel_v1_chat_completions",
        "netintel_api_v1_embeddings",
        "netintel_v1_embeddings",
    ] {
        assert!(tools.iter().any(|t| t.name == name), "{name}");
    }
    let image = tools
        .iter()
        .find(|t| t.path == "/ai-image/generate")
        .unwrap();
    assert!(image.response_mapping.is_some());
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aP8sAAAAASUVORK5CYII=";
    let output = x402_treazury::output::HttpOutput {
        observed_price: None,
        advisories: vec![],
        bytes: serde_json::to_vec(
            &json!({"image_url":format!("data:image/png;base64,{png}"),"model":"fixture"}),
        )
        .unwrap(),
        mime_type: Some("application/json".into()),
        paid_submission: false,
        relay_payment_may_have_occurred: false,
    }
    .render(image.response_mapping.as_ref(), &image.image_limits)
    .unwrap();
    assert_eq!(output.images.len(), 1);
    assert!(output.text.contains("fixture"));
    assert!(!output.text.contains(png));
}

#[tokio::test]
async fn hirescrape_names_future_public_routes_without_exposing_known_siwx() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let cfg =
        config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/hirescrape.toml"))
            .await
            .unwrap()
            .settings;
    // Synthetic policy regression, not a vendor inventory or invented request contract.
    let doc = json!({"openapi":"3.0.3","paths":{
        "/api/tools/jobs":{"post":{"summary":"scraper"}},
        "/future-public-diagnostic":{"get":{"summary":"public diagnostic"}},
        "/api/skills/runs":{"post":{"summary":"SIWX run"}},
        "/api/snapshots/{id}":{"get":{"summary":"SIWX snapshot"}}
    }});
    let built = catalog::build_catalog(&cfg, &doc, "hirescrape").unwrap();
    assert_eq!(
        built
            .override_issues
            .iter()
            .map(|issue| (
                issue.tool.as_deref(),
                issue.target.as_deref(),
                issue.problem
            ))
            .collect::<Vec<_>>(),
        [
            (
                Some("hirescrape_jobs"),
                Some("maxResults"),
                catalog::OverrideProblem::Missing
            ),
            (
                Some("hirescrape_jobs"),
                Some("sites"),
                catalog::OverrideProblem::Missing
            ),
        ]
    );
    assert!(built.check_overrides().is_err());
    let tools = built.tools;
    assert!(tools.iter().any(|t| t.name == "hirescrape_jobs"));
    assert!(tools.iter().any(|t| t.path == "/future-public-diagnostic"));
    assert!(!tools.iter().any(|t| t.path == "/api/skills/runs"
        || t.path.starts_with("/api/skills/runs/")
        || t.path == "/api/snapshots"
        || t.path.starts_with("/api/snapshots/")));
}

#[tokio::test]
async fn regimeshift_diagnostics_and_unsigned_intents_preserve_provisioning_boundary() {
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/regimeshift.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value =
        serde_json::from_str(include_str!("fixtures/regimeshift_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "regimeshift").unwrap();
    for path in [
        "/health",
        "/stats",
        "/manifest",
        "/v1/intent/lend",
        "/v1/intent/borrow",
    ] {
        assert!(tools.iter().any(|t| t.path == path), "{path}");
    }
    assert!(!tools.iter().any(|t| t.path == "/auto/provision"));
    assert!(tools.iter().any(|t| t.name == "regimeshift_rate_sofr_usd"));
    let cfg = config::load(&root.join("providers/otto.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value = serde_json::from_str(include_str!("fixtures/otto_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "otto").unwrap();
    assert!(tools.iter().any(|t| t.path == "/crypto-news"));
    assert!(
        !tools
            .iter()
            .any(|t| t.path == "/swap" || t.path == "/full-auto")
    );
}

#[tokio::test]
async fn agentutility_preserves_full_repo_files_audit_branches_and_wire_bodies() {
    use x402_treazury::{catalog, config};
    let cfg = config::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/agentutility/provider.toml"),
    )
    .await
    .unwrap()
    .settings;
    let doc: Value =
        serde_json::from_str(include_str!("../providers/agentutility/openapi.json")).unwrap();
    let supported = catalog::build_tools(&cfg, &doc, "agentutility").unwrap();
    for path in [
        "/db-migration-risk",
        "/dep-risk-summary",
        "/deploy-config-risk",
        "/production-readiness-score",
        "/prompt-injection-surface",
        "/secrets-exposure-check",
    ] {
        let original = &doc["paths"][path];
        let body = &original["post"]["requestBody"]["content"]["application/json"]["schema"];
        assert!(body["oneOf"][0]["properties"]["repo"].is_object());
        // Independently verify the captured alternatives and actual authored selection.
        let isolated = serde_json::json!({"paths":{path:original}});
        let converted =
            catalog::build_tools(&catalog::Config::default(), &isolated, "probe").unwrap();
        assert_eq!(body_schema(&converted[0]), body);
        let tool = supported.iter().find(|tool| tool.path == path).unwrap();
        assert_eq!(body_schema(tool), body);
        assert!(tool.whole_body.as_ref().unwrap().required);
        assert_eq!(tool.input_schema["required"], serde_json::json!(["body"]));
        for payload in [
            serde_json::json!({"repo":"public/example","branch":"main"}),
            serde_json::json!({"files":[{"path":"src/main.rs","content":"fn main() {}"}]}),
        ] {
            let route = tool
                .route(
                    cfg.base_url.as_deref().unwrap(),
                    serde_json::json!({"body":payload}).as_object().unwrap(),
                )
                .unwrap();
            assert_eq!(route.method, "POST");
            assert_eq!(route.url, format!("https://x402.agentutility.ai{path}"));
            assert_eq!(route.body, Some(payload));
            assert!(route.query.is_empty() && route.headers.is_empty());
        }
        assert!(
            !doc["paths"]
                .as_object()
                .unwrap()
                .values()
                .any(|item| item["post"]["x-agentutility-alias-of"] == path[1..])
        );
    }
}

#[tokio::test]
async fn concordance_preserves_source_requests_and_public_discovery() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let cfg = config::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/concordance/provider.toml"),
    )
    .await
    .unwrap()
    .settings;
    let doc: Value =
        serde_json::from_str(include_str!("../providers/concordance/openapi.json")).unwrap();
    let raw: Value =
        serde_json::from_str(include_str!("fixtures/concordance_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "concordance").unwrap();
    for path in ["/", "/catalog", "/healthz"] {
        let mut projected = doc["paths"][path].clone();
        assert_eq!(projected["get"]["x-payment-info"]["price"]["amount"], "0");
        projected["get"]
            .as_object_mut()
            .unwrap()
            .remove("x-payment-info");
        assert_eq!(projected, raw["paths"][path]);
        let tool = tools.iter().find(|t| t.path == path).unwrap();
        assert!(tool.description.contains("$0"));
        let route = tool
            .route(
                cfg.base_url.as_ref().unwrap(),
                json!({}).as_object().unwrap(),
            )
            .unwrap();
        assert_eq!(
            route.url,
            format!("https://concordancehq.duckdns.org{path}")
        );
        assert!(route.body.is_none() && route.query.is_empty());
    }
    let source_tools = catalog::build_tools(&cfg, &raw, "concordance").unwrap();
    for tool in tools.iter().filter(|t| t.path.starts_with("/tools/")) {
        let source = source_tools.iter().find(|t| t.path == tool.path).unwrap();
        assert_eq!(tool.input_schema, source.input_schema);
        assert_eq!(tool.param_routes, source.param_routes);
        assert!(!tool.input_schema.to_string().contains("$ref"));
    }
    let series = tools
        .iter()
        .find(|t| t.name == "concordance_series")
        .unwrap();
    let args = json!({"source":"fred","series_id":"GDP"});
    let route = series
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.url, "https://concordancehq.duckdns.org/tools/series");
    assert_eq!(route.body, Some(args));
    assert_eq!(
        tools
            .iter()
            .find(|t| t.name == "concordance_help")
            .unwrap()
            .help_url
            .as_deref(),
        Some("https://concordancehq.duckdns.org/llms.txt")
    );
}

#[tokio::test]
async fn locus_discovery_and_gateway_preserve_complete_source_contracts() {
    use serde_json::json;
    use std::collections::BTreeSet;
    use x402_treazury::{catalog, config};
    let cfg =
        config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/locus/provider.toml"))
            .await
            .unwrap()
            .settings;
    let doc: Value = serde_json::from_str(include_str!("../providers/locus/openapi.json")).unwrap();
    let raw: Value = serde_json::from_str(include_str!("fixtures/locus_openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "locus").unwrap();
    assert!(tools.iter().all(|tool| {
        !tool
            .description
            .contains("npx @velinussage/locus-agent-skill add")
    }));
    for path in [
        "/.well-known/locus-tools.json",
        "/.well-known/locus-agent-endpoints.json",
    ] {
        let mut projected = doc["paths"][path].clone();
        assert_eq!(projected["get"]["x-payment-info"]["price"]["amount"], "0");
        projected["get"]
            .as_object_mut()
            .unwrap()
            .remove("x-payment-info");
        assert_eq!(projected, raw["paths"][path]);
        let tool = tools.iter().find(|t| t.path == path).unwrap();
        let route = tool
            .route(
                cfg.base_url.as_ref().unwrap(),
                json!({}).as_object().unwrap(),
            )
            .unwrap();
        assert_eq!(route.url, format!("https://api.locus.report{path}"));
        assert_eq!(route.method, "GET");
        assert!(route.body.is_none() && route.query.is_empty());
        assert!(tool.description.contains("$0"));
    }
    let free: BTreeSet<_> = raw["paths"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(p, _)| p.starts_with("/api/locus_"))
        .map(|(p, o)| {
            assert_eq!(o["post"]["x-locus-access"]["charged"], false);
            p.strip_prefix("/api/").unwrap()
        })
        .collect();
    let names: BTreeSet<_> =
        doc["paths"]["/tools/call"]["post"]["requestBody"]["content"]["application/json"]["schema"]
            ["properties"]["name"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap())
            .collect();
    let writes = BTreeSet::from(["locus_agent_feedback", "locus_request_coverage"]);
    for name in &writes {
        let op = &raw["paths"][format!("/api/{name}")]["post"];
        assert_eq!(
            op["x-locus-access"]["sideEffect"],
            "aggregate-participation"
        );
        assert!(!names.contains(name));
    }
    assert_eq!(
        free.difference(&writes).copied().collect::<BTreeSet<_>>(),
        names
    );
    let call = tools.iter().find(|t| t.name == "locus_call").unwrap();
    let args = json!({"name":"locus_coverage_check","arguments":{"place":"1 Main St"}});
    let route = call
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.url, "https://api.locus.report/tools/call");
    assert_eq!(route.body, Some(args));
    // Preserve the full paid request schema and body-required flag. The authored
    // projection omits the dialect annotation and media examples; those examples
    // remain complete in the independently captured source object.
    for path in [
        "/api/locus-place-report",
        "/api/locus-metro-permits",
        "/api/locus-owner-programs",
        "/api/locus-place-facts",
        "/api/locus-valuation-challenge",
        "/api/locus-before-you-sign-dossier",
        "/api/locus-escrow-insurance-dossier",
        "/api/locus-groundwater-drawdown",
        "/api/locus-property-tax-protest-packet",
        "/api/locus-seller-readiness-packet",
    ] {
        let source_body = &raw["paths"][path]["post"]["requestBody"];
        let projected_body = &doc["paths"][path]["post"]["requestBody"];
        let mut expected = source_body["content"]["application/json"]["schema"].clone();
        expected.as_object_mut().unwrap().remove("$schema");
        assert_eq!(
            projected_body["content"]["application/json"]["schema"], expected,
            "{path}"
        );
        assert_eq!(
            projected_body["required"], source_body["required"],
            "{path}"
        );
    }
    let paid = tools
        .iter()
        .find(|t| t.path == "/api/locus-place-report")
        .unwrap();
    assert_eq!(
        body_schema(paid)["anyOf"],
        json!([{"required":["address"]},{"required":["zip"]}])
    );
    let args = json!({"address":"1 Main St","radiusMeters":800});
    let route = paid
        .route(cfg.base_url.as_ref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.url, "https://api.locus.report/api/locus-place-report");
    assert_eq!(route.body, Some(args));
    for path in [
        "/api/locus-place-report-batch",
        "/api/locus-record-batch",
        "/api/locus-property-update",
        "/api/property-update-jobs/{id}",
    ] {
        assert!(raw["paths"][path].is_object());
        assert!(!tools.iter().any(|t| t.path == path));
    }
}

#[tokio::test]
async fn authored_provider_definitions_allow_compatible_catalog_arrivals() {
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let doc = serde_json::json!({"paths":{"/future-public-metadata":{"get":{"summary":"Synthetic supported public metadata","security":[]}}}});
    for file in [
        "agentutility/provider.toml",
        "concordance/provider.toml",
        "curl/provider.toml",
        "glassnode/provider.toml",
        "locus/provider.toml",
        "newsgurus/provider.toml",
        "straits/provider.toml",
        "relayshield/phone-reputation.toml",
    ] {
        let cfg = config::load(&root.join("providers").join(file))
            .await
            .unwrap()
            .settings;
        assert!(!cfg.use_recommended_tools, "{file}");
        let tools = catalog::build_tools(&cfg, &doc, cfg.prefix.as_deref().unwrap()).unwrap();
        assert!(
            tools.iter().any(|t| t.path == "/future-public-metadata"),
            "{file}"
        );
    }
}

#[tokio::test]
async fn straits_public_formats_preserve_routes_tiers_and_historical_meaning() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let mut cfg = config::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/straits/provider.toml"),
    )
    .await
    .unwrap()
    .settings;
    let doc: Value =
        serde_json::from_str(include_str!("../providers/straits/openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "straits").unwrap();
    // Independent literal publication expectations; these are authored from /api,
    // not a vendor OpenAPI capture or invented response examples.
    for path in [
        "/status",
        "/api/v1/vessels",
        "/api/v1/hormuz-snapshot",
        "/api/v1/cape-snapshot",
        "/data",
        "/data/status.csv",
        "/data/transits.csv",
        "/data/hormuz-index.csv",
        "/data/oil.csv",
        "/data/events.csv",
        "/feed.xml",
        "/status/feed.xml",
        "/sanctioned-vessels/feed.xml",
        "/briefs/feed.xml",
        "/embed",
    ] {
        let op = &doc["paths"][path]["get"];
        assert_eq!(op["tags"], json!(["Free"]));
        assert_eq!(op["x-payment-info"]["price"]["amount"], "0");
        assert!(op["responses"]["default"]["content"]["application/json"]["schema"].is_null());
        let tool = tools.iter().find(|t| t.path == path).unwrap();
        let request = tool
            .route(
                cfg.base_url.as_ref().unwrap(),
                json!({}).as_object().unwrap(),
            )
            .unwrap();
        assert_eq!(request.method, "GET");
        assert_eq!(request.url, format!("https://straits.live{path}"));
        assert!(request.body.is_none() && request.query.is_empty());
        assert!(tool.description.contains("Free"));
    }
    let paid = tools
        .iter()
        .find(|t| t.path == "/api/premium/vessels")
        .unwrap();
    let free = tools.iter().find(|t| t.path == "/api/v1/vessels").unwrap();
    assert_eq!(paid.name, "straits_vessels_get");
    assert_eq!(free.name, "straits_vessels_get_2");
    assert_eq!(
        body_schema(free)["properties"]["flagged"]["type"],
        "boolean"
    );
    assert_eq!(
        body_schema(free)["properties"]["region"]["enum"],
        json!(["hormuz", "cape"])
    );
    let route = free
        .route(
            cfg.base_url.as_ref().unwrap(),
            json!({"flagged":true,"region":"cape"}).as_object().unwrap(),
        )
        .unwrap();
    assert_eq!(route.query.len(), 2);
    assert_eq!(route.query["flagged"], true);
    assert_eq!(route.query["region"], "cape");
    assert!(route.body.is_none());
    for path in ["/api/v1/hormuz-snapshot", "/api/v1/cape-snapshot"] {
        let description = &tools.iter().find(|t| t.path == path).unwrap().description;
        assert!(description.contains("2026-08-28") && description.contains("historical"));
    }
    for (tag, path) in [
        ("Free", "/api/v1/vessels"),
        ("Premium", "/api/premium/vessels"),
    ] {
        cfg.tags = vec![tag.into()];
        let selected = catalog::build_tools(&cfg, &doc, "straits").unwrap();
        assert_eq!(
            selected.iter().find(|t| t.path == path).unwrap().name,
            "straits_vessels"
        );
    }
    for path in [
        "/api/premium/stream",
        "/api/premium/stream/session",
        "/api/premium/webhooks",
    ] {
        assert!(doc["paths"][path].is_null());
    }
    assert_eq!(
        doc["x-public-documentation"]["url"],
        "https://straits.live/api"
    );
    assert!(
        doc["x-catalog-source"]["prior_catalog_origin"]
            .as_str()
            .unwrap()
            .contains("straits_digest.json")
    );
}

#[tokio::test]
async fn horizonpulse_free_write_atomic_price_and_current_company_facts() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let cfg =
        config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/horizonpulse.toml"))
            .await
            .unwrap()
            .settings;
    let mut doc = json!({"openapi":"3.1.0","paths":{
        "/api/http":{"post":{"description":"HTTP request proxy API for public URLs. Price: $0.01 USDC per call (10000 atomic).","x-payment-info":{"priceUsd":"$0.01","amount":"10000","decimals":6}}},
        "/api/sec/company-facts":{"get":{"parameters":[{"in":"query","name":"ticker","schema":{"type":"string"}}]},"post":{"requestBody":{"required":true,"content":{"application/json":{"schema":{"type":"object","properties":{"ticker":{"type":"string"},"cik":{"type":"string"}}}}}}}},
        "/api/feedback":{"post":{}},"/api/money-market-rates":{"get":{}}
    }});
    let vendor: Value =
        serde_json::from_str(include_str!("../providers/horizonpulse-openapi.json")).unwrap();
    doc["paths"]["/api/bls/jobs"] = vendor["paths"]["/api/bls/jobs"].clone();
    let tools = catalog::build_tools(&cfg, &doc, "horizonpulse").unwrap();
    assert!(
        !tools
            .iter()
            .any(|t| t.path == "/api/feedback" && t.method == "POST")
    );
    assert!(tools.iter().any(|t| t.path == "/api/money-market-rates"));
    let http = tools.iter().find(|t| t.path == "/api/http").unwrap();
    assert!(http.description.contains("Price: $0.01 USDC"));
    assert!(http.description.ends_with("Cost: unknown."));
    assert!(!http.description.contains("Listed: ~10000"));
    assert!(http.response_mapping.is_none());
    assert!(!cfg.response_mappings.contains_key("GET /api/screenshot"));
    let jobs = tools.iter().find(|t| t.path == "/api/bls/jobs").unwrap();
    assert!(jobs.description.contains("start/end year") && jobs.description.contains("20 years"));
    assert!(
        jobs.input_schema["properties"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    let facts = tools
        .iter()
        .find(|t| t.path == "/api/sec/company-facts")
        .unwrap();
    assert_eq!(facts.method, "POST");
    assert!(facts.description.contains("$0.02/call"));
    let args = json!({"ticker":"AAPL"});
    let route = facts
        .route(cfg.base_url.as_deref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(route.body, Some(args));
    assert!(route.query.is_empty());
}

#[tokio::test]
async fn apexfaucet_repairs_documented_inputs_without_exposing_owned_purchases() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/apexfaucet.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value =
        serde_json::from_str(include_str!("../providers/apexfaucet-openapi.json")).unwrap();
    let tools = catalog::build_tools(&cfg, &doc, "apexfaucet").unwrap();
    for (path, payload) in [
        (
            "/api/x402/chat-completions",
            json!({"messages":[{"role":"user","content":"Hello"}],"max_tokens":16}),
        ),
        (
            "/api/x402/token-verdict",
            json!({"tokenAddress":"0x1111111111111111111111111111111111111111","chain":"base"}),
        ),
        (
            "/api/x402/base-token-verdict",
            json!({"tokenAddress":"0x1111111111111111111111111111111111111111"}),
        ),
    ] {
        assert!(doc["paths"][path].get("get").is_none());
        let tool = tools.iter().find(|tool| tool.path == path).unwrap();
        let request = tool
            .route(
                cfg.base_url.as_deref().unwrap(),
                payload.as_object().unwrap(),
            )
            .unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.body, Some(payload));
        assert!(request.query.is_empty());
    }
    let verdict = tools
        .iter()
        .find(|tool| tool.path == "/api/x402/token-verdict")
        .unwrap();
    assert_eq!(verdict.input_schema["required"], json!(["tokenAddress"]));
    let trust = tools
        .iter()
        .find(|tool| tool.path == "/api/x402/agent-trust")
        .unwrap();
    assert!(trust.input_schema["properties"]["address"]["pattern"].is_string());
    for removed in ["/api/x402/weather-now", "/api/x402/web-search"] {
        assert!(doc["paths"].get(removed).is_none());
        assert!(!tools.iter().any(|tool| tool.path == removed));
    }
    let image = tools
        .iter()
        .find(|tool| tool.path == "/api/x402/image-generate")
        .unwrap();
    let request = image
        .route(
            cfg.base_url.as_deref().unwrap(),
            json!({"prompt":"A lighthouse","steps":2})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(request.method, "GET");
    assert!(request.body.is_none());
    assert_eq!(request.query["prompt"], json!("A lighthouse"));
    assert_eq!(request.query["steps"], json!(2));
    for (path, payload) in [
        (
            "/api/x402/agent-trust",
            json!({"url":"https://public.example/api"}),
        ),
        ("/api/x402/agent-trust", json!({"agent":1})),
        (
            "/api/x402/arc-read",
            json!({"address":"0x1111111111111111111111111111111111111111","fn":"function balanceOf(address) view returns (uint256)","args":"[\"0x2222222222222222222222222222222222222222\"]","block":123}),
        ),
    ] {
        let tool = tools.iter().find(|tool| tool.path == path).unwrap();
        let request = tool
            .route(
                cfg.base_url.as_deref().unwrap(),
                payload.as_object().unwrap(),
            )
            .unwrap();
        assert_eq!(request.method, "GET");
        assert!(request.body.is_none());
        for (name, value) in payload.as_object().unwrap() {
            assert_eq!(&request.query[name], value);
        }
    }
    for path in [
        "/api/x402/arc-passport",
        "/api/x402/x1-passport",
        "/api/x402/market-feature",
        "/api/x402/room-meal",
        "/api/x402/room-upgrade",
        "/api/x402/pay-safe-credits",
        "/api/x402/api-pass",
        "/api/x402/api-pass-pro",
    ] {
        assert!(doc["paths"].get(path).is_some());
        assert!(
            !tools.iter().any(|tool| tool.path == path),
            "unsupported purchase exposed: {path}"
        );
    }
    for path in [
        "/api/x402/page-extract",
        "/api/x402/research-search",
        "/api/x402/market-search",
        "/api/x402/arc-read",
        "/api/x402/trade-rail-quote",
        "/api/x402/bloodstream-call",
    ] {
        assert!(tools.iter().any(|tool| tool.path == path), "hidden: {path}");
    }
}

#[tokio::test]
async fn straits_preserves_paged_ticks_export_resolution_and_input_cadence() {
    use serde_json::json;
    use x402_treazury::{catalog, config};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cfg = config::load(&root.join("providers/straits/provider.toml"))
        .await
        .unwrap()
        .settings;
    let doc: Value =
        serde_json::from_str(include_str!("../providers/straits/openapi.json")).unwrap();
    let witness: Value =
        serde_json::from_str(include_str!("fixtures/catalogs/straits-history.json")).unwrap();
    for (path, original) in witness["paths"].as_object().unwrap() {
        assert_eq!(&doc["paths"][path], original, "{path}");
    }
    assert_eq!(
        doc["x-catalog-source"]["premium_openapi"]["url"],
        "https://straits.live/openapi.json"
    );
    let tools = catalog::build_tools(&cfg, &doc, "straits").unwrap();
    let markets = tools
        .iter()
        .find(|tool| tool.name == "straits_markets")
        .unwrap();
    assert_eq!(markets.input_schema["properties"]["limit"]["default"], 50);
    assert!(
        markets.input_schema["properties"]["venue"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("manifold"))
    );
    let market_args = json!({"venue":"manifold","limit":50});
    let market_request = markets
        .route(
            cfg.base_url.as_deref().unwrap(),
            market_args.as_object().unwrap(),
        )
        .unwrap();
    assert_eq!(market_request.query["venue"], "manifold");
    assert_eq!(market_request.query["limit"], 50);
    let oil = tools
        .iter()
        .find(|tool| tool.name == "straits_oil")
        .unwrap();
    assert_eq!(oil.input_schema["properties"]["limit"]["maximum"], 2000);
    let history = tools
        .iter()
        .find(|tool| tool.name == "straits_history_feed")
        .unwrap();
    assert_eq!(history.input_schema["properties"]["days"]["maximum"], 7);
    assert_eq!(
        history.input_schema["properties"]["before"]["type"],
        "string"
    );
    let args = json!({"feed":"index-5min","days":7,"before":"2026-10-01T00:00:00Z"});
    let route = history
        .route(cfg.base_url.as_deref().unwrap(), args.as_object().unwrap())
        .unwrap();
    assert_eq!(
        route.url,
        "https://straits.live/api/premium/history/index-5min"
    );
    assert_eq!(route.query["days"], 7);
    assert_eq!(route.query["before"], "2026-10-01T00:00:00Z");
    assert!(
        history.description.contains("nextBefore")
            && history.description.contains("without charge")
    );
    let export = tools
        .iter()
        .find(|tool| tool.name == "straits_export")
        .unwrap();
    assert!(export.description.contains("older daily aggregates"));
    let risk = tools
        .iter()
        .find(|tool| tool.name == "straits_risk_premium")
        .unwrap();
    assert!(
        risk.description.contains("weekly IMF") && risk.description.contains("more than a week")
    );
    for path in [
        "/api/premium/stream",
        "/api/premium/stream/session",
        "/api/premium/webhooks",
        "/api/premium/webhooks/{id}",
    ] {
        assert!(!tools.iter().any(|tool| tool.path == path));
    }
}

#[tokio::test]
async fn migrated_fastaf_and_api_direct_tariffs_survive_a_request_sample() {
    use serde_json::json;
    use x402_treazury::{catalog, config, output::ObservedPrice};

    // The price fields and method twins come from the frozen provider comparison.
    // The test uses only the selected operations, with no provider requests.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (id, operation, method, pricing, tariff, amount) in [
        (
            "fastaf",
            "/x402/v1/youtube",
            "post",
            json!({"price":{"amount":"0.005000","currency":"USD","mode":"fixed"}}),
            "Listed: ~$0.005/call [spec].",
            5000u64,
        ),
        (
            "apidirect",
            "/v1/bluesky/posts",
            "get",
            json!({"price":{"min":"0.004","max":"0.081","currency":"USD","mode":"dynamic"}}),
            "Listed: ~$0.004–$0.081/call [spec, dynamic].",
            4000,
        ),
        (
            "apidirect",
            "/v1/truthsocial/user/posts",
            "get",
            json!({"price":{"min":"0.007","max":"0.141","currency":"USD","mode":"dynamic"}}),
            "Listed: ~$0.007–$0.141/call [spec, dynamic].",
            7000,
        ),
    ] {
        let cfg = config::load(&root.join("providers").join(format!("{id}.toml")))
            .await
            .unwrap()
            .settings;
        let mut document = json!({"paths":{operation:{method:{"x-payment-info":pricing}}}});
        if id == "fastaf" {
            document["paths"][operation]["get"] = document["paths"][operation][method].clone();
        } else {
            document["paths"][operation][method]["parameters"] = json!([{
                "name":"get_sentiment", "in":"query", "schema":{"type":"boolean"}
            }]);
        }
        let tool = catalog::build_tools(&cfg, &document, id).unwrap().remove(0);
        assert_eq!(tool.method, method.to_ascii_uppercase());
        assert!(tool.description.ends_with(tariff));
        if id == "apidirect" {
            assert!(
                tool.description
                    .contains("Request one page when using exact x402 payments.")
            );
            let sentiment = &tool.input_schema["properties"]["get_sentiment"];
            assert_eq!(sentiment["type"], "boolean");
            assert!(
                sentiment["description"]
                    .as_str()
                    .unwrap()
                    .contains("quoted price")
            );
        }
        tool.advertised_pricing.set_fresh_until(None);
        let amount = alloy_primitives::U256::from(amount);
        assert_eq!(
            tool.advertised_pricing.amount(),
            (id == "fastaf").then_some(amount)
        );
        let sample = ObservedPrice { amount };
        assert_eq!(
            tool.render_description(Some(sample)),
            format!(
                "{} Sample offer: ${sample} for one request.",
                tool.description
            )
        );
    }
}
