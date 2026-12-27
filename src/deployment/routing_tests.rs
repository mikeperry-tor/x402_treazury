//! Synthetic distribution contracts; no keys, state, sockets or vendor snapshots.
use super::routing::{CompiledRules, EffectiveBindings, SendToolsRule};
use super::*;
use serde_json::{Value, json};

fn fixture() -> Value {
    json!({"version":1,
        "sources":{"alias":{"prefix":"vendor","base_url":"https://example.com",
            "send_tools":[{"to":"one"}]}},
        "wallets":{"payer":{"mode":"static","private_key_env":"ABSENT_ROUTING_KEY",
            "max_api_payment_usdc":"1"}},
        "servers":{
            "one":{"listen":"127.0.0.1:0","auth":false,"wallet":"payer","discover_on_demand":true},
            "two":{"listen":"127.0.0.1:0","auth":false,"wallet":"payer","discover_on_demand":true}}})
}
fn config(value: &Value) -> MetaConfig {
    serde_json::from_value(value.clone()).unwrap()
}

#[test]
fn research_desk_separates_health_and_preserves_registry_and_court_workflows() {
    let config: MetaConfig = toml::from_str(include_str!(
        "../../examples/deployments/research_desk.toml"
    ))
    .unwrap();
    EffectiveBindings::resolve(&config).unwrap();
    for (source, suffix, target) in [
        ("twos", "papers_search", Some("science")),
        ("twos", "bio_gene", Some("science")),
        ("twos", "clinical_trials", Some("health")),
        ("twos", "health_provider_profile", Some("health")),
        ("twos", "medical_npi", Some("health")),
        ("twos", "nutrition_food_search", Some("health")),
        ("twos", "gov_fda_drugs", Some("health")),
        ("twos", "law_case_search", None),
        ("twos", "patents_search", None),
        ("twos", "law_docket_search", Some("business")),
        ("twos", "law_opinion", Some("business")),
        ("twos", "business_sos_search", Some("business")),
        ("strale", "swedish_company_data", Some("business")),
        ("strale", "canadian_company_data", Some("business")),
        ("strale", "swiss_company_data", Some("business")),
        ("strale", "polish_company_data", Some("business")),
        ("strale", "slovak_company_data", Some("business")),
        ("strale", "eu_regulation_search", Some("business")),
        ("twos", "poi_near", Some("travel")),
        ("maxwell", "courts_search", None),
        ("maxwell", "ski_prices", Some("travel")),
        ("maxwell", "gov_pl_companies", Some("business")),
        ("maxwell", "openfda_drug_label", Some("health")),
        ("botsmith", "reddit_search", Some("social")),
        ("glim", "reddit_search", None),
        ("glim", "reddit_get", Some("social")),
        ("shopsocial", "social_truthsocial", Some("social")),
        ("atlas_marketdata", "aggregates", Some("finance")),
        ("atlas_marketdata", "options_contracts", Some("finance")),
        ("atlas_marketdata", "insider_trades", Some("business")),
        ("stablefinance", "prices_snapshot", Some("finance")),
        ("stablefinance", "index_funds", Some("finance")),
        (
            "stablefinance",
            "macro_interest_rates_snapshot",
            Some("finance"),
        ),
        ("stablefinance", "filings_items", Some("business")),
        ("stablefinance", "financials_segments", Some("business")),
        ("siftingio", "fnd_economic_calendar", Some("finance")),
        ("siftingio", "fnd_markets_market_calendar", Some("finance")),
        (
            "siftingio",
            "fnd_stocks_ticker_compensation",
            Some("business"),
        ),
        (
            "siftingio",
            "fnd_stocks_ticker_risk_factors_diff",
            Some("business"),
        ),
        ("siftingio", "last_quote_venue_symbol", None),
        ("siftingio", "hist_venue_symbol_signals", None),
        ("agentfund", "edgar_full_text_search", Some("business")),
        ("findmydirectdoctor", "doctors_search", Some("health")),
        ("findmydirectdoctor", "help", Some("health")),
        (
            "healthtravel",
            "health_ema_shortages_safety",
            Some("health"),
        ),
        ("companyrecords", "gov_justia_case_law", Some("business")),
        ("companyrecords", "b2b_ny_business_entity", Some("business")),
        ("companyrecords", "b2b_trustpilot_reviews", None),
        (
            "companyrecords",
            "b2b_bolagsverket_sweden_companies",
            Some("business"),
        ),
        ("companyrecords", "gov_krs_poland", Some("business")),
        ("companyrecords", "gov_canada_open_data", Some("business")),
        (
            "companyrecords",
            "gov_australia_data_gov_au",
            Some("business"),
        ),
        ("companyrecords", "gov_govdata_germany", Some("business")),
        ("companyrecords", "gov_data_gov_uk", Some("business")),
        ("companyrecords", "gov_data_gov", Some("business")),
        (
            "companyrecords",
            "b2b_slovakia_rpo_companies",
            Some("business"),
        ),
        ("companyrecords", "gov_healthcare_gov", Some("health")),
        (
            "companyrecords",
            "b2b_webmd_healthcare_provider_directory",
            Some("health"),
        ),
        ("companyrecords", "b2b_ada_find_a_dentist", Some("health")),
        (
            "chainmarket",
            "crypto_token_vesting_schedule",
            Some("finance"),
        ),
        (
            "chainmarket",
            "finance_pitchbook_investors",
            Some("business"),
        ),
        (
            "chainmarket",
            "finance_pitchbook_scraper_fund_data",
            Some("business"),
        ),
        ("chainmarket", "crypto_binance_orderbook_depth", None),
        ("banking_compliance", "check", None),
        ("banking_compliance", "lookup", Some("finance")),
        ("banking_compliance", "generate", None),
        ("blockchainmoneymap", "wallet_snapshot", Some("finance")),
        (
            "blockchainmoneymap",
            "batch_wallet_snapshot",
            Some("finance"),
        ),
        ("blockchainmoneymap", "tx_status", Some("finance")),
        ("blockchainmoneymap", "tx_decode", Some("finance")),
        ("blockchainmoneymap", "saved_report", Some("finance")),
        ("blockchainmoneymap", "wallet_audit", Some("security")),
        ("blockchainmoneymap", "deep_wallet_report", None),
        ("blockchainmoneymap", "x402_failure_fact_classifier", None),
        ("blockchainmoneymap", "revocation_propagation", None),
        (
            "blockchainmoneymap",
            "x402_response_provenance_notary",
            None,
        ),
    ] {
        let rules = config.sources[source].send_tools.as_ref().unwrap();
        let compiled = CompiledRules::new(rules, "test").unwrap();
        let name = format!("test_{suffix}");
        let decision = compiled.decision(&name);
        let expected: Vec<_> = target.into_iter().collect();
        assert_eq!(decision.targets, expected, "{source}/{suffix}");
        assert_eq!(decision.excluded, target.is_none(), "{source}/{suffix}");
    }
    let rules = config.sources["stableenrich"].send_tools.as_ref().unwrap();
    let compiled = CompiledRules::new(rules, "stableenrich").unwrap();
    for name in [
        "stableenrich_google_maps_nearby_search_partial",
        "stableenrich_google_maps_text_search_partial",
    ] {
        assert_eq!(compiled.decision(name).targets, ["business", "travel"]);
    }
    // The specific shared rules must not redirect other Google business tools.
    assert_eq!(
        compiled.decision("stableenrich_google_search").targets,
        ["business"]
    );
    for (source, suffix, expected) in [
        ("apidirect", "twitter_trends", ["web", "social"]),
        (
            "chainmarket",
            "crypto_crypto_fundraising_rounds",
            ["business", "finance"],
        ),
        ("atlas_marketdata", "ticker", ["business", "finance"]),
        ("atlas_marketdata", "related", ["business", "finance"]),
        (
            "stablefinance",
            "financial_metrics_snapshot",
            ["business", "finance"],
        ),
    ] {
        let rules = config.sources[source].send_tools.as_ref().unwrap();
        let compiled = CompiledRules::new(rules, "test").unwrap();
        assert_eq!(
            compiled.decision(&format!("test_{suffix}")).targets,
            expected,
            "{source}/{suffix}"
        );
    }
    assert!(compiled.decision("stableenrich_help").excluded);
    assert!(compiled.decision("stableenrich_serper_images").excluded);
    assert!(compiled.decision("stableenrich_serper_lens").excluded);
    assert!(compiled.decision("stableenrich_serper_shopping").excluded);
    let rules = config.sources["openwebninja"].send_tools.as_ref().unwrap();
    let compiled = CompiledRules::new(rules, "openweb").unwrap();
    for (name, target) in [
        ("openweb_realtime_amazon_data_search", "shopping"),
        ("openweb_realtime_lens_data_ocr", "shopping"),
        ("openweb_realtime_zillow_data_search", "property"),
        ("openweb_real_time_redfin_data_property_details", "property"),
        ("openweb_jsearch_search_v2", "business"),
        (
            "openweb_realtime_glassdoor_data_company_reviews",
            "business",
        ),
        ("openweb_local_business_data_search", "travel"),
        ("openweb_waze_alerts_and_jams", "travel"),
        ("openweb_realtime_books_data_search", "web"),
        ("openweb_realtime_image_search_search", "web"),
        ("openweb_reverse_image_search", "web"),
        ("openweb_yelp_business_data_search", "travel"),
        ("openweb_yelp_business_data_business_details", "travel"),
        ("openweb_yelp_business_data_business_reviews", "travel"),
        ("openweb_realtime_events_data_search_events", "travel"),
        ("openweb_realtime_events_data_event_details", "travel"),
        (
            "openweb_trustpilot_company_and_reviews_company_details",
            "business",
        ),
        (
            "openweb_trustpilot_company_and_reviews_company_reviews",
            "business",
        ),
        (
            "openweb_realtime_ecommerce_data_google_shopping_product_reviews",
            "shopping",
        ),
        (
            "openweb_realtime_ecommerce_data_google_shopping_store_reviews",
            "shopping",
        ),
        ("openweb_real_time_walmart_data_product_reviews", "shopping"),
        ("openweb_real_time_ebay_data_seller_feedback", "shopping"),
        (
            "openweb_realtime_homedepot_data_product_reviews",
            "shopping",
        ),
        ("openweb_real_time_wayfair_data_product_reviews", "shopping"),
        ("openweb_play_store_apps_search", "business"),
        ("openweb_play_store_apps_app_details", "business"),
        ("openweb_play_store_apps_app_reviews", "business"),
        ("openweb_play_store_apps_categories", "business"),
        ("openweb_play_store_apps_top_free_apps", "business"),
        ("openweb_play_store_apps_top_grossing_apps", "business"),
        ("openweb_play_store_apps_top_paid_apps", "business"),
    ] {
        assert_eq!(compiled.decision(name).targets, [target], "{name}");
    }
    for name in [
        "openweb_realtime_ecommerce_data_google_shopping_product_price_history",
        "openweb_realtime_amazon_data_product_reviews",
        "openweb_trustpilot_company_and_reviews_company_search",
        "openweb_play_store_apps_top_free_games",
        "openweb_play_store_apps_top_grossing_games",
        "openweb_play_store_apps_top_paid_games",
    ] {
        assert!(compiled.decision(name).excluded, "{name}");
    }
    let rules = config.sources["glim"].send_tools.as_ref().unwrap();
    let compiled = CompiledRules::new(rules, "glim").unwrap();
    assert!(compiled.decision("glim_amazon_search").excluded);
}
#[test]
fn research_desk_maxwell_loads_without_removed_court_search() {
    let config: MetaConfig = toml::from_str(include_str!(
        "../../examples/deployments/research_desk.toml"
    ))
    .unwrap();
    let mut rules = config.sources["maxwell"].send_tools.clone().unwrap();
    // Existing local copies can retain the old exclusion without breaking loading.
    rules[0]
        .tools
        .as_mut()
        .unwrap()
        .push("courts_search".into());
    // Witness only the removed-court failure: synthesize the other exact
    // selectors rather than freeze Maxwell's unrelated changing inventory.
    let mut names: BTreeSet<_> = rules
        .iter()
        .flat_map(|r| r.tools.iter().flatten())
        .filter(|name| !name.contains(['*', '?']) && name.as_str() != "courts_search")
        .cloned()
        .collect();
    names.extend([
        "gov_pl_companies".into(),
        "future_unused".into(),
        "doctor_buy".into(),
    ]);
    let operations: Vec<_> = names
        .into_iter()
        .map(|name| {
            json!({
                "method":"GET", "path":format!("/v1/{}",name.replace('_',"/"))
            })
        })
        .collect();
    let provider = toml::from_str(include_str!("../../providers/maxwell.toml")).unwrap();
    let source = Source::from_document(
        "maxwell",
        provider,
        std::sync::Arc::new(json!({"operations":operations})),
    )
    .unwrap()
    .with_send_tools("maxwell", Some(rules.clone()))
    .unwrap();
    assert!(
        source
            .tools
            .iter()
            .all(|tool| tool.name != "maxwell_courts_search")
    );
    let compiled = CompiledRules::new(&rules, "maxwell").unwrap();
    for (name, target) in [
        ("ski_prices", "travel"),
        ("gov_pl_companies", "business"),
        ("openfda_drug_label", "health"),
    ] {
        let name = format!("maxwell_{name}");
        assert!(source.tools.iter().any(|tool| tool.name == name));
        assert_eq!(compiled.decision(&name).targets, [target]);
    }
    for name in [
        "gov_br_companies",
        "future_unused",
        "doctor_buy",
        "courts_search",
    ] {
        assert!(compiled.decision(&format!("maxwell_{name}")).excluded);
    }
}

