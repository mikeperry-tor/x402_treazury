//! Offline validation of committed runner presets against reviewed catalogs.
#[cfg(test)]
mod tests {
    use crate::{manifest::Manifest, planner, schema};
    use serde_json::Value;
    use std::{
        collections::{BTreeMap, BTreeSet},
        path::{Path, PathBuf},
    };
    use x402_treazury::{
        catalog::{self, Config},
        deployment::Deployment,
    };

    #[tokio::test]
    async fn scenario_presets_plan_explicit_wallet_scope_allocations_and_rounds() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let directory = root.join("tests/live/integration");
        for (name, count, reserve, jobs, pools) in [
            ("short", 1, 200_000, 0, 1),
            ("standard", 4, 800_000, 0, 2),
            ("rotation", 14, 2_800_000, 1, 2),
            ("extended", 28, 5_600_000, 2, 2),
            ("treasury-only", 26, 5_200_000, 4, 2),
            ("catalog", 3, 0, 0, 0),
            ("reliability", 2, 400_000, 0, 1),
        ] {
            let text =
                std::fs::read_to_string(directory.join(format!("{name}.example.toml"))).unwrap();
            let mut m: Manifest = toml::from_str(&text).unwrap();
            assert!(
                m.validate().is_err(),
                "{name} must retain execution-blocking placeholders"
            );
            m.run_id = "fixture".into();
            m.treasury_id = "11111111-1111-4111-8111-111111111111".into();
            m.deployment = directory.join(&m.deployment);
            for (i, window) in m.windows.iter_mut().enumerate() {
                window.not_before = 1 + i as u64 * 86400;
                window.not_after = 100 + i as u64 * 86400;
            }
            let mut config = Deployment::show_config(&m.deployment).await.unwrap();
            if jobs > 0 {
                assert!(planner::build(&m, &config).is_err());
                config["funding"]["auto_fund"] = Value::Bool(true);
            }
            let plan = planner::build(&m, &config).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            assert_eq!(m.cases.len(), count, "{name}");
            assert_eq!(plan.api_reservation_atomic, reserve, "{name}");
            assert_eq!(plan.planned_new_funding_jobs, jobs, "{name}");
            assert_eq!(plan.declared_managed_pools.len(), pools, "{name}");
            assert!(!plan.execution_authorized);
            for case in &m.cases {
                let settings: Config =
                    serde_json::from_value(config["sources"][&case.source]["settings"].clone())
                        .unwrap();
                let fixture = match case.source.as_str() {
                    "depletion" => "tests/live/fixtures/arkham.json",
                    "directory" => "tests/fixtures/x402_list_openapi.json",
                    _ => "tests/fixtures/socialfetch_openapi.json",
                };
                let document: Value =
                    serde_json::from_slice(&std::fs::read(root.join(fixture)).unwrap()).unwrap();
                let tools =
                    catalog::build_tools(&settings, &document, settings.prefix.as_deref().unwrap())
                        .unwrap();
                let tool = tools.iter().find(|t| t.name == case.tool).unwrap();
                schema::validate(&tool.input_schema, &Value::Object(case.arguments.clone()))
                    .unwrap_or_else(|e| panic!("{name}/{}: {e:#}", case.id));
                if case.tool == "depletion_balances_address" {
                    assert_eq!(case.source, "depletion");
                    assert_eq!(
                        case.arguments
                            .keys()
                            .map(String::as_str)
                            .collect::<Vec<_>>(),
                        ["body"]
                    );
                    let expected =
                        serde_json::json!({"address":"0xd8da6bf26964af9d7eed9e03e53415d37aa96045"});
                    let route = tool
                        .route(settings.base_url.as_deref().unwrap(), &case.arguments)
                        .unwrap();
                    assert_eq!(route.method, "POST");
                    assert_eq!(route.url, "https://api.arkm.com/x402/balances/address");
                    assert_eq!(route.body, Some(expected));
                    assert!(route.query.is_empty() && route.headers.is_empty());
                }
                assert!(
                    config["servers"][&case.server]["include_tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|t| t == &case.tool)
                );
            }
            if name == "standard" {
                assert_eq!(
                    plan.case_bindings["shared_a"]["wallet"],
                    plan.case_bindings["shared_b"]["wallet"]
                );
                assert_ne!(
                    plan.case_bindings["parallel_a"]["wallet"],
                    plan.case_bindings["parallel_c"]["wallet"]
                );
            }
            if name == "extended" || name == "treasury-only" {
                let crate::manifest::Scenario::Lifecycle { rounds, .. } = &m.phases[0].scenario
                else {
                    panic!("missing lifecycle")
                };
                assert_eq!(rounds.len(), 2);
                for round in rounds {
                    assert_eq!(round.depletion_cases.len(), 12);
                    if name == "treasury-only" {
                        assert_eq!(plan.funding_job_headroom, 0);
                        assert_eq!(plan.total_test_budget_atomic, reserve);
                        assert_eq!(round.service_cases.len(), 1);
                        assert!(
                            round
                                .service_cases
                                .iter()
                                .all(|id| { plan.case_bindings[id]["wallet"] == round.pool }),
                            "first use of another READY pool would require an extra refill"
                        );
                        continue;
                    }
                    assert_eq!(round.service_cases.len(), 2);
                    assert_ne!(
                        plan.case_bindings[&round.service_cases[0]]["wallet"],
                        plan.case_bindings[&round.service_cases[1]]["wallet"]
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn migrated_preset_body_arguments_preserve_original_reviewed_wire_requests() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifest: Manifest = toml::from_str(
            &std::fs::read_to_string(root.join("tests/live/integration/providers.example.toml"))
                .unwrap(),
        )
        .unwrap();
        assert!(
            manifest.validate().is_err(),
            "placeholders must still prohibit execution"
        );
        let config =
            Deployment::show_config(&root.join("tests/live/deployments/live-tor-providers.toml"))
                .await
                .unwrap();
        let reviewed: Vec<Value> =
            serde_json::from_str(include_str!("../fixtures/provider_requests.json")).unwrap();
        for (id, source, fixture, url, required) in [
            (
                "sweep_arkham",
                "arkham",
                "tests/live/fixtures/arkham.json",
                "https://api.arkm.com/x402/balances/address",
                true,
            ),
            (
                "sweep_agentfund",
                "agentfund",
                "tests/fixtures/agentfund_openapi.json",
                "https://x402.agentfund.net/x402/treasury_yield_curve",
                false,
            ),
        ] {
            let case = manifest.cases.iter().find(|case| case.id == id).unwrap();
            let legacy = reviewed.iter().find(|entry| entry["id"] == id).unwrap();
            assert_eq!(case.source, source);
            check_request(case, legacy);
            let settings: Config =
                serde_json::from_value(config["sources"][source]["settings"].clone()).unwrap();
            let document: Value =
                serde_json::from_slice(&std::fs::read(root.join(fixture)).unwrap()).unwrap();
            // Build only these two actual catalogs, independently of Exa capability work.
            let tools =
                catalog::build_tools(&settings, &document, settings.prefix.as_deref().unwrap())
                    .unwrap();
            let tool = tools.iter().find(|tool| tool.name == case.tool).unwrap();
            let body = tool.whole_body.as_ref().unwrap();
            assert_eq!(body.name, "body");
            assert_eq!(body.required, required);
            schema::validate(&tool.input_schema, &Value::Object(case.arguments.clone())).unwrap();
            let base = settings
                .base_url
                .as_deref()
                .unwrap_or_else(|| document["servers"][0]["url"].as_str().unwrap());
            let route = tool.route(base, &case.arguments).unwrap();
            assert_eq!(route.method, "POST");
            assert_eq!(route.url, url);
            assert_eq!(route.body.as_ref(), Some(&legacy["arguments"]));
            assert_eq!(route.json_media_type.as_deref(), Some("application/json"));
            assert!(route.query.is_empty() && route.headers.is_empty());
        }
    }

    #[tokio::test]
    async fn provider_preset_preserves_reviewed_calls_and_matches_offline_catalogs() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let text =
            std::fs::read_to_string(root.join("tests/live/integration/providers.example.toml"))
                .unwrap();
        let mut manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(
            manifest.validate().is_err(),
            "committed placeholders must prohibit execution"
        );
        manifest.run_id = "provider_fixture".into();
        manifest.treasury_id = "11111111-1111-4111-8111-111111111111".into();
        manifest.windows[0].not_before = 1;
        manifest.windows[0].not_after = 20000;
        manifest.deployment = root.join("tests/live/deployments/live-tor-providers.toml");
        let config = Deployment::show_config(&manifest.deployment).await.unwrap();
        let plan = planner::build(&manifest, &config).unwrap();
        assert_eq!(plan.api_reservation_atomic, 4_200_000);
        assert_eq!(plan.planned_new_funding_jobs, 0);
        assert!(!plan.execution_authorized);
        assert_eq!(manifest.cases.len(), 60);
        let sources: BTreeSet<_> = manifest.cases.iter().map(|c| c.source.as_str()).collect();
        assert_eq!(sources.len(), 22);

        // Only remote sources selected by this reviewed preset need test inputs.
        // Local production catalogs (including Kronos/RegimeShift) resolve directly.
        let fixtures = BTreeMap::from([
            ("agent402", "tests/fixtures/agent402_openapi.json"),
            ("agentfund", "tests/fixtures/agentfund_openapi.json"),
            ("arkham", "tests/live/fixtures/arkham.json"),
            ("botsmith", "tests/live/fixtures/botsmith.json"),
            ("brazilayer", "tests/fixtures/brazilayer_openapi.json"),
            ("deepline", "tests/fixtures/deepline_openapi.json"),
            ("exa", "tests/fixtures/exa_openapi.json"),
            ("google_trends", "tests/live/fixtures/google-trends.json"),
            ("lonestar", "tests/fixtures/lonestar_unified_openapi.json"),
            ("otto", "tests/fixtures/otto_openapi.json"),
            ("pdl", "tests/fixtures/pdl_openapi.json"),
            ("socialfetch", "tests/fixtures/socialfetch_openapi.json"),
            ("stableenrich", "tests/fixtures/stableenrich_openapi.json"),
            ("x402_list", "tests/fixtures/x402_list_openapi.json"),
            ("x402stock", "tests/live/fixtures/x402stock.json"),
        ]);
        let mut tools = BTreeMap::new();
        for source in sources {
            let settings: Config =
                serde_json::from_value(config["sources"][source]["settings"].clone()).unwrap();
            let path = fixtures.get(source).map_or_else(
                || {
                    let path = PathBuf::from(&settings.spec);
                    assert!(
                        path.is_absolute(),
                        "selected remote source {source} needs an explicit offline input"
                    );
                    path
                },
                |fixture| root.join(fixture),
            );
            assert!(path.is_file(), "missing offline catalog for {source}");
            let document: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let generated =
                catalog::build_tools(&settings, &document, settings.prefix.as_deref().unwrap())
                    .unwrap();
            tools.insert(source.to_owned(), generated);
        }
        for case in &manifest.cases {
            let tool = tools[&case.source]
                .iter()
                .find(|t| t.name == case.tool)
                .unwrap_or_else(|| panic!("missing reviewed tool {}", case.tool));
            schema::validate(&tool.input_schema, &Value::Object(case.arguments.clone()))
                .unwrap_or_else(|e| panic!("{}: {e:#}", case.id));
            assert!(
                config["servers"][&case.server]["include_tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t == &case.tool)
            );
            if case.help_cache.is_some() {
                assert!(case.unsigned && tool.help_url.is_some());
            }
        }
        // Independently reviewed requests, extracted from the original manifest.
        let reviewed: Vec<Value> =
            serde_json::from_str(include_str!("../fixtures/provider_requests.json")).unwrap();
        assert_eq!(reviewed.len(), 21);
        for legacy in &reviewed {
            let case = manifest
                .cases
                .iter()
                .find(|c| Some(c.id.as_str()) == legacy["id"].as_str())
                .unwrap();
            check_request(case, legacy);
        }
    }

    fn check_request(case: &crate::manifest::Case, legacy: &Value) {
        if matches!(case.id.as_str(), "sweep_arkham" | "sweep_agentfund") {
            assert_eq!(
                case.arguments
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["body"]
            );
            assert_eq!(&case.arguments["body"], &legacy["arguments"]);
        } else {
            assert_eq!(
                serde_json::to_value(&case.arguments).unwrap(),
                serde_json::to_value(&legacy["arguments"]).unwrap()
            );
        }
        assert_eq!(case.tool, legacy["tool"].as_str().unwrap());
        assert_eq!(case.reserve_usdc, legacy["reserve_usdc"].as_str().unwrap());
    }
}
