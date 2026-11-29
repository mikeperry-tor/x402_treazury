//! Small synthetic regressions for public and cache admission boundaries.
use super::*;

fn chain(length: usize) -> Value {
    let mut definitions = Map::new();
    for index in 0..length {
        definitions.insert(
            index.to_string(),
            json!({"$ref":format!("#/defs/{}", index + 1)}),
        );
    }
    definitions.insert(length.to_string(), json!({"type":"string"}));
    json!({"defs":definitions,"paths":{"/test":{"get":{"parameters":[
        {"name":"value","in":"query","schema":{"$ref":"#/defs/0"}}
    ]}}}})
}

#[test]
fn direct_value_entrypoints_reject_reference_depth_before_conversion() {
    let document = chain(70);
    for result in [
        operations(&document, None).map(|_| ()),
        build_tools(&Config::default(), &document, "test").map(|_| ()),
        tool_names_before_filtering(&Config::default(), &document, "test").map(|_| ()),
        tag_counts(&document).map(|_| ()),
    ] {
        assert!(result.unwrap_err().is::<expansion::ComplexityLimit>());
    }
    let mut unused = chain(70);
    unused["paths"]["/test"]["get"]["parameters"] = json!([]);
    // Unused definitions are not hypothetically expanded for authored sources.
    assert_eq!(operations(&unused, None).unwrap().len(), 1);
}

#[test]
fn flat_reference_chains_reject_before_recursive_projection_can_grow_the_stack() {
    let document = chain(20_000);
    let input = &document["paths"]["/test"]["get"]["parameters"][0]["schema"];
    let error = contracts::schema(&document, input, &mut expansion::Budget::default()).unwrap_err();
    let limit = error.downcast_ref::<expansion::ComplexityLimit>().unwrap();
    assert_eq!(limit.depth, 65);
}

#[test]
fn actual_reference_objects_replace_targets_and_input_failures_remain_operation_local() {
    let document = json!({"openapi":"3.1.0","components":{"parameters":{"id":{"name":"id","in":"query","schema":{"type":"string"},"description":"target"}}},"paths":{
        "/healthy":{"get":{"parameters":[{"$ref":"#/components/parameters/id","description":"ignored sibling"}]}},
        "/missing":{"get":{"parameters":[{"name":"q","in":"query","schema":{"$ref":"#/missing"}}]}},
        "/external":{"get":{"parameters":[{"name":"q","in":"query","schema":{"$ref":"https://example.com/schema"}}]}}
    }});
    let built = build_catalog(&Config::default(), &document, "test").unwrap();
    assert_eq!(built.tools.len(), 1);
    assert_eq!(built.issues.len(), 2);
    assert_eq!(
        built.tools[0].input_schema["properties"]["id"]["description"],
        "target"
    );
    assert!(
        built
            .issues
            .iter()
            .all(|issue| issue.reason == Unsupported::InputReference)
    );
    assert!(expansion::import(&document).is_err());
}
#[test]
fn composed_repeated_expansion_is_rejected_before_excessive_output_allocation() {
    let mut definitions = Map::new();
    definitions.insert("0".into(), json!({"type":"string"}));
    for index in 1..20 {
        let reference = format!("#/defs/{}", index - 1);
        definitions.insert(
            index.to_string(),
            json!({"allOf":[{"$ref":reference},{"$ref":reference}]}),
        );
    }
    let root = json!({"defs":definitions,"paths":{"/test":{"get":{"parameters":[{"name":"q","in":"query","schema":{"$ref":"#/defs/19"}}]}}}});
    assert!(
        build_catalog(&Config::default(), &root, "test")
            .unwrap_err()
            .is::<expansion::ComplexityLimit>()
    );
}