fn rules(value: Value) -> Vec<SendToolsRule> {
    serde_json::from_value(value).unwrap()
}
fn source(send_tools: Vec<SendToolsRule>, settings: &str) -> Result<Source> {
    let cfg = toml::from_str(&format!(
        "prefix='vendor'\nbase_url='https://example.com'\n{settings}"
    ))?;
    Source::from_document(
        "alias",
        cfg,
        std::sync::Arc::new(json!({"operations":[
            {"method":"GET","path":"/read"},
            {"method":"GET","path":"/hidden"},
            {"method":"GET","path":"/family/new"}
        ]})),
    )?
    .with_send_tools("alias", Some(send_tools))
}

#[test]
fn malformed_rules_reject_ambiguous_or_incomplete_distribution() {
    for send_tools in [
        json!([]),
        json!([{"to":[]}]),
        json!([{"to":["one","one"]}]),
        json!([{"to":["one","exclude"]}]),
        json!([{"to":"missing"}]),
        json!([{"to":"one","tools":[]}]),
        json!([{"to":"one","tools":["read"]}]),
        json!([{"to":"one"},{"to":"two"}]),
        json!([{"to":"one","tools":[""]},{"to":"two"}]),
    ] {
        let mut value = fixture();
        value["sources"]["alias"]["send_tools"] = send_tools.clone();
        assert!(
            EffectiveBindings::resolve(&config(&value)).is_err(),
            "{send_tools}"
        );
    }
    assert!(serde_json::from_value::<SendToolsRule>(json!({"to":"one","typo":true})).is_err());
    // Deployment syntax must not escape into reusable provider configuration.
    assert!(toml::from_str::<Config>("send_tools = [{to = 'one'}]").is_err());
}

