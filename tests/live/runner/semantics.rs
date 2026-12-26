//! Explicit provider-content assertions, separate from MCP delivery and settlement.
use crate::registry::decisions::{Assessment, Check as CaseCheck, Status};
use crate::{
    manifest::{Manifest, Scenario},
    registry::Registry,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Check {
    JsonEquals { pointer: String, value: Value },
    JsonExists { pointer: String },
    TextContains { text: String },
}
impl<'de> Deserialize<'de> for Check {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct JsonEquals {
            pointer: String,
            value: Value,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct JsonExists {
            pointer: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct TextContains {
            text: String,
        }
        let mut map = serde_json::Map::<String, Value>::deserialize(deserializer)?;
        let kind = map
            .remove("kind")
            .ok_or_else(|| D::Error::missing_field("kind"))?;
        let kind = kind
            .as_str()
            .ok_or_else(|| D::Error::custom("provider check kind must be a string"))?;
        let payload = Value::Object(map);
        let decode = |allowed: &[&str]| {
            let has_unknown = payload
                .as_object()
                .is_some_and(|obj| obj.keys().any(|key| !allowed.contains(&key.as_str())));
            move |_| {
                D::Error::custom(if has_unknown {
                    "unknown field"
                } else {
                    "invalid provider check payload"
                })
            }
        };
        match kind {
            "json_equals" => {
                let v: JsonEquals = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&["pointer", "value"]))?;
                Ok(Self::JsonEquals {
                    pointer: v.pointer,
                    value: v.value,
                })
            }
            "json_exists" => {
                let v: JsonExists = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&["pointer"]))?;
                Ok(Self::JsonExists { pointer: v.pointer })
            }
            "text_contains" => {
                let v: TextContains = x402_treazury::qualification::records::decode(&payload)
                    .map_err(decode(&["text"]))?;
                Ok(Self::TextContains { text: v.text })
            }
            _ => Err(D::Error::custom("unknown provider check kind")),
        }
    }
}
pub fn validate(checks: &[Check]) -> Result<()> {
    ensure!(
        checks.len() <= 32,
        "provider checks exceed 32-assertion limit; no checks dropped"
    );
    for check in checks {
        ensure!(
            serde_json::to_vec(check)?.len() <= 4096,
            "provider check exceeds 4096-byte limit; no truncation permitted"
        );
        match check {
            Check::JsonEquals { pointer, .. } | Check::JsonExists { pointer } => ensure!(
                (pointer.is_empty() || pointer.starts_with('/'))
                    && pointer
                        .split('~')
                        .skip(1)
                        .all(|part| part.starts_with('0') || part.starts_with('1')),
                "invalid provider-check JSON pointer"
            ),
            Check::TextContains { text } => {
                ensure!(!text.is_empty(), "text assertion must not be empty")
            }
        }
    }
    Ok(())
}
struct ProviderResult {
    status: Status,
    category: &'static str,
    checks: Option<Vec<Value>>,
}
impl ProviderResult {
    fn assessment(self) -> Assessment {
        let mut detail = json!({"category":self.category});
        if let Some(checks) = self.checks {
            detail["checks"] = Value::Array(checks);
        }
        Assessment::new(self.status, detail)
    }
}
fn outcome(status: Status, category: &'static str) -> ProviderResult {
    ProviderResult {
        status,
        category,
        checks: None,
    }
}
fn nested_error(values: &[Value]) -> Result<bool> {
    let mut stack: Vec<_> = values.iter().map(|v| (v, 0)).collect();
    let mut nodes = 0usize;
    let mut failed = false;
    while let Some((value, depth)) = stack.pop() {
        nodes += 1;
        ensure!(
            nodes <= 100000 && depth <= 64,
            "provider semantic scan exceeds 100000 nodes or 64 levels; no partial classification"
        );
        match value {
            Value::Object(map) => {
                failed |= map.get("isError") == Some(&Value::Bool(true));
                ensure!(
                    nodes + stack.len() + map.len() <= 100000,
                    "provider semantic scan exceeds 100000 nodes; no partial classification"
                );
                stack.extend(map.values().map(|v| (v, depth + 1)));
            }
            Value::Array(items) => {
                ensure!(
                    nodes + stack.len() + items.len() <= 100000,
                    "provider semantic scan exceeds 100000 nodes; no partial classification"
                );
                stack.extend(items.iter().map(|v| (v, depth + 1)));
            }
            _ => (),
        }
    }
    Ok(failed)
}
fn evaluate_content(response: &Value, checks: &[Check]) -> Result<ProviderResult> {
    validate(checks)?;
    let Some(result) = response.get("result").filter(|v| v.is_object()) else {
        return Ok(outcome(Status::ManualReviewRequired, "missing_mcp_result"));
    };
    if result["isError"] == true {
        return Ok(outcome(Status::Failed, "mcp_is_error"));
    }
    if result.get("isError").is_some_and(|v| !v.is_boolean()) {
        return Ok(outcome(
            Status::ManualReviewRequired,
            "malformed_mcp_error_flag",
        ));
    }
    let content = match collect_provider_content(result) {
        Ok(content) => content,
        Err(assessment) => return Ok(assessment),
    };
    match nested_error(&content.json_values) {
        Ok(true) => return Ok(outcome(Status::Failed, "nested_is_error")),
        Err(_) => {
            return Ok(outcome(
                Status::ManualReviewRequired,
                "semantic_scan_limit_100000_nodes_64_levels_exceeded",
            ));
        }
        _ => (),
    }
    if checks.is_empty() {
        return Ok(outcome(
            Status::ManualReviewRequired,
            "no_declared_provider_assertions",
        ));
    }
    Ok(evaluate_assertions(&content, checks))
}