#[tokio::test]
async fn local_and_cache_admission_reject_expansion_and_304_cannot_refresh_it() {
    use crate::http_cache::{Entry, Metadata, Slot};
    use reqwest::header::{CACHE_CONTROL, ETAG, HeaderMap};
    let directory = tempfile::tempdir().unwrap();
    let document = serde_json::to_vec(&chain(70)).unwrap();
    let file = directory.path().join("catalog.json");
    tokio::fs::write(&file, &document).await.unwrap();
    assert!(
        load_json(
            file.to_str().unwrap(),
            &crate::test_tls::client("https://api.example.com"),
        )
        .await
        .unwrap_err()
        .is::<expansion::ComplexityLimit>()
    );
    let cfg = Config {
        http_cache_directory: Some(directory.path().join("cache")),
        ..Default::default()
    };
    let slot = Slot::new(
        &cfg,
        "https://example.com/spec",
        "catalog",
        cfg.max_spec_bytes,
    )
    .unwrap();
    let headers = HeaderMap::from_iter([
        (CACHE_CONTROL, "max-age=600".parse().unwrap()),
        (ETAG, "\"original\"".parse().unwrap()),
    ]);
    let entry = Entry {
        hints: None,
        metadata: Metadata::from_headers(&headers, std::time::Duration::ZERO, None).unwrap(),
        data: document,
    };
    slot.write(Some(entry.clone())).await;
    assert!(read_cached_catalog(Some(&slot)).await.is_none());
    assert!(slot.read().await.is_none());
    // Revalidation must not replace the last complete entry with rejected bytes.
    let good = Entry {
        data: b"{}".to_vec(),
        ..entry.clone()
    };
    slot.write(Some(good)).await;
    assert!(
        revalidate_cached_catalog(&headers, Some(&entry), Some(&slot), 0)
            .unwrap_err()
            .is::<expansion::ComplexityLimit>()
    );
    assert_eq!(slot.read().await.unwrap().data, b"{}");
}

#[test]
fn parse_rejection_retains_safe_resource_explanation() {
    let error = parse_document(&serde_json::to_vec(&chain(70)).unwrap()).unwrap_err();
    let failure = diagnostics::Failure::from_error(&error, "fetch_parse");
    assert!(failure.reason.contains("structural"));
    assert!(!failure.reason.contains("#/defs"));
    assert_eq!(parse_document(b"{}").unwrap(), json!({}));
}

#[test]
fn original_idempotency_schema_lookup_shares_depth_and_copy_guard() {
    let mut root = chain(70);
    root["paths"]["/test"]["get"]["parameters"][0]["name"] = json!("Idempotency-Key");
    root["paths"]["/test"]["get"]["parameters"][0]["in"] = json!("header");
    let parameter = &root["paths"]["/test"]["get"]["parameters"][0];
    assert!(
        headers::original_key_schema(&root, parameter, &mut expansion::Budget::default())
            .unwrap_err()
            .is::<expansion::ComplexityLimit>()
    );
    let root = json!({"s":{"type":"string","format":"uuid"}});
    let parameter = json!({"schema":{"$ref":"#/s","maxLength":12}});
    assert_eq!(
        headers::original_key_schema(&root, &parameter, &mut expansion::Budget::default()).unwrap(),
        &parameter["schema"]
    );
}

