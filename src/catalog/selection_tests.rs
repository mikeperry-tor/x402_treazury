use super::*;

#[test]
fn operation_filters_precede_collision_counts_and_preserve_payloads() {
    let kept = json!({"path":"/v1/item", "method":"get", "tags":["Keep", 7],
        "description":"Vendor prose remains whole.\nSecond paragraph.",
        "params":[{"name":"query","in":"query","schema":{"type":"string"}}],
        "body":{"schema":{"type":"object"}}, "credit_pricing":{"credits":3},
        "opaque":{"nested":[1,2,3]}});
    let root = json!({"operations":[
        {"path":"/v1/item","method":"post","tags":["Keep"]},
        kept,
        {"path":"/v1/hidden","method":"get","tags":["Keep","Blocked"]},
        {"path":"/v1/other","method":"get","tags":["keep"]},
        {"path":"/v1/itemized","method":"get","tags":["Keep"]},
        {"path":"/v10/item","method":"get","tags":["Keep"]}
    ]});
    let cfg = Config {
        include_operations: vec![
            "GET /v1/item".into(),
            "GET /v1/hidden".into(),
            "GET /v1/other".into(),
            "GET /v1/itemized".into(),
            "GET /v10/item".into(),
        ],
        include: vec!["/v1".into(), "/v1/item".into()],
        exclude: vec!["/v1/itemized".into()],
        tags: vec!["Keep".into()],
        exclude_tags: vec!["Blocked".into()],
        ..Default::default()
    };
    let operations = project_operations(&cfg, &root, None).unwrap();
    let OperationSelection {
        operations: selected,
        issues,
    } = selected_operations(&cfg, &operations, "api").unwrap();
    assert!(issues.is_empty());
    let input = &selected[0].2;
    assert_eq!(
        input.routes,
        BTreeMap::from([("query".into(), "query".into())])
    );
    assert!(input.wire_names.is_empty());
    assert!(input.has_body);
    let body = input.whole_body.as_ref().expect("optional body argument");
    assert_eq!(body.name, "body");
    assert!(!body.required);
    assert_eq!(input.schema["properties"]["body"], json!({"type":"object"}));
    assert_eq!(input.json_media_type.as_deref(), Some("application/json"));
    // The digest adds the implicit JSON representation; all authored payload
    // fields still participate in the complete equality below.
    let mut expected = kept;
    expected["body"]["media_type"] = json!("application/json");
    assert_eq!(
        selected
            .into_iter()
            .map(|(op, name, _)| (op, name.name))
            .collect::<Vec<_>>(),
        vec![(&expected, "api_root".into())]
    );
}

#[test]
fn stable_inventory_order_resolves_base_method_and_duplicate_collisions() {
    let a = json!({"path":"/a", "method":"get", "description":"first duplicate"});
    let b = json!({"path":"/a", "method":"get", "description":"second duplicate"});
    let post = json!({"path":"/a", "method":"post"});
    let suffix = json!({"path":"/a_get", "method":"get"});
    let root_op = json!({"path":"/", "method":"get"});
    let root = json!({"operations":[suffix, post, a, root_op, b]});
    let operations = project_operations(&Config::default(), &root, None).unwrap();
    let OperationSelection {
        operations: selected,
        issues,
    } = selected_operations(&Config::default(), &operations, "api").unwrap();
    assert!(issues.is_empty());
    assert_eq!(
        selected
            .into_iter()
            .map(|(op, name, _)| (op, name.name))
            .collect::<Vec<_>>(),
        vec![
            (&root_op, "api_root".into()),
            (&post, "api_a".into()),
            (&suffix, "api_a_get".into()),
        ]
    );
    // Inspect both methods deliberately to exercise duplicate/suffix collisions.
    let both_methods = Config {
        prefer_post: false,
        ..Default::default()
    };
    let OperationSelection {
        operations: selected,
        issues,
    } = selected_operations(&both_methods, &operations, "api").unwrap();
    assert!(issues.is_empty());
    assert_eq!(
        selected
            .into_iter()
            .map(|(op, name, _)| (op, name.name))
            .collect::<Vec<_>>(),
        vec![
            (&root_op, "api_root".into()),
            (&a, "api_a_get".into()),
            (&b, "api_a_get_2".into()),
            (&post, "api_a_post".into()),
            (&suffix, "api_a_get_3".into()),
        ]
    );
}