#[tokio::test]
async fn obsolete_send_field_is_rejected_with_or_without_send_tools() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deployment.toml");
    for keep_send_tools in [false, true] {
        let mut value = fixture();
        if !keep_send_tools {
            value["sources"]["alias"]
                .as_object_mut()
                .unwrap()
                .remove("send_tools");
        }
        value["sources"]["alias"]["send"] = json!([{"to":"one"}]);
        std::fs::write(&path, toml::to_string(&config(&value)).unwrap()).unwrap();
        let error = Deployment::show_config(&path).await.err().unwrap();
        assert!(matches!(
            error.downcast_ref::<crate::config_io::ParseError>(),
            Some(crate::config_io::ParseError::Toml("unknown field", _))
        ));
        assert!(!format!("{error:?}").contains("`send`"));
    }
}

#[test]
fn exclude_reservation_and_legacy_attachment_bypass_are_conditional() {
    let mut value = fixture();
    value["servers"]["exclude"] = value["servers"]["two"].clone();
    assert!(EffectiveBindings::resolve(&config(&value)).is_err());
    value["sources"]["alias"]
        .as_object_mut()
        .unwrap()
        .remove("send_tools");
    value["servers"]["one"]["sources"] = json!(["alias"]);
    let legacy = config(&value);
    assert!(EffectiveBindings::resolve(&legacy).is_ok());
    value["sources"]["alias"]["send_tools"] = json!([{"to":"two"}]);
    value["servers"].as_object_mut().unwrap().remove("exclude");
    let error = EffectiveBindings::resolve(&config(&value)).err().unwrap();
    assert!(error.to_string().contains("cannot also appear"));
}

#[test]
fn potential_graph_retains_shadowed_and_future_destinations_with_origins() {
    let mut value = fixture();
    value["sources"]["alias"]["send_tools"] = json!([
        {"to":["one","two"],"tools":["*"]},
        {"to":"two","tools":["future_*"]},
        {"to":"exclude"}
    ]);
    value["sources"]["legacy"] = json!({});
    value["servers"]["one"]["sources"] = json!(["legacy"]);
    value["sources"]["excluded"] = json!({"send_tools":[{"to":"exclude"}]});
    let authored = config(&value);
    let graph = EffectiveBindings::resolve(&authored).unwrap();
    assert_eq!(
        graph.0["two"]["alias"],
        [
            "sources.alias.send_tools[0].to",
            "sources.alias.send_tools[1].to"
        ]
    );
    assert_eq!(graph.0["one"]["legacy"], ["servers.one.sources[0]"]);
    assert!(
        graph
            .0
            .values()
            .all(|edges| !edges.contains_key("excluded"))
    );
    let effective = graph.listeners(&authored);
    assert_eq!(effective["one"].sources, ["legacy", "alias"]);
    assert_eq!(authored.servers["one"].sources, ["legacy"]);
    assert!(authored.servers["two"].sources.is_empty());
}

#[test]
fn matching_strips_only_resolved_prefix_once_and_keeps_case_and_suffixes() {
    let send_tools = rules(json!([
        {"to":"exclude","tools":["help"]},
        {"to":"one","tools":["locus_*","read_?et","item_*_2"]},
        {"to":"two"}
    ]));
    let compiled = CompiledRules::new(&send_tools, "locus").unwrap();
    for (name, suffix, winner) in [
        ("locus_help", "help", 0),
        ("locus_locus_zoning", "locus_zoning", 1),
        ("locus_read_get", "read_get", 1),
        ("locus_item_name_2", "item_name_2", 1),
        ("locus_READ_get", "READ_get", 2),
        ("alias_help", "alias_help", 2),
        ("locus_future", "future", 2),
    ] {
        let decision = compiled.decision(name);
        assert_eq!((decision.suffix, decision.rule_index), (suffix, winner));
    }
}

#[test]
fn first_match_consumes_tools_but_exact_selector_validation_precedes_consumption() {
    let send_tools = rules(json!([
        {"to":"exclude","tools":["hidden"]},
        {"to":["one","two"],"tools":["read"]},
        {"to":"two","tools":["hidden"]},
        {"to":"one"}
    ]));
    let loaded = source(send_tools, "").unwrap();
    let compiled = CompiledRules::new(loaded.send_tools.as_ref().unwrap(), "vendor").unwrap();
    let hidden = compiled.decision("vendor_hidden");
    assert!(hidden.excluded && hidden.targets.is_empty());
    assert_eq!(hidden.rule_index, 0);
    assert_eq!(compiled.decision("vendor_read").targets, ["one", "two"]);
    assert_eq!(compiled.decision("vendor_family_new").rule_index, 3);
    // A wildcard with no matches remains advisory.
    assert!(
        source(
            rules(json!([
                {"to":"two","tools":["future_*"]},{"to":"one"}
            ])),
            ""
        )
        .is_ok()
    );
}