#[test]
fn embedded_id_resources_resolve_local_defs_percent_fragments_and_opaque_data() {
    let document = json!({
        "openapi": "3.1.0",
        "$id": "urn:doc:root-metadata",
        "components": {
            "schemas": {
                "My Type": {"type": "string", "minLength": 2},
                "a/b": {"type": "boolean"},
                "tilde~1": {"type": "integer"},
                "nested": {"leaf": {"type": "number"}},
                "arr": {"allOf": [{"type": "string", "maxLength": 5}]},
                "Container": {
                    "$id": "urn:h:w3:Container",
                    "$defs": {
                        "X": {"type": "object", "properties": {"y": {"$ref": "#/$defs/Y"}}},
                        "Y": {"type": "integer", "minimum": 7}
                    }
                }
            }
        },
        "paths": {
            "/embedded": {
                "post": {
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "$id": "urn:h:w3:J1:input",
                                    "$defs": {
                                        "s0": {"type": "integer", "minimum": 0, "maximum": 100},
                                        "s1": {"type": "string", "minLength": 1, "maxLength": 64}
                                    },
                                    "type": "object",
                                    "properties": {
                                        "count": {"$ref": "#/$defs/s0"},
                                        "label": {"$ref": "urn:h:w3:J1:input#/$defs/s1"},
                                        "nested": {
                                            "$id": "urn:h:w3:J2:nested",
                                            "$defs": {
                                                "s0": {"type": "string", "enum": ["a", "b"]}
                                            },
                                            "type": "object",
                                            "properties": {
                                                "choice": {"$ref": "#/$defs/s0"}
                                            }
                                        }
                                    },
                                    "example": {"$ref": "literal-not-a-pointer", "$id": "ignored"},
                                    "default": {"$ref": "literal-default"},
                                    "examples": [{"$ref": "literal-in-array"}]
                                }
                            }
                        }
                    }
                }
            },
            "/cross-resource": {
                "post": {
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/Container/$defs/X"}
                            }
                        }
                    }
                }
            },
            "/rfc6901": {
                "get": {
                    "parameters": [
                        {"name": "t", "in": "query", "schema": {"$ref": "#/components/schemas/My%20Type"}},
                        {"name": "slash", "in": "query", "schema": {"$ref": "#/components/schemas/a%7E1b"}},
                        {"name": "tilde", "in": "query", "schema": {"$ref": "#/components/schemas/tilde~01"}},
                        {"name": "sep", "in": "query", "schema": {"$ref": "#%2Fcomponents%2Fschemas%2Fnested%2Fleaf"}},
                        {"name": "arr", "in": "query", "schema": {"$ref": "#/components/schemas/arr/allOf/0"}}
                    ]
                }
            }
        }
    });
    expansion::import(&document).unwrap();
    let tools = build_tools(&Config::default(), &document, "api").unwrap();

    let embedded = tools.iter().find(|t| t.path == "/embedded").unwrap();
    let body = &embedded.whole_body.as_ref().unwrap().name;
    let props = &embedded.input_schema["properties"][body]["properties"];
    assert_eq!(props["count"]["type"], "integer");
    assert_eq!(props["count"]["maximum"], 100);
    assert_eq!(props["label"]["type"], "string");
    assert_eq!(props["label"]["maxLength"], 64);
    assert_eq!(
        props["nested"]["properties"]["choice"]["enum"],
        json!(["a", "b"])
    );

    let cross = tools.iter().find(|t| t.path == "/cross-resource").unwrap();
    assert_eq!(cross.input_schema["properties"]["y"]["minimum"], 7);

    let rfc = tools.iter().find(|t| t.path == "/rfc6901").unwrap();
    assert_eq!(rfc.input_schema["properties"]["t"]["type"], "string");
    assert_eq!(rfc.input_schema["properties"]["slash"]["type"], "boolean");
    assert_eq!(rfc.input_schema["properties"]["tilde"]["type"], "integer");
    assert_eq!(rfc.input_schema["properties"]["sep"]["type"], "number");
    assert_eq!(rfc.input_schema["properties"]["arr"]["maxLength"], 5);

    // Reject cross-resource $id refs, document-root $id refs, malformed escapes,
    // leading-zero array indices, and bad refs in properties/$defs named like keywords.
    for bad in [
        json!({
            "openapi": "3.1.0",
            "$id": "urn:doc:root-metadata",
            "components": {"schemas": {"X": {"type": "string"}}},
            "paths": {"/root-id": {"get": {"parameters": [
                {"name": "x", "in": "query", "schema": {"$ref": "urn:doc:root-metadata#/components/schemas/X"}}
            ]}}}
        }),
        json!({
            "openapi": "3.1.0",
            "paths": {"/bad-other-id": {"post": {"requestBody": {"content": {"application/json": {"schema": {
                "$id": "urn:h:w3:J1:input",
                "properties": {"x": {"$ref": "urn:h:w3:OTHER#/$defs/s0"}}
            }}}}}}}
        }),
        json!({
            "openapi": "3.1.0",
            "paths": {"/bad-pct": {"get": {"parameters": [
                {"name": "x", "in": "query", "schema": {"$ref": "#/components/schemas/Bad%ZZ"}}
            ]}}}
        }),
        json!({
            "openapi": "3.1.0",
            "paths": {"/bad-tilde": {"get": {"parameters": [
                {"name": "x", "in": "query", "schema": {"$ref": "#/components/schemas/bad~2escape"}}
            ]}}}
        }),
        json!({
            "openapi": "3.1.0",
            "components": {"schemas": {"arr": {"allOf": [{"type": "string"}]}}},
            "paths": {"/bad-idx": {"get": {"parameters": [
                {"name": "x", "in": "query", "schema": {"$ref": "#/components/schemas/arr/allOf/01"}}
            ]}}}
        }),
        json!({
            "openapi": "3.1.0",
            "paths": {"/prop-default": {"post": {"requestBody": {"content": {"application/json": {"schema": {
                "type": "object",
                "properties": {"default": {"$ref": "https://external.example/x"}}
            }}}}}}}
        }),
        json!({
            "openapi": "3.1.0",
            "components": {"schemas": {"X": {"$defs": {"example": {"$ref": "#/missing"}}}}},
            "paths": {}
        }),
    ] {
        assert!(
            expansion::import(&bad).is_err(),
            "expected rejection for {bad}"
        );
    }
}
