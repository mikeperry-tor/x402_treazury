//! Only fixed, authored explanations and numeric HTTP status may enter logs.
use super::LoadStage;

pub(crate) fn tool_pattern_label(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'*' | b'?')))
    .then_some(value)
}

pub(crate) fn tool_label(value: &str) -> &str {
    tool_pattern_label(value).unwrap_or("[redacted]")
}

pub(crate) fn conflict_labels(names: &[String]) -> Vec<&str> {
    names.iter().map(|name| tool_label(name)).collect()
}

pub(super) fn path_label(path: &str) -> &str {
    if path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains(['?', '#', ':', '@', '\\'])
        && !path.chars().any(char::is_control)
    {
        path
    } else {
        "[redacted]"
    }
}

pub(crate) fn method_label(method: &str) -> &str {
    match method {
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS" | "TRACE" | "CONNECT" => {
            method
        }
        _ => "[redacted]",
    }
}

pub(super) fn report_omissions(issues: &[super::OperationIssue]) {
    if issues.is_empty() {
        return;
    }
    let mut reasons = std::collections::BTreeMap::new();
    for issue in issues {
        *reasons.entry(issue.reason.explanation()).or_insert(0usize) += 1;
    }
    tracing::warn!(
        category = "catalog_operations_omitted",
        omitted_operations = issues.len(),
        reasons = ?reasons,
        "Selected API operations could not be represented; their tools are unavailable; inspect catalog omissions and document explicit operation exclusions for expected incompatibilities"
    );
}

pub(super) fn report_build_failure(error: &anyhow::Error) {
    let failure = Failure::from_error(error, "generation");
    tracing::warn!(
        category = "catalog_construction_failed",
        failure_stage = failure.stage,
        reason = failure.reason,
        "Catalog construction failed; its selected API tools are unavailable"
    );
}