#[test]
fn source_filters_precede_distribution_even_for_exclusion_only_sources() {
    let send_tools = rules(json!([
        {"to":"exclude","tools":["hidden"]},{"to":"exclude"}
    ]));
    assert!(source(send_tools.clone(), "").is_ok());
    let loaded = source(send_tools, "exclude_tools=['vendor_hidden']").unwrap();
    assert!(loaded.tools.iter().all(|tool| tool.name != "vendor_hidden"));
}

#[test]
fn invalid_distribution_selectors_preserve_details_with_safe_selection_diagnostics() {
    let error = source(
        rules(json!([
            {"to":"two","tools":["private_selector"]},{"to":"one"}
        ])),
        "",
    )
    .err()
    .unwrap();
    assert!(
        format!("{error:#}")
            .contains("source alias: send_tools[0] unknown tool selector private_selector")
    );
    let failure = startup::catalog_failure(&error, "fetch_parse");
    assert_eq!(failure.stage, "selection");
    assert_eq!(
        failure.reason,
        "Source distribution tool selectors are invalid; check the source send_tools rules against its available tools"
    );
    assert!(!failure.reason.contains("private_selector"));
    assert_eq!(failure.http_status, None);
}

#[test]
fn routing_and_final_listener_filters_share_selected_inventory() {
    let mut value = fixture();
    value["sources"]["alias"]["send_tools"] = json!([
        {"to":"exclude","tools":["hidden"]},
        {"to":["one","two"],"tools":["read"]},
        {"to":"two"}
    ]);
    value["servers"]["two"]["exclude_tools"] = json!(["vendor_read"]);
    let authored = config(&value);
    let listeners = EffectiveBindings::resolve(&authored)
        .unwrap()
        .listeners(&authored);
    let sources = BTreeMap::from([(
        "alias".into(),
        source(authored.sources["alias"].send_tools.clone().unwrap(), "").unwrap(),
    )]);
    let selected = |name: &str| {
        listener_tool_inventory(name, &listeners[name], &sources, &BTreeMap::new(), false)
            .unwrap()
            .tools
            .into_iter()
            .map(|(_, t)| t.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(selected("one"), ["vendor_read"]);
    assert_eq!(selected("two"), ["vendor_family_new"]);
}

fn managed() -> Value {
    json!({"mode":"zcash_rotation","reserves":{"small":{"funding_amount_usdc":"5"}},
    "max_api_payment_usdc":"1","max_retirement_remainder_usdc":"0",
    })
}

#[test]
fn observation_retains_known_groups_despite_unrelated_invalid_bindings() {
    let mut value = fixture();
    value["wallets"]["explicit"] = managed();
    value["wallet_templates"] = json!({"template":managed()});
    value["wallet_assignment"] = json!({"scope":"binding","template":"template"});
    value["servers"]["one"]
        .as_object_mut()
        .unwrap()
        .remove("wallet");
    value["sources"]["broken"] = json!({"send_tools":[{"to":"unknown"}]});
    let cfg = config(&value);
    assert!(EffectiveBindings::resolve(&cfg).is_err());
    assert_eq!(
        assignment::managed_profiles(&cfg)
            .into_keys()
            .collect::<Vec<_>>(),
        ["auto_v1_binding_3_one_alias", "explicit"]
    );
}

#[test]
fn automatic_identities_depend_on_bindings_not_rule_order() {
    for (scope, expected) in [
        ("deployment", vec!["auto_v1_deployment"]),
        ("server", vec!["auto_v1_server_one", "auto_v1_server_two"]),
        ("source", vec!["auto_v1_source_alias"]),
        (
            "binding",
            vec!["auto_v1_binding_3_one_alias", "auto_v1_binding_3_two_alias"],
        ),
    ] {
        let mut value = fixture();
        for name in ["one", "two"] {
            value["servers"][name]
                .as_object_mut()
                .unwrap()
                .remove("wallet");
        }
        value["wallet_templates"] = json!({"template":managed()});
        value["wallet_assignment"] = json!({"scope":scope,"template":"template"});
        for send_tools in [
            json!([{"to":"one","tools":["read"]},{"to":"two"}]),
            json!([{"to":"two","tools":["hidden"]},{"to":"one"}]),
        ] {
            value["sources"]["alias"]["send_tools"] = send_tools;
            let resolved = assignment::resolve(&config(&value)).unwrap();
            assert_eq!(
                resolved
                    .generated
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
}

#[test]
fn fanout_preserves_source_then_listener_wallet_precedence_and_exclusion_has_no_demand() {
    let mut value = fixture();
    value["wallets"]["other"] = value["wallets"]["payer"].clone();
    value["servers"]["two"]["wallet"] = json!("other");
    value["sources"]["alias"]["send_tools"] = json!([{"to":["one","two"]}]);
    let resolved = assignment::resolve(&config(&value)).unwrap();
    assert_eq!(resolved.bindings["one"]["alias"].wallet, "payer");
    assert_eq!(resolved.bindings["two"]["alias"].wallet, "other");
    value["sources"]["alias"]["wallet"] = json!("payer");
    let resolved = assignment::resolve(&config(&value)).unwrap();
    for listener in ["one", "two"] {
        assert_eq!(resolved.bindings[listener]["alias"].wallet, "payer");
        assert_eq!(
            resolved.bindings[listener]["alias"].origin,
            "sources.alias.wallet"
        );
    }
    value["sources"]["alias"]
        .as_object_mut()
        .unwrap()
        .remove("wallet");
    value["sources"]["alias"]["send_tools"] = json!([{"to":"exclude"}]);
    for listener in ["one", "two"] {
        value["servers"][listener]
            .as_object_mut()
            .unwrap()
            .remove("wallet");
    }
    let resolved = assignment::resolve(&config(&value)).unwrap();
    assert!(resolved.bindings.values().all(BTreeMap::is_empty));
    assert!(resolved.generated.is_empty());
}

#[tokio::test]
async fn offline_show_explanation_and_authored_snapshot_agree_with_publication() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spec.json"),
        serde_json::to_vec(&json!({"paths":{
            "/read":{"get":{}},"/hidden":{"get":{}},"/future":{"post":{}}
        }}))
        .unwrap(),
    )
    .unwrap();
    let mut value = fixture();
    value["sources"]["alias"]["spec"] = json!("spec.json");
    value["sources"]["alias"]["send_tools"] = json!([
        {"to":"exclude","tools":["hidden"]},
        {"to":["one","two"],"tools":["read"]},{"to":"two"}
    ]);
    value["servers"]["two"]["exclude_tools"] = json!(["vendor_read"]);
    let path = dir.path().join("deployment.toml");
    std::fs::write(&path, toml::to_string(&config(&value)).unwrap()).unwrap();
    let shown = Deployment::show_config(&path).await.unwrap();
    assert!(shown["sources"]["alias"].get("send").is_none());
    assert_eq!(
        shown["sources"]["alias"]["send_tools"],
        value["sources"]["alias"]["send_tools"]
    );
    assert_eq!(shown["servers"]["one"]["sources"], json!([]));
    let deployment = Deployment::load(&path).await.unwrap();
    let explained = deployment.explain_routing().unwrap();
    let decision = |name: &str| {
        explained["alias"]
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
        "payer"
    );
    assert_eq!(decision("vendor_future")["catch_all"], true);
    let snapshot = deployment.qualification_snapshot();
    assert!(
        snapshot["deployment"]["sources"]["alias"]
            .get("send")
            .is_none()
    );
    assert_eq!(
        snapshot["deployment"]["sources"]["alias"]["send_tools"],
        value["sources"]["alias"]["send_tools"]
    );
    let restored: MetaConfig = serde_json::from_value(snapshot["deployment"].clone()).unwrap();
    assert!(
        restored
            .servers
            .values()
            .all(|listener| listener.sources.is_empty())
    );
    let restored_path = dir.path().join("restored.toml");
    std::fs::write(&restored_path, toml::to_string(&restored).unwrap()).unwrap();
    let reloaded = Deployment::load(&restored_path).await.unwrap();
    assert_eq!(
        serde_json::to_value(reloaded.inventory()).unwrap(),
        snapshot["inventory"]
    );
    assert_eq!(reloaded.explain_routing().unwrap(), explained);
    // Old snapshots remain legacy attachments, with suffixes still explained.
    value["sources"]["alias"]
        .as_object_mut()
        .unwrap()
        .remove("send_tools");
    value["servers"]["one"]["sources"] = json!(["alias"]);
    value["servers"]["two"]["sources"] = json!(["alias"]);
    std::fs::write(&restored_path, toml::to_string(&config(&value)).unwrap()).unwrap();
    let legacy = Deployment::load(&restored_path).await.unwrap();
    let legacy_explanation = legacy.explain_routing().unwrap();
    assert!(
        legacy_explanation["alias"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["suffix"]
                .as_str()
                .is_some_and(|suffix| !suffix.starts_with("vendor_"))
                && tool["rule_index"].is_null())
    );
}

#[tokio::test]
async fn serving_selection_distinguishes_empty_coverage_and_source_admission_failure() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spec.json"),
        r#"{"paths":{"/read":{"get":{"description":"private upstream prose"}}}}"#,
    )
    .unwrap();
    let mut value = fixture();
    value["sources"]["alias"]["spec"] = json!("spec.json");
    value["sources"]["other"] =
        json!({"spec":"spec.json","base_url":"https://example.com","send_tools":[{"to":"two"}]});
    let path = dir.path().join("deployment.toml");
    std::fs::write(&path, toml::to_string(&config(&value)).unwrap()).unwrap();
    let mut reserved = value.clone();
    reserved["sources"]["alias"]["prefix"] = json!("dyn");
    let strict_path = dir.path().join("reserved.toml");
    std::fs::write(&strict_path, toml::to_string(&config(&reserved)).unwrap()).unwrap();
    let strict_error = Deployment::load(&strict_path).await.err().unwrap();
    assert!(format!("{strict_error:#}").contains("static tool uses reserved namespace"));
    let payer = PaidClient::new(
        Payer::new(&format!("{:064x}", 2), SpendPolicy::dollars("1").unwrap()).unwrap(),
    );
    let wallets = BTreeMap::from([("payer".into(), payer)]);
    for (case, expected) in [
        (
            "selector",
            "A configured tool selection matches no available tools",
        ),
        ("empty", "No static API tools are selected"),
        (
            "reserved",
            "Static tools use a reserved management namespace",
        ),
    ] {
        let mut deployment = Deployment::load(&path).await.unwrap();
        match case {
            "selector" => {
                deployment.listeners.get_mut("one").unwrap().include_tools =
                    vec!["vendor_private_typo".into()]
            }
            "empty" => {
                let listener = deployment.listeners.get_mut("one").unwrap();
                listener.discover_on_demand = false;
                listener.include_tools = vec!["vendor_missing*".into()];
            }
            "reserved" => {
                let source = deployment.sources.get_mut("alias").unwrap();
                let mut cfg = source.config.clone();
                cfg.prefix = Some("dyn".into());
                *source = Source::from_document("alias", cfg, source.document.clone())
                    .unwrap()
                    .with_send_tools("alias", source.send_tools.clone())
                    .unwrap();
            }
            _ => unreachable!(),
        }
        if case == "reserved" {
            let error = deployment.refresh_selection(true).unwrap_err();
            assert!(
                startup::catalog_failure(&error, "selection")
                    .reason
                    .starts_with(expected)
            );
            assert!(deployment.selection_errors.is_empty());
            assert_eq!(deployment.selected["one"][0].1.name, "vendor_read");
            assert_eq!(deployment.selected["two"][0].0, "other");
            continue;
        }
        deployment.refresh_selection(true).unwrap();
        assert!(deployment.selection_errors.is_empty());
        assert!(!deployment.selection_errors.contains_key("two"));
        let servers = deployment.build_servers(&wallets);
        let instructions = servers["one"].instructions.as_deref().unwrap();
        assert!(instructions.contains(expected), "{instructions}");
        assert!(
            !instructions.contains("vendor_private_typo")
                && !instructions.contains("private upstream prose"),
            "{instructions}"
        );
        assert_eq!(servers["one"].catalog.read().views["default"].len(), 0);
        assert_eq!(servers["two"].catalog.read().views["default"].len(), 1);
    }
}

#[tokio::test]
async fn reserved_builtin_names_only_fail_the_source_and_its_required_listener() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("invalid.json"),
        r#"{"paths":{"/treazury_swap_status":{"get":{}},"/read":{"get":{}}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("healthy.json"),
        r#"{"paths":{"/read":{"get":{}}}}"#,
    )
    .unwrap();
    let path = dir.path().join("deployment.toml");
    let mut value = fixture();
    value["sources"]["alias"]["prefix"] = json!("x402");
    value["sources"]["alias"]["spec"] = json!("invalid.json");
    value["sources"]["alias"]["send_tools"] =
        json!([{"to":"one","tools":["read"]},{"to":"exclude"}]);
    value["sources"]["healthy"] = json!({"spec":"healthy.json","base_url":"https://example.com",
        "send_tools":[{"to":"two"}]});

    for optional in [false, true] {
        value["sources"]["alias"]["allow_catalog_failure"] = json!(optional);
        std::fs::write(&path, toml::to_string(&config(&value)).unwrap()).unwrap();
        let error = Deployment::load(&path).await.err().unwrap();
        assert!(error.is::<startup::ReservedBuiltinNamespace>());
        let deployment = Deployment::load_for_unsigned_serving(&path).await.unwrap();
        assert!(!deployment.sources.contains_key("alias"));
        assert!(deployment.unavailable_sources.contains_key("alias"));
        assert!(deployment.selected["one"].is_empty());
        assert_eq!(
            deployment.endpoint_readiness("one").unwrap().is_ok(),
            optional
        );
        assert!(deployment.endpoint_readiness("two").unwrap().is_ok());
        assert_eq!(deployment.selected["two"][0].1.name, "healthy_read");
    }
}