struct ProviderContent<'a> {
    json_values: Vec<Value>,
    texts: Vec<&'a str>,
}

fn collect_provider_content(result: &Value) -> Result<ProviderContent<'_>, ProviderResult> {
    let Some(content) = result["content"].as_array() else {
        return Err(outcome(
            Status::ManualReviewRequired,
            "unsupported_mcp_content",
        ));
    };
    if content.len() > 1000 {
        return Err(outcome(
            Status::ManualReviewRequired,
            "content_block_limit_1000_exceeded",
        ));
    }
    let mut json_values = Vec::new();
    let mut texts = Vec::new();
    if let Some(value) = result.get("structuredContent") {
        json_values.push(value.clone());
    }
    let has_images = content.iter().any(|block| block["type"] == "image");
    for block in content {
        if block["type"] == "text" {
            if let Some(text) = block["text"].as_str() {
                texts.push(text);
                let body = if has_images {
                    text.strip_prefix(x402_treazury::output::IMAGE_METADATA_PREFIX)
                        .unwrap_or(text)
                } else {
                    text
                };
                if let Some(value) = x402_treazury::qualification::provider_json(body)
                    .map_err(|_| outcome(Status::Invalid, "ambiguous_provider_json"))?
                    && !json_values.contains(&value)
                {
                    json_values.push(value);
                }
            } else {
                return Err(outcome(
                    Status::ManualReviewRequired,
                    "malformed_text_content",
                ));
            }
        }
    }
    Ok(ProviderContent { json_values, texts })
}

fn evaluate_assertions(content: &ProviderContent<'_>, checks: &[Check]) -> ProviderResult {
    let mut results = Vec::new();
    for check in checks {
        let tested = match check {
            Check::JsonEquals { pointer, value } => (content.json_values.len() == 1)
                .then(|| content.json_values[0].pointer(pointer) == Some(value)),
            Check::JsonExists { pointer } => (content.json_values.len() == 1)
                .then(|| content.json_values[0].pointer(pointer).is_some()),
            Check::TextContains { text } => (!content.texts.is_empty())
                .then(|| content.texts.iter().any(|actual| actual.contains(text))),
        };
        results.push(match tested {
            Some(true) => Status::Passed,
            Some(false) => Status::Failed,
            None => Status::ManualReviewRequired,
        });
    }
    let status = if results.contains(&Status::Failed) {
        Status::Failed
    } else if results.contains(&Status::ManualReviewRequired) {
        Status::ManualReviewRequired
    } else {
        Status::Passed
    };
    let checks: Vec<_> = results
        .iter()
        .enumerate()
        .map(|(index, status)| json!({"index":index,"status":status}))
        .collect();
    ProviderResult {
        status,
        category: "declared_assertions",
        checks: Some(checks),
    }
}