#[derive(Debug)]
pub(crate) struct Problem(pub &'static str);
impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Problem {}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Failure {
    pub stage: &'static str,
    pub reason: &'static str,
    pub http_status: Option<u16>,
    retained_code: Option<&'static str>,
}
impl Failure {
    /// Stable codes for machine consumers; authored prose remains display-only.
    pub fn code(&self) -> &'static str {
        if let Some(code) = self.retained_code {
            return code;
        }
        if self
            .reason
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'_')
        {
            return self.reason;
        }
        match self.reason {
            "The catalog exceeds the configured download size limit; no partial catalog was accepted" => {
                "download_limit"
            }
            "Selected API operations have unsupported input contracts; complete inspection requires resolving or explicitly excluding the reported operations" => {
                "unsupported_operations"
            }
            "The server returned only part of the catalog; a complete document is required" => {
                "incomplete_document"
            }
            "The connection to the catalog server timed out" => "connection_timeout",
            "The catalog server stopped sending data before the response was complete" => {
                "response_inactivity"
            }
            "Could not connect to the catalog server or configured proxy" => "connection_failed",
            "The catalog HTTP request failed before a complete response was received" => {
                "request_failed"
            }
            _ if self.http_status.is_some() => "http_status",
            _ => match self.stage {
                "local_read" => "local_read_failed",
                "parse" => "invalid_json",
                "configuration" => "configuration_failed",
                "generation" => "generation_failed",
                "selection" => "selection_failed",
                "publication" => "publication_failed",
                "body" => "body_failed",
                _ => "acquisition_failed",
            },
        }
    }
    pub fn from_error(error: &anyhow::Error, fallback_stage: &'static str) -> Self {
        let stage = error
            .downcast_ref::<LoadStage>()
            .map(|stage| stage.label())
            .unwrap_or(fallback_stage);
        let captured =
            crate::discovery_relay::document::SharedFailure::capture(error, "catalog_unavailable");
        let exchange = captured.exchange;
        let relay = exchange
            .relay()
            .or_else(|| crate::discovery_relay::RelayFailure::retained(error));
        let http_status = captured.status();
        let mut transport_code = None;
        let reason = if let Some(problem) = error.downcast_ref::<Problem>() {
            problem.0
        } else if let Some(configuration) = error.downcast_ref::<super::ToolConfigurationError>() {
            configuration.reason
        } else if exchange.limit().is_some() {
            "The catalog exceeds the configured download size limit; no partial catalog was accepted"
        } else if error.is::<super::IncompleteCatalog>() {
            "Selected API operations have unsupported input contracts; complete inspection requires resolving or explicitly excluding the reported operations"
        } else if exchange.incomplete().is_some() {
            "The server returned only part of the catalog; a complete document is required"
        } else if let Some(relay) = relay {
            relay.explanation()
        } else if captured.rejection_status().is_some() {
            "The catalog server returned an unsuccessful HTTP status"
        } else if let Some(transport) = captured.transport() {
            match transport {
                "tls_failure" => {
                    transport_code = Some("tls_failure");
                    "Could not establish a secure connection to the catalog server"
                }
                "connection_timeout" => "The connection to the catalog server timed out",
                "read_inactivity" => {
                    "The catalog server stopped sending data before the response was complete"
                }
                "connection" => "Could not connect to the catalog server or configured proxy",
                _ => "The catalog HTTP request failed before a complete response was received",
            }
        } else {
            match stage {
                "local_read" => {
                    "Could not read the catalog file; check that it exists and is readable"
                }
                "parse" => "The catalog document is not valid JSON",
                "configuration" => {
                    "Could not prepare the catalog configuration; check provider settings and the API base URL"
                }
                "generation" => {
                    "Could not create tools from the catalog; check its API schemas and provider filters"
                }
                "selection" => {
                    "The catalog could not be used by the configured listeners; check tool selectors, reserved names and cover settings"
                }
                "publication" => {
                    "Could not publish the catalog tools; the previous tool inventory is still available to ready endpoints"
                }
                "body" => "Could not read the complete catalog response",
                _ => "Could not obtain the catalog document; check network and discovery settings",
            }
        };
        Self {
            stage,
            reason,
            http_status,
            retained_code: transport_code.or_else(|| {
                relay.map(|relay| relay.kind()).or_else(|| {
                    exchange
                        .incomplete()
                        .is_some()
                        .then_some("incomplete_document")
                })
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_builds_warn_for_unexpected_loss_without_private_catalog_data_or_duplicate_events() {
        if crate::test_log_capture::run_in_child(
            "catalog::diagnostics::tests::public_builds_warn_for_unexpected_loss_without_private_catalog_data_or_duplicate_events",
        ) {
            return;
        }
        use super::super::{Config, build_catalog, build_tools};
        use serde_json::json;
        let document = json!({"paths":{
            "/healthy":{"get":{}},
            "/private-path-token":{"post":{"description":"private prose", "parameters":[
                {"in":"cookie", "name":"private-cookie", "schema":{"type":"string"}}
            ]}}
        }});
        let capture = |call: &mut dyn FnMut()| {
            let log = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .with_writer(log.reopen().unwrap())
                .finish();
            tracing::subscriber::with_default(subscriber, call);
            let text = std::fs::read_to_string(log.path()).unwrap();
            for private in ["private", "https://"] {
                assert!(!text.contains(private), "{text}");
            }
            text
        };
        for strict in [false, true] {
            let text = capture(&mut || {
                if strict {
                    assert!(build_tools(&Config::default(), &document, "private-prefix").is_err());
                } else {
                    let built =
                        build_catalog(&Config::default(), &document, "private-prefix").unwrap();
                    assert_eq!(built.tools.len(), 1);
                    assert_eq!(built.issues.len(), 1);
                    assert!(built.complete().is_err());
                }
            });
            assert_eq!(text.lines().count(), 1, "{text}");
            assert!(
                text.contains("WARN") && text.contains("catalog_operations_omitted"),
                "{text}"
            );
            assert!(
                text.contains("omitted_operations=1")
                    && text.contains("Cookie parameters are not supported"),
                "{text}"
            );
        }
        let expected = Config {
            exclude_operations: vec!["POST /private-path-token".into()],
            ..Default::default()
        };
        assert!(
            capture(&mut || {
                assert_eq!(build_tools(&expected, &document, "test").unwrap().len(), 1);
            })
            .is_empty()
        );

        let twins = json!({"paths":{"/twins":{
            "get":{"parameters":[{"in":"cookie", "name":"private-cookie"}]}, "post":{}
        }}});
        assert!(
            capture(&mut || {
                build_tools(&Config::default(), &twins, "test").unwrap();
            })
            .is_empty()
        );

        let all_unsupported =
            json!({"paths":{"/private-path-token":document["paths"]["/private-path-token"]}});
        let text = capture(&mut || {
            assert!(
                build_catalog(&Config::default(), &all_unsupported, "test")
                    .unwrap()
                    .tools
                    .is_empty()
            );
        });
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("catalog_operations_omitted"), "{text}");

        let text = capture(&mut || {
            assert!(build_catalog(&Config::default(), &json!({}), "test").is_err());
        });
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("catalog_construction_failed"), "{text}");

        let mut deep = serde_json::Value::Null;
        for _ in 0..65 {
            deep = json!([deep]);
        }
        let text = capture(&mut || {
            assert!(build_catalog(&Config::default(), &deep, "test").is_err());
        });
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(
            text.contains("document_complexity_limit")
                && !text.contains("catalog_construction_failed"),
            "{text}"
        );
    }

    #[test]
    fn relay_failures_preserve_safe_code_and_status_without_generation_mislabeling() {
        let error = anyhow::Error::new(crate::discovery_relay::RelayFailure::http_status(502));
        let failure = Failure::from_error(&error, "acquisition");
        assert_eq!(failure.stage, "acquisition");
        assert_eq!(failure.code(), "http_status");
        assert_eq!(failure.http_status, Some(502));
        assert_eq!(
            failure.reason,
            "The server returned an unsuccessful HTTP status"
        );
    }

    #[test]
    fn reasons_are_fixed_and_never_include_untrusted_error_text() {
        for (stage, expected) in [
            (LoadStage::LocalRead, "Could not read the catalog file"),
            (LoadStage::Parse, "not valid JSON"),
            (LoadStage::Configuration, "provider settings"),
            (LoadStage::Generation, "API schemas"),
            (LoadStage::Selection, "configured listeners"),
            (LoadStage::Publication, "previous tool inventory"),
        ] {
            let error = anyhow::anyhow!("secret URL https://user:password@example.com/token")
                .context(stage);
            let failure = Failure::from_error(&error, "fetch_parse");
            assert_eq!(failure.stage, stage.label());
            assert!(failure.reason.contains(expected), "{}", failure.reason);
            assert!(!failure.reason.contains("password"));
        }
        let error = anyhow::anyhow!("private schema prose")
            .context(Problem("The catalog contains an invalid HTTP header name"))
            .context(LoadStage::Generation);
        assert_eq!(
            Failure::from_error(&error, "fetch_parse").reason,
            "The catalog contains an invalid HTTP header name"
        );
    }

    #[test]
    fn detailed_provider_errors_and_safe_log_reasons_remain_separate() {
        use super::super::{Config, ToolConfigurationError, build_tools};
        let document = serde_json::json!({"paths":{"/read":{"get":{}}}});
        for (config, detailed, safe) in [
            (
                Config {
                    include_tools: vec!["private_selector".into()],
                    ..Default::default()
                },
                "unknown provider tool selector private_selector",
                "Provider tool-name filters",
            ),
            (
                Config {
                    include: vec!["/private_path".into()],
                    ..Default::default()
                },
                "no operations matched",
                "Provider path, method or tag filters",
            ),
        ] {
            let error = build_tools(&config, &document, "fixture").unwrap_err();
            assert!(error.to_string().contains(detailed));
            let error = error.context(LoadStage::Generation);
            assert!(error.is::<ToolConfigurationError>());
            let failure = Failure::from_error(&error, "fetch_parse");
            assert_eq!(failure.stage, "generation");
            assert!(failure.reason.contains(safe));
            assert!(
                !failure.reason.contains("private_selector")
                    && !failure.reason.contains("private_path")
            );
        }
    }

    #[tokio::test]
    async fn invalid_cache_revalidation_explains_why_no_catalog_was_accepted() {
        use crate::http_cache::{Entry, Metadata};
        use reqwest::header::{CACHE_CONTROL, ETAG, HeaderMap};
        let headers = HeaderMap::from_iter([
            (CACHE_CONTROL, "max-age=600".parse().unwrap()),
            (ETAG, "\"original\"".parse().unwrap()),
        ]);
        let entry = Entry {
            hints: None,
            metadata: Metadata::from_headers(&headers, std::time::Duration::ZERO, None).unwrap(),
            data: b"{}".to_vec(),
        };
        let changed = HeaderMap::from_iter([(ETAG, "\"private-upstream-tag\"".parse().unwrap())]);
        for (cached, expected) in [
            (None, "there is no cached document"),
            (Some(&entry), "does not match the cached document"),
        ] {
            let error =
                super::super::revalidate_cached_catalog(&changed, cached, None, 0).unwrap_err();
            let failure = Failure::from_error(&error, "fetch_parse");
            assert_eq!(failure.stage, "headers");
            assert!(failure.reason.contains(expected));
            assert!(!failure.reason.contains("private-upstream-tag"));
        }
    }
}

#[cfg(test)]
mod incomplete_contract_tests {
    #[test]
    fn operation_and_http_completeness_have_distinct_safe_reasons() {
        use super::Failure;
        let operation = anyhow::Error::new(crate::catalog::IncompleteCatalog(vec![
            crate::catalog::OperationIssue {
                method: "POST".into(),
                path: "/private_path".into(),
                reason: crate::catalog::Unsupported::CookieParameter,
            },
        ]));
        let failure = Failure::from_error(&operation, "generation");
        assert!(failure.reason.contains("unsupported input contracts"));
        assert!(!failure.reason.contains("private_path"));
        let partial = anyhow::Error::new(crate::payment::IncompleteResponse::Catalog(206));
        let diagnostic = Failure::from_error(&partial, "body");
        assert_eq!(diagnostic.http_status, Some(206));
        assert_eq!(diagnostic.code(), "incomplete_document");
        assert!(
            Failure::from_error(&partial, "body")
                .reason
                .contains("server returned only part")
        );
    }
}