#[tokio::test]
async fn reserved_dynamic_names_isolate_offending_sources_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    // Both reserved sources expose only the colliding dyn_read tool so
    // inventory.tools contains no dyn_* entries; symmetric collisions must still
    // isolate both sources as unavailable rather than leaving them loaded.
    std::fs::write(
        dir.path().join("reserved.json"),
        r#"{"paths":{"/read":{"get":{}}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("healthy.json"),
        r#"{"paths":{"/read":{"get":{}}}}"#,
    )
    .unwrap();
    let path = dir.path().join("deployment.toml");
    let mut value = fixture();
    value["sources"]["alias"]["prefix"] = json!("dyn");
    value["sources"]["alias"]["spec"] = json!("reserved.json");
    value["sources"]["alias"]["send_tools"] = json!([{"to":"one"}]);
    value["sources"]["second_reserved"] = json!({
        "spec":"reserved.json",
        "base_url":"https://example.com",
        "prefix":"dyn",
        "send_tools":[{"to":"one"}]
    });
    value["sources"]["sibling"] = json!({
        "spec":"healthy.json",
        "base_url":"https://example.com",
        "send_tools":[{"to":"one"}]
    });
    value["sources"]["unrelated"] = json!({
        "spec":"healthy.json",
        "base_url":"https://example.com",
        "send_tools":[{"to":"two"}]
    });

    let single_path = dir.path().join("single_reserved.toml");
    let mut single = value.clone();
    single["sources"]
        .as_object_mut()
        .unwrap()
        .remove("second_reserved");
    std::fs::write(&single_path, toml::to_string(&config(&single)).unwrap()).unwrap();
    let single_error = Deployment::load(&single_path).await.err().unwrap();
    assert!(
        format!("{single_error:#}").contains("static tool uses reserved namespace"),
        "{single_error:#}"
    );

    for optional in [false, true] {
        value["sources"]["alias"]["allow_catalog_failure"] = json!(optional);
        value["sources"]["second_reserved"]["allow_catalog_failure"] = json!(optional);
        std::fs::write(&path, toml::to_string(&config(&value)).unwrap()).unwrap();
        assert!(Deployment::load(&path).await.is_err());

        let deployment = Deployment::load_for_unsigned_serving(&path).await.unwrap();
        for bad in ["alias", "second_reserved"] {
            assert!(!deployment.sources.contains_key(bad), "{bad}");
            assert!(deployment.unavailable_sources.contains_key(bad), "{bad}");
        }
        assert_eq!(
            deployment.selected["one"]
                .iter()
                .map(|(_, tool)| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec!["sibling_read"]
        );
        assert_eq!(
            deployment.endpoint_readiness("one").unwrap().is_ok(),
            optional
        );
        assert!(deployment.endpoint_readiness("two").unwrap().is_ok());
        assert_eq!(
            deployment.selected["two"]
                .iter()
                .map(|(_, tool)| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec!["unrelated_read"]
        );
    }
}

#[tokio::test]
async fn serving_selection_preserves_cross_listener_cover_ownership() {
    if crate::test_log_capture::run_in_child(
        "deployment::routing_tests::serving_selection_preserves_cross_listener_cover_ownership",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spec.json"),
        r#"{"paths":{"/read":{"get":{}}}}"#,
    )
    .unwrap();
    for bootstrap in [false, true] {
        let mut value = fixture();
        value["network"] = json!({"cover_traffic_enabled": true});
        value["sources"]["alias"]["spec"] = json!("spec.json");
        value["sources"]["other"] = json!({"spec":"spec.json","base_url":"https://example.com","send_tools":[{"to":"two"}]});
        if bootstrap {
            let managed = json!({"mode":"zcash_rotation", "max_api_payment_usdc":"1", "reserves":{"small":{"funding_amount_usdc":"2"}}});
            value["wallets"]["payer"] = managed.clone();
            value["wallets"]["participant"] = managed;
            value["treasury"] = json!({"state_dir":"never-opened"});
            value["funding"] = json!({});
            value["sources"]["other"]["wallet"] = json!("participant");
            value["wallet_bootstrap"] =
                json!({"bootstrap_group":"payer", "deferred_groups":["participant"]});
        }
        let path = dir.path().join("deployment.toml");
        std::fs::write(&path, toml::to_string(&config(&value)).unwrap()).unwrap();
        let mut deployment = Deployment::load(&path).await.unwrap();
        let mut cover = crate::cover::example_config();
        cover.url = "https://example.com/cover".into();
        for source in deployment.sources.values_mut() {
            source.config.cover_traffic = Some(cover.clone());
        }
        // The same owner key spans two listeners. Per-listener validation would
        // incorrectly accept these conflicting profiles independently.
        deployment
            .sources
            .get_mut("other")
            .unwrap()
            .config
            .cover_traffic
            .as_mut()
            .unwrap()
            .concurrency = 1;
        // Qualification's catalog snapshot is prepared before a run installs
        // its qualification binding. It still uses destination authority.
        let mut snapshot_config = config(&value);
        for id in ["alias", "other"] {
            let cover = deployment.sources[id]
                .config
                .cover_traffic
                .as_ref()
                .unwrap();
            snapshot_config
                .sources
                .get_mut(id)
                .unwrap()
                .provider
                .insert(
                    "cover_traffic".into(),
                    toml::Value::try_from(cover).unwrap(),
                );
        }
        std::fs::write(&path, toml::to_string(&snapshot_config).unwrap()).unwrap();
        let (snapshot, _) = Deployment::inspect_catalogs(&path, None).await;
        assert_eq!(snapshot.is_ok(), bootstrap, "{:?}", snapshot.err());
        let error = deployment.refresh_selection(true).unwrap_err();
        assert!(
            format!("{error:#}").contains("conflicting cover settings for shared wallet/origin")
        );
        assert!(deployment.selection_errors.is_empty());
        assert_eq!(deployment.selected["one"].len(), 1);
        assert_eq!(deployment.selected["two"].len(), 1);
        deployment
            .sources
            .get_mut("other")
            .unwrap()
            .config
            .cover_traffic = Some(cover);
        deployment.refresh_selection(true).unwrap();
        assert_eq!(deployment.selected["one"][0].0, "alias");
        assert_eq!(deployment.selected["two"][0].0, "other");
    }
}

#[test]
fn exclusion_only_sources_never_demand_a_metadata_relay_payer() {
    let example: MetaConfig = toml::from_str(include_str!(
        "../../examples/deployments/comprehensive.toml"
    ))
    .unwrap();
    let mut policy = example.relay_fallback.unwrap();
    policy.sources.clear();
    policy.wallet = None;
    let mut value = fixture();
    value["sources"]["alias"]["send_tools"] = json!([{"to":"exclude"}]);
    for explicit_source in [false, true] {
        if explicit_source {
            value["sources"]["alias"]["wallet"] = json!("payer");
        }
        for override_wallet in [None, Some("payer".to_owned())] {
            policy.wallet = override_wallet;
            let cfg = config(&value);
            let resolution = assignment::resolve(&cfg).unwrap();
            assert!(
                crate::discovery_relay::resolve_wallets(
                    &policy,
                    &cfg,
                    &resolution,
                    ["alias".to_owned()]
                )
                .unwrap()
                .is_empty()
            );
        }
    }
    value["sources"]["alias"]
        .as_object_mut()
        .unwrap()
        .remove("send_tools");
    value["sources"]["alias"]
        .as_object_mut()
        .unwrap()
        .remove("wallet");
    policy.wallet = None;
    let cfg = config(&value);
    let resolution = assignment::resolve(&cfg).unwrap();
    assert!(
        crate::discovery_relay::resolve_wallets(&policy, &cfg, &resolution, ["alias".to_owned()])
            .is_err()
    );
}

#[test]
fn routing_precedes_same_prefix_collision_detection() {
    let left = source(rules(json!([{"to":"one"}])), "").unwrap();
    let right = source(rules(json!([{"to":"two"}])), "").unwrap();
    let sources = BTreeMap::from([("left".to_owned(), left), ("right".to_owned(), right)]);
    let mut value = fixture();
    value["sources"] = json!({
        "left":{"send_tools":[{"to":"one"}]},
        "right":{"send_tools":[{"to":"two"}]}
    });
    let config = config(&value);
    let listeners = EffectiveBindings::resolve(&config)
        .unwrap()
        .listeners(&config);
    for name in ["one", "two"] {
        let selected =
            listener_tool_inventory(name, &listeners[name], &sources, &BTreeMap::new(), false)
                .unwrap();
        assert_eq!(selected.tools.len(), 3);
        assert!(selected.conflicts.is_empty());
    }
    let mut overlapping = sources;
    overlapping.get_mut("right").unwrap().send_tools = Some(rules(json!([{"to":["one","two"]}])));
    let mut listener = listeners["one"].clone();
    listener.sources.push("right".to_owned());
    assert!(
        listener_tool_inventory("one", &listener, &overlapping, &BTreeMap::new(), false).is_err()
    );
    let serving =
        listener_tool_inventory("one", &listener, &overlapping, &BTreeMap::new(), true).unwrap();
    assert!(serving.tools.is_empty());
    assert_eq!(serving.conflicts.len(), 3);
}

#[tokio::test]
async fn partial_source_omissions_survive_overrides_and_strict_inspection_refuses_partial() {
    let directory = tempfile::tempdir().unwrap();
    let spec = directory.path().join("spec.json");
    let path = directory.path().join("deployment.toml");
    let document = json!({"openapi":"3.1.0","paths":{"/healthy":{"get":{}},"/unsupported":{"post":{"parameters":[{"name":"session","in":"cookie"}]}}}});
    std::fs::write(&spec, document.to_string()).unwrap();
    std::fs::write(
        &path,
        r#"version=1
[wallets.payer]
mode='static'
private_key_env='KEY'
[sources.alias]
spec='spec.json'
base_url='https://example.com'
prefix='vendor'
[servers.one]
listen='127.0.0.1:0'
bearer_token_env='TOKEN'
wallet='payer'
sources=['alias']
instructions_text='Operator guidance'
[servers.two]
listen='127.0.0.1:0'
bearer_token_env='TOKEN'
wallet='payer'
sources=['alias']
instructions_text=''
"#,
    )
    .unwrap();
    assert!(
        Deployment::load_for_inspection(&path, false)
            .await
            .err()
            .unwrap()
            .is::<catalog::IncompleteCatalog>()
    );
    let mut deployment = Deployment::load_for_unsigned_serving(&path).await.unwrap();
    let wallets = BTreeMap::from([("payer".into(), PaidClient::unsigned())]);
    assert!(
        deployment
            .inventory()
            .iter()
            .all(|inventory| inventory.omitted_operations["alias"].len() == 1)
    );
    let servers = deployment.build_servers(&wallets);
    for name in ["one", "two"] {
        let text = servers[name].instructions.as_deref().unwrap();
        assert!(text.contains("1 API operations are omitted"));
        assert!(text.contains("Cookie parameters"));
        assert_eq!(servers[name].catalog.read().views["default"].len(), 1);
    }
    assert!(
        servers["one"]
            .instructions
            .as_ref()
            .unwrap()
            .starts_with("Operator guidance")
    );
    drop(servers);
    let mut repaired = document;
    repaired["paths"]
        .as_object_mut()
        .unwrap()
        .remove("/unsupported");
    let old = deployment.sources.remove("alias").unwrap();
    deployment.sources.insert(
        "alias".into(),
        Source::from_document("alias", old.config, std::sync::Arc::new(repaired)).unwrap(),
    );
    deployment.refresh_selection(true).unwrap();
    assert!(deployment.build_servers(&wallets).values().all(|server| {
        !server
            .instructions
            .as_deref()
            .unwrap_or("")
            .contains("omitted")
    }));
}

#[tokio::test]
async fn all_unsupported_initial_source_publishes_empty_waiting_endpoints() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("deployment.toml");
    std::fs::write(
        directory.path().join("bad.json"),
        json!({"paths":{"/bad":{"get":{"parameters":[{"name":"cookie","in":"cookie"}]}}}})
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        directory.path().join("good.json"),
        json!({"paths":{"/good":{"get":{}}}}).to_string(),
    )
    .unwrap();
    let mut config = String::from(
        "version=1\n[wallets.payer]\nmode='static'\nprivate_key_env='KEY'\n[sources.bad]\nspec='bad.json'\nbase_url='https://example.com'\nhelp_url='https://example.com/help'\n[sources.good]\nspec='good.json'\nbase_url='https://example.com'\n",
    );
    for (name, sources, wait) in [
        ("waiting", "['bad']", true),
        ("nonwaiting", "['bad','good']", false),
        ("healthy", "['good']", true),
    ] {
        config.push_str(&format!("[servers.{name}]\nlisten='127.0.0.1:0'\nbearer_token_env='TOKEN'\nwallet='payer'\nsources={sources}\nwait_for_catalogs={wait}\ninstructions_text=''\n"));
    }
    std::fs::write(&path, config).unwrap();
    assert!(
        Deployment::load_for_inspection(&path, false)
            .await
            .err()
            .unwrap()
            .is::<catalog::IncompleteCatalog>()
    );
    let deployment = Deployment::load_for_unsigned_serving(&path).await.unwrap();
    assert!(deployment.sources["bad"].tools.is_empty());
    assert!(!deployment.sources["bad"].issues.is_empty());
    assert!(!deployment.unavailable_sources.contains_key("bad"));
    assert!(!deployment.unavailable_sources.contains_key("good"));
    let mut readiness = deployment.resolved_catalog_readiness();
    assert!(readiness.remove("waiting").unwrap().await.unwrap().is_ok());
    assert!(readiness.remove("healthy").unwrap().await.unwrap().is_ok());
    assert!(!readiness.contains_key("nonwaiting"));
    let servers =
        deployment.build_servers(&BTreeMap::from([("payer".into(), PaidClient::unsigned())]));
    assert!(servers["waiting"].catalog.read().views["default"].is_empty());
    assert_eq!(
        servers["nonwaiting"].catalog.read().views["default"].len(),
        1
    );
    for name in ["waiting", "nonwaiting"] {
        assert!(
            servers[name]
                .instructions
                .as_deref()
                .unwrap()
                .contains("1 API operations are omitted")
        );
    }
    assert!(
        !servers["healthy"]
            .instructions
            .as_deref()
            .unwrap_or("")
            .contains("omitted")
    );
}