#[test]
fn empty_source_filtered_inventory_and_invalid_operations_keep_error_categories() {
    let empty = selected_operations(&Config::default(), &[], "api")
        .err()
        .expect("invalid operation selection must fail");
    assert_eq!(empty.to_string(), "no operations matched");
    assert!(empty.downcast_ref::<ToolConfigurationError>().is_none());
    let cfg = Config {
        include_operations: vec!["GET /absent".into()],
        ..Default::default()
    };
    let filtered = selected_operations(&cfg, &[json!({"path":"/a","method":"get"})], "api")
        .err()
        .expect("invalid operation selection must fail");
    assert_eq!(
        filtered.to_string(),
        "invalid provider tool configuration: no operations matched"
    );
    assert!(filtered.downcast_ref::<ToolConfigurationError>().is_some());
    // Invalid entries must fail even when the allowlist would discard them.
    for invalid in [json!({"path":7,"method":"get"}), json!({"path":"/a"})] {
        let error = selected_operations(&cfg, &[invalid], "api")
            .err()
            .expect("invalid operation selection must fail");
        assert_eq!(error.to_string(), "invalid operation");
        assert!(error.downcast_ref::<ToolConfigurationError>().is_none());
    }
}

#[test]
fn compiler_validates_credit_settings_before_projecting_a_malformed_catalog() {
    let cfg = Config {
        credit_pricing: Some(CreditPricing {
            credit_cost_key: "x-credits".into(),
            usdc_per_credit: "0".into(),
        }),
        ..Config::default()
    };
    let error = build_catalog_inner(&cfg, &json!({"paths":[]}), "api").unwrap_err();
    assert!(error.is::<ToolConfigurationError>());
}

#[test]
fn consecutive_duplicate_path_segments_collapse_without_altering_other_names() {
    let cases = [
        (
            "/reverse-image-search/reverse-image-search",
            "api_reverse_image_search",
        ),
        ("/rates/rates", "api_rates"),
        ("/a/a/a", "api_a"),
        ("/Foo-Bar/foo_bar", "api_foo_bar"),
        ("/v1/asset/{asset}/vrp", "api_asset_vrp"),
        ("/a/b/a", "api_a_b_a"),
        (
            "/realtime-image-search/search",
            "api_realtime_image_search_search",
        ),
        ("/intent/{intent_id}/match", "api_intent_intent_id_match"),
        ("/c//c", "api_c"),
        ("/d/---/d", "api_d"),
        ("/v1", "api_root"),
    ];
    let ops: Vec<Value> = cases
        .iter()
        .map(|(path, _)| json!({"path": path, "method": "get"}))
        .collect();
    let cfg = Config {
        include: vec!["/v1".into(), "".into()],
        ..Default::default()
    };
    let operations = project_operations(&cfg, &json!({"operations": ops}), None).unwrap();
    let OperationSelection {
        operations: selected,
        issues,
    } = selected_operations(&cfg, &operations, "api").unwrap();
    assert!(issues.is_empty());
    let actual: BTreeMap<&str, &str> = selected
        .iter()
        .map(|(op, name, _)| (op["path"].as_str().unwrap(), name.name.as_str()))
        .collect();
    for (path, expected) in cases {
        assert_eq!(actual.get(path).copied(), Some(expected), "path {path}");
    }
}