pub(crate) fn assess(
    registry: &Registry,
    manifest: &Manifest,
    cases: &[crate::registry::projection::CaseRow],
) -> Result<Vec<CaseCheck>> {
    let mut results = Vec::new();
    for case in &manifest.cases {
        let recorded = cases
            .iter()
            .find(|r| r.case == case.id)
            .context("semantic case missing")?;
        let phase = manifest
            .phases
            .iter()
            .find(|p| p.cases.contains(&case.id))
            .context("semantic phase missing")?;
        let skipped = recorded.execution == "SKIPPED_TARGET_REACHED";
        let evaluation = if skipped {
            outcome(Status::NotExecuted, "validated_rotation_target_reached")
        } else if recorded.execution == "COMPLETED" {
            match registry.response(&manifest.run_id, &case.id) {
                Ok(body) => evaluate_content(&body, &case.checks)?,
                Err(_) => outcome(Status::Invalid, "missing_or_changed_response_evidence"),
            }
        } else {
            outcome(Status::Unobserved, "response_not_completed")
        };
        // A successful delivery can skip assertions only after the nested
        // error scan completes. Expected Tor outage failures are not successes.
        let scan_required = recorded.execution == "COMPLETED"
            && recorded.semantic == "PASSED"
            && evaluation.category != "no_declared_provider_assertions";
        let required = !skipped
            && (scan_required
                || evaluation.status == Status::Invalid
                || evaluation.category == "nested_is_error"
                || !case.checks.is_empty()
                || matches!(
                    phase.scenario,
                    Scenario::ProviderSweep {} | Scenario::Reliability { .. }
                ));
        results.push(CaseCheck {
            case: case.id.clone(),
            required,
            assessment: evaluation.assessment(),
        });
    }
    Ok(results)
}

#[cfg(test)]
fn evaluate(response: &Value, checks: &[Check]) -> Result<Value> {
    Ok(serde_json::to_value(
        evaluate_content(response, checks)?.assessment(),
    )?)
}