#[test]
fn original_suffixes_keep_routes_and_exclusions_ahead_of_the_fallback() {
    let mut value = fixture();
    value["sources"]["alias"]["send_tools"] = json!([
        {"to":"exclude","tools":["hidden_hidden"]},
        {"to":"two","tools":["read_read"]},
        {"to":"one"}
    ]);
    value["servers"]["one"]["exclude_tools"] = json!(["vendor_rates_rat?s"]);
    let authored = config(&value);
    let listeners = EffectiveBindings::resolve(&authored)
        .unwrap()
        .listeners(&authored);
    let source = Source::from_document(
        "alias",
        toml::from_str("prefix='vendor'\nbase_url='https://example.com'").unwrap(),
        std::sync::Arc::new(json!({"operations":[
            {"method":"GET","path":"/hidden/hidden"},
            {"method":"GET","path":"/rates/rates"},
            {"method":"GET","path":"/read/read"},
            {"method":"GET","path":"/other"}
        ]})),
    )
    .unwrap()
    .with_send_tools("alias", authored.sources["alias"].send_tools.clone())
    .unwrap();
    let sources = BTreeMap::from([("alias".into(), source)]);
    for (name, expected) in [("one", "vendor_other"), ("two", "vendor_read")] {
        let inventory =
            listener_tool_inventory(name, &listeners[name], &sources, &BTreeMap::new(), false)
                .unwrap();
        assert!(inventory.unmatched.is_empty());
        assert_eq!(inventory.tools.len(), 1);
        assert_eq!(inventory.tools[0].1.name, expected);
    }
}