#[test]
fn deduplicated_path_collisions_disambiguate_deterministically() {
    let root = json!({"operations": [
        {"path": "/rates", "method": "get"},
        {"path": "/rates/rates", "method": "get"},
        {"path": "/rates/rates", "method": "post"},
    ]});
    let operations = project_operations(&Config::default(), &root, None).unwrap();
    let OperationSelection {
        operations: selected,
        issues,
    } = selected_operations(&Config::default(), &operations, "api").unwrap();
    assert!(issues.is_empty());
    let names: Vec<(&str, &str, &str)> = selected
        .iter()
        .map(|(op, name, _)| {
            (
                op["path"].as_str().unwrap(),
                op["method"].as_str().unwrap(),
                name.name.as_str(),
            )
        })
        .collect();
    assert_eq!(
        names,
        vec![
            ("/rates", "get", "api_rates_get"),
            ("/rates/rates", "post", "api_rates_post"),
        ]
    );
}

#[test]
fn shortening_cannot_reassign_an_exact_selector_to_another_method() {
    let cfg = Config {
        include_tools: vec!["api_rates_post".into()],
        ..Default::default()
    };
    let root = json!({"operations":[
        {"path":"/rates", "method":"get"},
        {"path":"/rates/rates", "method":"post"},
        {"path":"/rates_post", "method":"get"}
    ]});
    let tools = build_tools(&cfg, &root, "api").unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].method, "GET");
    assert_eq!(tools[0].path, "/rates_post");
}

#[test]
fn final_names_reserve_numeric_suffixes_and_the_help_tool() {
    let cfg = Config {
        help_url: Some("https://example.com/guide".into()),
        ..Default::default()
    };
    let root = json!({"operations":[
        {"path":"/rates", "method":"get"},
        {"path":"/rates/rates", "method":"get"},
        {"path":"/rates/get/2", "method":"get"},
        {"path":"/help/help", "method":"get"}
    ]});
    let tools = build_tools(&cfg, &root, "api").unwrap();
    let paths: BTreeMap<_, _> = tools
        .iter()
        .map(|t| (t.name.as_str(), t.path.as_str()))
        .collect();
    assert_eq!(paths.len(), 5);
    assert_eq!(paths["api_rates_get_2"], "/rates/get/2");
    assert_eq!(paths["api_rates_rates"], "/rates/rates");
    assert_eq!(paths["api_help"], "https://example.com/guide");
    assert_eq!(paths["api_help_help"], "/help/help");
}

#[test]
fn exclusions_follow_original_collision_suffixes_after_shortening() {
    let root = json!({"operations":[
        {"path":"/v1/item/item", "method":"get"},
        {"path":"/v1/item_item", "method":"get"},
        {"path":"/v1/other", "method":"get"}
    ]});
    let cfg = Config {
        include: vec!["/v1".into()],
        exclude_tools: vec!["api_item_item_get*".into()],
        ..Default::default()
    };
    let tools = build_tools(&cfg, &root, "api").unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].path, "/v1/other");
}

#[test]
fn unrelated_shortening_does_not_hide_an_ambiguous_catalog() {
    let root = json!({"paths":{
        "/a-b":{"get":{}}, "/a_b":{"get":{}}, "/a_b_get_2":{"get":{}},
        "/rates/rates":{"get":{}}
    }});
    assert!(build_tools(&Config::default(), &root, "api").is_err());
}

#[test]
fn arriving_short_path_cannot_bypass_an_uncollapsed_exclusion() {
    let cfg = Config {
        exclude_tools: vec!["api_a_a_b".into()],
        ..Default::default()
    };
    for paths in [
        vec!["/a/a/b", "/other"],
        vec!["/a/a/b", "/a/b", "/other"],
        vec!["/a/b", "/a/a/b", "/other"],
    ] {
        let operations = paths
            .iter()
            .map(|path| json!({"method":"GET","path":path}))
            .collect::<Vec<_>>();
        let tools = build_tools(&cfg, &json!({"operations":operations}), "api").unwrap();
        assert_eq!(tools.len(), paths.len() - 1);
        assert!(tools.iter().all(|t| t.path != "/a/a/b"));
        if paths.len() == 3 {
            let short = tools.iter().find(|t| t.path == "/a/b").unwrap();
            assert!(short.matches_selector(&crate::deployment::pattern("api_a_b").unwrap(), true));
        }
    }
}