#[cfg(test)]
fn qualification(report: &Value, selected: Option<&[String]>) -> Result<(bool, bool)> {
    let checks = crate::registry::decisions::Scenarios::fixture(
        &json!({"provider_semantics":report["provider_semantics"],"help_stages":[]}),
    )?;
    if let Some(ids) = selected {
        ensure!(
            ids.iter()
                .all(|id| checks.provider.iter().any(|c| &c.case == id)),
            "missing assessment"
        );
    }
    Ok(checks.qualification(selected))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn required_manual_or_missing_assessments_cannot_qualify_or_satisfy_dependencies() {
        let mut report = json!({"provider_semantics":[
            {"case":"one","required":true,"status":"passed"},
            {"case":"two","required":true,"status":"manual_review_required"},
            {"case":"skipped","required":false,"status":"not_executed"}]});
        assert_eq!(qualification(&report, None).unwrap(), (false, false));
        assert_eq!(
            qualification(&report, Some(&["one".into()])).unwrap(),
            (true, true)
        );
        report["provider_semantics"][1]["status"] = json!("failed");
        assert_eq!(qualification(&report, None).unwrap(), (true, false));
        report["provider_semantics"][1]["status"] = json!("passed");
        assert_eq!(qualification(&report, None).unwrap(), (true, true));
        assert!(qualification(&json!({}), None).is_err());
        assert!(qualification(&report, Some(&["missing".into()])).is_err());
    }
    fn body(value: Value) -> Value {
        json!({"result":{"content":[{"type":"text","text":value.to_string()}],"isError":false}})
    }
    #[test]
    fn outer_delivery_cannot_hide_nested_failure_or_certify_undeclared_semantics() {
        assert_eq!(
            evaluate(&body(json!({"data":{"isError":true}})), &[]).unwrap()["category"],
            "nested_is_error"
        );
        assert_eq!(
            evaluate(&body(json!({"error":"ordinary data"})), &[]).unwrap()["status"],
            "manual_review_required"
        );
        let checks = [Check::JsonEquals {
            pointer: "/error".into(),
            value: json!("ordinary data"),
        }];
        assert_eq!(
            evaluate(&body(json!({"error":"ordinary data"})), &checks).unwrap()["status"],
            "passed"
        );
    }
    #[test]
    fn mapped_image_metadata_participates_in_the_nested_error_scan() {
        let prefix = x402_treazury::output::IMAGE_METADATA_PREFIX;
        let text = format!("{prefix}{}", json!({"data":{"isError":true}}));
        let mut response = json!({"result":{"content":[{"type":"text","text":text}]}});
        let checks = [Check::TextContains {
            text: prefix.into(),
        }];
        assert_eq!(evaluate(&response, &checks).unwrap()["status"], "passed");
        response["result"]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"image"}));
        assert_eq!(
            evaluate(&response, &checks).unwrap()["category"],
            "nested_is_error"
        );
    }

    #[test]
    fn ambiguous_text_cannot_pass_via_a_structured_copy_or_text_assertion() {
        for text in [
            r#"{"isError":true,"is\u0045rror":false,"degraded":false}"#,
            r#"{"degraded":false,"amount":1.00000000000000001}"#,
            r#"{"degraded":false,"value":"\ud800"}"#,
        ] {
            let response = json!({"result":{"structuredContent":{"degraded":false},
                "content":[{"type":"text","text":text}]}});
            for check in [
                Check::JsonEquals {
                    pointer: "/degraded".into(),
                    value: json!(false),
                },
                Check::TextContains {
                    text: "degraded".into(),
                },
            ] {
                assert_eq!(
                    evaluate(&response, &[check]).unwrap(),
                    json!({"status":"invalid","category":"ambiguous_provider_json"})
                );
            }
        }
    }

    #[test]
    fn reviewed_pointers_and_text_checks_preserve_degraded_and_unsupported_outcomes() {
        let checks = [
            Check::JsonEquals {
                pointer: "/degraded".into(),
                value: json!(false),
            },
            Check::JsonExists {
                pointer: "/a~1b/~0".into(),
            },
        ];
        assert_eq!(
            evaluate(&body(json!({"degraded":false,"a/b":{"~":null}})), &checks).unwrap()["status"],
            "passed"
        );
        assert_eq!(
            evaluate(&body(json!({"degraded":true,"a/b":{"~":null}})), &checks).unwrap()["status"],
            "failed"
        );
        let text = json!({"result":{"content":[{"type":"text","text":"Usage: search"}]}});
        assert_eq!(
            evaluate(
                &text,
                &[Check::TextContains {
                    text: "Usage:".into()
                }]
            )
            .unwrap()["status"],
            "passed"
        );
        assert_eq!(
            evaluate(&text, &checks).unwrap()["status"],
            "manual_review_required"
        );
        let mut ambiguous = body(json!({"ok":true}));
        ambiguous["result"]["structuredContent"] = json!({"other":true});
        assert_eq!(
            evaluate(
                &ambiguous,
                &[Check::JsonExists {
                    pointer: "/ok".into()
                }]
            )
            .unwrap()["status"],
            "manual_review_required"
        );
    }
    #[test]
    fn malformed_and_oversized_checks_or_content_are_explicit_and_never_truncated() {
        assert!(
            validate(&[Check::JsonExists {
                pointer: "/bad~2".into()
            }])
            .is_err()
        );
        assert!(validate(&vec![Check::TextContains { text: "x".into() }; 33]).is_err());
        assert!(
            validate(&[Check::TextContains {
                text: "x".repeat(5000)
            }])
            .is_err()
        );
        let too_many = json!({"result":{"content":vec![json!({"type":"text","text":"{}"});1001]}});
        assert_eq!(
            evaluate(&too_many, &[]).unwrap()["category"],
            "content_block_limit_1000_exceeded"
        );
        let mut deep = Value::Null;
        for _ in 0..66 {
            deep = json!([deep]);
        }
        assert_eq!(
            evaluate(&body(deep), &[]).unwrap()["category"],
            "semantic_scan_limit_100000_nodes_64_levels_exceeded"
        );
        let mut plain = body(json!({"ok":true}));
        plain["result"]["isError"] = json!(true);
        assert_eq!(evaluate(&plain, &[]).unwrap()["category"], "mcp_is_error");
        for invalid in [
            json!(["text_contains", "ok"]),
            json!({"kind": "text_contains", "text": "ok", "extra": 1}),
            json!({"kind": "json_exists"}),
        ] {
            assert!(
                x402_treazury::qualification::records::decode::<Check>(&invalid).is_err(),
                "{invalid}"
            );
        }
        let toml_unknown = x402_treazury::config_io::parse_toml::<Check>(
            "kind = 'text_contains'\ntext = 'ok'\nextra = 'SECRET_VALUE'\n",
        )
        .unwrap_err()
        .to_string();
        assert!(toml_unknown.contains("TOML unknown field"), "{toml_unknown}");
        assert!(!toml_unknown.contains("SECRET_VALUE"));
        assert!(!toml_unknown.contains("JSON"));
        assert!(x402_treazury::config_io::parse_toml::<Check>("text = 'ok'\n").is_err());
    }
    include!("semantics_evaluation_tests.rs");
}