#[test]
fn shortening_cannot_override_an_explicit_exclusion_with_a_new_wildcard_match() {
    let tools = catalog::build_tools(
        &Default::default(),
        &json!({"operations":[
            {"path":"/rates","method":"get"}, {"path":"/rates/rates","method":"post"}
        ]}),
        "api",
    )
    .unwrap();
    let post = tools.iter().find(|tool| tool.method == "POST").unwrap();
    let routes = rules(json!([
        {"to":"one","tools":["*_post"]},
        {"to":"exclude","tools":["rates_rates"]},
        {"to":"two"}
    ]));
    let compiled = CompiledRules::new(&routes, "api").unwrap();
    let decision = compiled.tool_decision(post);
    assert!(decision.excluded && decision.targets.is_empty());
    assert_eq!(decision.selector, Some("rates_rates"));
    assert_eq!(decision.suffix, "rates_post");
    let routes = rules(json!([{"to":"one","tools":["rates_post"]},{"to":"exclude"}]));
    let compiled = CompiledRules::new(&routes, "api").unwrap();
    assert_eq!(compiled.tool_decision(post).targets, ["one"]);
}

#[test]
fn listener_suppresses_names_reserved_by_another_source_after_shortening() {
    let make_source = |id: &str, operations: Value| {
        Source::from_document(
            id,
            toml::from_str("prefix='api'\nbase_url='https://example.com'").unwrap(),
            std::sync::Arc::new(json!({"operations":operations})),
        )
        .unwrap()
    };
    let sources = BTreeMap::from([
        (
            "a".into(),
            make_source(
                "a",
                json!([
                    {"path":"/rates","method":"get"}, {"path":"/rates/rates","method":"post"}
                ]),
            ),
        ),
        (
            "b".into(),
            make_source(
                "b",
                json!([
                    {"path":"/rates_post","method":"get"}, {"path":"/rates_post/rates_post","method":"get"}
                ]),
            ),
        ),
    ]);
    let mut listener = config(&fixture()).servers.remove("one").unwrap();
    listener.include_tools = vec!["api_rates_post".into()];
    let mut filtered = sources.clone();
    let mut settings = filtered["b"].config.clone();
    settings.include_tools = vec!["api_*_post".into()];
    let filtered_b = Source::from_document(
        "b",
        settings,
        std::sync::Arc::new(json!({"operations":[
            {"path":"/rates_post","method":"get"}, {"path":"/rates_post/rates_post","method":"get"},
            {"path":"/other_post","method":"get"}
        ]})),
    )
    .unwrap();
    assert_eq!(filtered_b.tools.len(), 1);
    assert_eq!(filtered_b.tools[0].path, "/other_post");
    filtered.insert("b".into(), filtered_b);
    for sources in [sources, filtered] {
        for order in [["a", "b"], ["b", "a"]] {
            listener.sources = order.into_iter().map(str::to_owned).collect();
            assert!(
                listener_tool_inventory("one", &listener, &sources, &BTreeMap::new(), false)
                    .is_err()
            );
            let serving =
                listener_tool_inventory("one", &listener, &sources, &BTreeMap::new(), true)
                    .unwrap();
            assert!(serving.tools.is_empty());
            assert_eq!(serving.conflicts, ["api_rates_post"]);
        }
    }
}
