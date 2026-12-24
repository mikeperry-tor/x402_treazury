use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn streamed_import_limits_partial_chunks_and_slow_download() {
    for mode in ["exact", "overflow", "interrupted", "slow"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/spec", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = crate::test_tls::acceptor().accept(socket).await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
                assert!(request.len() <= 8192);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nabcd\r\n").await.unwrap();
            match mode {
                "slow" => {
                    // Exceed the old total deadline with continuous progress.
                    for byte in b"efgh" {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        socket
                            .write_all(&[b'1', b'\r', b'\n', *byte, b'\r', b'\n'])
                            .await
                            .unwrap();
                    }
                    socket.write_all(b"0\r\n\r\n").await.unwrap();
                }
                "interrupted" => {
                    socket.write_all(b"4\r\ne").await.unwrap();
                }
                _ => {
                    socket.write_all(b"4\r\nefgh\r\n").await.unwrap();
                    if mode == "overflow" {
                        socket.write_all(b"1\r\ni\r\n").await.unwrap();
                    }
                    socket.write_all(b"0\r\n\r\n").await.unwrap();
                }
            }
        });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            import::fixture_fetch(&url, 8, Some(Duration::from_secs(1))),
        )
        .await
        .expect("fixture completes");
        if mode == "exact" || mode == "slow" {
            assert_eq!(result.unwrap().body.as_slice(), b"abcdefgh");
        } else {
            let error = result.unwrap_err();
            match mode {
                "overflow" => {
                    let limit = error
                        .downcast_ref::<crate::limits::DownloadLimit>()
                        .expect("typed download rejection");
                    assert_eq!((limit.setting, limit.limit), ("max_spec_bytes", 8));
                }
                "interrupted" => assert!(
                    error.downcast_ref::<reqwest::Error>().is_some(),
                    "{error:#}"
                ),
                _ => unreachable!(),
            }
        }
        server.abort();
    }
}

#[test]
fn public_spec_and_base_origins_are_independent() {
    let mut c: Candidate = serde_json::from_value(candidate("origins", "process")).unwrap();
    c.set_url("https://spec.example.com:8443/spec".into());
    let mut doc = spec();
    assert!(import::build(&c, &serde_json::to_vec(&doc).unwrap()).is_ok());
    let mut provider = crate::discovery::curated::AcceptedProvider::new(
        "fixture",
        crate::catalog::Config {
            spec: c.remote_spec().unwrap().into(),
            base_url: Some("https://other.example.com".into()),
            ..Default::default()
        },
    );
    let mut bundled = c.clone();
    bundled.source = import::CandidateSource::Bundled {
        provider: Box::new(provider.clone()),
    };
    assert!(import::build(&bundled, &serde_json::to_vec(&doc).unwrap()).is_ok());
    doc["servers"] = json!([{"url":"https://other.example.com"}]);
    assert!(import::build(&c, &serde_json::to_vec(&doc).unwrap()).is_ok());
    provider.settings.base_url = Some("https://127.0.0.1".into());
    c.source = import::CandidateSource::Bundled {
        provider: Box::new(provider),
    };
    assert!(import::build(&c, &serde_json::to_vec(&doc).unwrap()).is_err());
}

#[derive(Clone, Default)]
struct LimitLogs(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for LimitLogs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_limit_logs(run: impl FnOnce()) -> String {
    let logs = LimitLogs::default();
    let sink = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || sink.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    String::from_utf8(logs.0.lock().unwrap().clone()).unwrap()
}

#[test]
fn resource_limit_warns_only_when_exceeded() {
    let logs = capture_limit_logs(|| {
        crate::limits::check(511, 512, "fixture_limit", "fixture_setting").unwrap();
        crate::limits::check(512, 512, "fixture_limit", "fixture_setting").unwrap();
    });
    assert!(logs.is_empty(), "{logs}");
    let logs = capture_limit_logs(|| {
        let error = crate::limits::check(513, 512, "fixture_limit", "fixture_setting").unwrap_err();
        assert!(error.to_string().starts_with("fixture_limit"));
        assert!(error.to_string().contains("512"));
        assert!(error.to_string().contains("fixture_setting"));
    });
    for expected in ["WARN", "fixture_limit", "fixture_setting", "512", "513"] {
        assert!(logs.contains(expected), "missing {expected}: {logs}");
    }
}

#[test]
fn generated_tool_names_accept_512_bytes_and_warn_above_boundary() {
    let c: Candidate = serde_json::from_value(candidate("name", "process")).unwrap();
    // The source name is separated from the operation by two underscores.
    let prefix_len = "dyn_name__".len();
    for length in [512, 513] {
        let path = format!("/{}", "x".repeat(length - prefix_len));
        let mut doc = spec();
        doc["paths"] = json!({(path):{"get":{}}});
        let logs = capture_limit_logs(|| {
            let result = import::build(&c, &serde_json::to_vec(&doc).unwrap());
            if length == 512 {
                assert_eq!(result.unwrap().tools[0].name.len(), 512);
            } else {
                assert!(
                    result
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("tool_name_too_long")
                );
            }
        });
        if length == 512 {
            assert!(logs.is_empty(), "{logs}");
        } else {
            for expected in ["WARN", "tool_name_too_long", "512", "513"] {
                assert!(logs.contains(expected), "missing {expected}: {logs}");
            }
            assert!(
                !logs.contains(&"x".repeat(64)),
                "private name in logs: {logs}"
            );
            assert!(
                !logs.contains("api.example.com"),
                "private URL in logs: {logs}"
            );
        }
    }
}

#[test]
fn generated_schema_limit_warns_without_logging_document_content() {
    let c: Candidate = serde_json::from_value(candidate("schema", "process")).unwrap();
    let mut doc = spec();
    doc["paths"]["/read"]["get"]["parameters"][0]["schema"]["description"] =
        json!("PRIVATE_DOCUMENT_CONTENT".repeat(12_000));
    let logs = capture_limit_logs(|| {
        let result = import::build(&c, &serde_json::to_vec(&doc).unwrap());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("schema_size_limit")
        );
    });
    assert!(logs.contains("WARN"), "{logs}");
    assert!(logs.contains("schema_size_limit"), "{logs}");
    assert!(logs.contains("262144"), "{logs}");
    assert!(!logs.contains("PRIVATE_DOCUMENT_CONTENT"), "{logs}");
}

#[test]
fn operation_count_limit_warns_even_when_selection_excludes_operations() {
    let mut c: Candidate = serde_json::from_value(candidate("operations", "process")).unwrap();
    c.selection_mut().include = vec!["/read".into()];
    let mut doc = spec();
    for index in 0..10_000 {
        doc["paths"][format!("/excluded-{index}")] = json!({"get":{}});
    }
    let logs = capture_limit_logs(|| {
        let result = import::build(&c, &serde_json::to_vec(&doc).unwrap());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("operation_count_limit")
        );
    });
    assert!(logs.contains("WARN"), "{logs}");
    assert!(logs.contains("operation_count_limit"), "{logs}");
    assert!(logs.contains("10000"), "{logs}");
}

#[tokio::test]
async fn oversized_management_request_warns_without_logging_arguments() {
    use tracing::instrument::WithSubscriber;
    let m = manager(None).await;
    let logs = LimitLogs::default();
    let sink = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || sink.clone())
        .finish();
    let result = m
        .invoke(
            "writer",
            "x402_treazury_providers_add_remote",
            json!({
                "spec_url":"https://api.example.com/openapi.json",
                "name":"PRIVATE_ARGUMENT".repeat(5_000)
            }),
        )
        .with_subscriber(subscriber)
        .await;
    assert!(
        result
            .err()
            .unwrap()
            .to_string()
            .contains("management_request_too_large")
    );
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("WARN"), "{logs}");
    assert!(logs.contains("management_request_too_large"), "{logs}");
    assert!(!logs.contains("PRIVATE_ARGUMENT"), "{logs}");
    assert!(!logs.contains("api.example.com"), "{logs}");
    assert!(m.inner.lock().unwrap().state.records.is_empty());
}

#[test]
fn import_policy_rejections_warn_without_private_content() {
    if crate::test_log_capture::run_in_child(
        "discovery::tests::import_limits::import_policy_rejections_warn_without_private_content",
    ) {
        return;
    }
    let c: Candidate = serde_json::from_value(candidate("policy", "process")).unwrap();
    let mut cases = vec![(
        b"PRIVATE_INVALID_JSON".to_vec(),
        "invalid OpenAPI JSON",
        "invalid OpenAPI JSON",
    )];
    for (target, field, value, reason, cause) in [
        (
            "components",
            "$ref",
            json!("https://private.example/PRIVATE_REFERENCE"),
            "external_reference_unsupported",
            "Source specification rejected because a reference is not a local JSON pointer",
        ),
        (
            "components",
            "$ref",
            json!("#/PRIVATE_MISSING"),
            "unresolved_reference",
            "Source specification rejected because a local reference has no target",
        ),
        (
            "components",
            "$ref",
            json!("#/components"),
            "cyclic_reference_unsupported",
            "Source specification rejected because its references contain a cycle",
        ),
        (
            "path",
            "servers",
            json!([{ "url": "https://private.example/PRIVATE_SERVER" }]),
            "per-path servers unsupported",
            "per-path servers unsupported",
        ),
        (
            "operation",
            "servers",
            json!([{ "url": "https://private.example/PRIVATE_SERVER" }]),
            "per-operation servers unsupported",
            "per-operation servers unsupported",
        ),
    ] {
        let mut doc = spec();
        match target {
            "components" => doc["components"] = json!({field: value}),
            "path" => doc["paths"]["/read"][field] = value,
            _ => doc["paths"]["/read"]["get"][field] = value,
        }
        cases.push((serde_json::to_vec(&doc).unwrap(), reason, cause));
    }
    for (bytes, reason, cause) in cases {
        let logs = capture_limit_logs(|| {
            let error = import::build(&c, &bytes).unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            assert!(format!("{error:#}").contains(cause), "{error:#}");
        });
        assert!(logs.contains("WARN") && logs.contains(reason), "{logs}");
        assert!(
            !logs.contains("PRIVATE_") && !logs.contains("private.example"),
            "{logs}"
        );
    }
    let logs = capture_limit_logs(|| {
        assert!(import::endpoint("https://127.0.0.1/PRIVATE_DESTINATION").is_err());
    });
    assert!(
        logs.contains("WARN") && logs.contains("public_destination_rejected"),
        "{logs}"
    );
    assert!(
        !logs.contains("PRIVATE_") && !logs.contains("127.0.0.1"),
        "{logs}"
    );
}

async fn capture_future_logs<T>(future: impl std::future::Future<Output = T>) -> (T, String) {
    use tracing::instrument::WithSubscriber;
    let logs = LimitLogs::default();
    let sink = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || sink.clone())
        .finish();
    let result = future.with_subscriber(subscriber).await;
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    (result, text)
}

#[tokio::test]
async fn saturated_mutation_capacity_warns_before_publication() {
    let m = manager(None).await;
    seed(&m).await;
    let _held = m.mutations.clone().try_acquire_many_owned(16).unwrap();
    let (result, logs) = capture_future_logs(m.invoke(
        "writer",
        "x402_treazury_providers_add_remote",
        json!({"spec_url":"https://api.example.com/openapi.json"}),
    ))
    .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("mutation_queue_full")
    );
    assert!(
        logs.contains("WARN") && logs.contains("mutation_queue_full"),
        "{logs}"
    );
    assert!(m.inner.lock().unwrap().state.records.is_empty());
    assert!(m.catalog.read().views.values().all(Vec::is_empty));
}

#[tokio::test]
async fn import_redirect_and_read_timeout_warn_without_response_prose() {
    if crate::test_log_capture::run_in_child(
        "discovery::tests::import_limits::import_redirect_and_read_timeout_warn_without_response_prose",
    ) {
        return;
    }
    for stall in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/PRIVATE_SPEC", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = crate::test_tls::acceptor().accept(socket).await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            if stall {
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nx")
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_secs(10)).await;
            } else {
                socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: https://private.example/PRIVATE_REDIRECT\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            }
        });
        let (result, logs) = capture_future_logs(import::fixture_fetch(
            &url,
            crate::limits::SPEC_BYTES,
            Some(Duration::from_secs(1)),
        ))
        .await;
        let error = result.unwrap_err();
        if stall {
            assert!(
                error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout),
                "{error:#}"
            );
        } else {
            assert_eq!(
                crate::discovery_relay::document::SharedFailure::capture(&error, "fixture")
                    .status(),
                Some(302)
            );
        }
        assert!(logs.contains("WARN"), "{logs}");
        assert!(
            logs.contains(if stall {
                "transport_reason=\"read_inactivity\""
            } else {
                "redirect received; origin requests do not follow redirects"
            }),
            "{logs}"
        );
        for expected in [
            "document_id=",
            "request_kind=Document",
            "route=Direct",
            "attempt=1",
            "max_attempts=1",
            "relay_fallback_eligible=",
        ] {
            assert!(logs.contains(expected), "missing {expected}: {logs}");
        }
        if !stall {
            assert!(logs.contains("http_status=302"), "{logs}");
        }
        assert!(
            !logs.contains("PRIVATE_") && !logs.contains("private.example"),
            "{logs}"
        );
        task.abort();
    }
}

#[tokio::test]
async fn reserved_source_delimiter_warns_for_add_inspection_and_restore() {
    if crate::test_log_capture::run_in_child(
        "discovery::tests::import_limits::reserved_source_delimiter_warns_for_add_inspection_and_restore",
    ) {
        return;
    }
    let m = manager(None).await;
    let (result, logs) = capture_future_logs(m.invoke(
        "writer",
        "x402_treazury_providers_add_remote",
        json!({"spec_url":"https://private.example.com/openapi.json","name":"PRIVATE__LABEL"}),
    ))
    .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("source_name_contains_reserved_double_underscore")
    );
    assert!(m.fetches.lock().unwrap().is_empty());
    assert!(
        logs.contains("WARN") && logs.contains("source_name_contains_reserved_double_underscore"),
        "{logs}"
    );
    assert!(
        !logs.contains("PRIVATE") && !logs.contains("private.example"),
        "{logs}"
    );
    let c: Candidate = serde_json::from_value(candidate("PRIVATE__LABEL", "process")).unwrap();
    let logs = capture_limit_logs(|| {
        assert!(import::build(&c, &serde_json::to_vec(&spec()).unwrap()).is_err());
    });
    assert!(
        logs.contains("WARN") && logs.contains("source_name_contains_reserved_double_underscore"),
        "{logs}"
    );
    let added = add(&m, "valid").await;
    let id = registered_id(&m, &added);
    m.inner
        .lock()
        .unwrap()
        .state
        .records
        .get_mut(&id)
        .unwrap()
        .candidate
        .name = "PRIVATE__LABEL".into();
    let logs = capture_limit_logs(|| m.restore().unwrap());
    assert!(
        logs.contains("WARN") && logs.contains("source_name_contains_reserved_double_underscore"),
        "{logs}"
    );
    assert!(!logs.contains("PRIVATE"), "{logs}");
    assert!(m.catalog.read().views["writer"].is_empty());
}
#[tokio::test]
async fn advertised_inventory_warning_is_above_500_and_observational() {
    use rmcp::{ServerHandler, model::PaginatedRequestParams, service::RequestContext};
    use tracing::instrument::WithSubscriber;
    let m = manager(None).await;
    add(&m, "accepted").await;
    let template = m.catalog.read().views["writer"][0].clone();
    for (owner, on_demand, api_count, expected_warnings) in [
        ("hidden", false, 500, 0),
        ("hidden", false, 501, 5),
        ("writer", false, 492, 0),
        ("writer", false, 493, 5),
        ("writer", true, 513, 0),
    ] {
        let mut snapshot = (*m.catalog.read()).clone();
        snapshot.generation += 1;
        snapshot.views.insert(
            owner.into(),
            (0..api_count)
                .map(|index| {
                    let mut bound = template.clone();
                    bound.tool.name = format!("fixture_{index}");
                    bound.tool.description = "PRIVATE_DESCRIPTION https://private.invalid".into();
                    if index % 2 == 0 {
                        bound.source = None;
                    }
                    bound
                })
                .collect(),
        );
        m.catalog.publish(snapshot);
        let mut endpoint = server(&m, owner);
        endpoint.discover_on_demand = on_demand;
        // A peer supplies the request context; listing itself is exercised directly,
        // with no client transport, wallet lookup or provider work.
        let (transport, _client) = tokio::io::duplex(1024);
        let running = rmcp::service::serve_directly(endpoint.clone(), transport, None);
        let list = |cursor: Option<String>| {
            endpoint.list_tools(
                cursor.map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor))),
                RequestContext::new(rmcp::model::RequestId::Number(1), running.peer().clone()),
            )
        };
        let logs = LimitLogs::default();
        let sink = logs.clone();
        let subscriber = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || sink.clone())
                .finish(),
        );
        let first = list(None)
            .with_subscriber(subscriber.clone())
            .await
            .unwrap();
        let count = if on_demand {
            8
        } else {
            api_count + if owner == "writer" { 8 } else { 0 }
        };
        assert_eq!(first.tools.len(), count);
        assert!(first.next_cursor.is_none());
        let after_first = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            after_first.matches("registered tools advertised").count(),
            usize::from(expected_warnings > 0)
        );
        for cursor in ["old:0", "old:25", "invalid"] {
            let result = list(Some(cursor.into()))
                .with_subscriber(subscriber.clone())
                .await
                .unwrap();
            assert_eq!(result.tools, first.tools);
            assert!(result.next_cursor.is_none());
        }
        list(None).with_subscriber(subscriber).await.unwrap();
        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            logs.matches("registered tools advertised").count(),
            expected_warnings
        );
        if expected_warnings > 0 {
            for expected in [
                "WARN",
                &format!("Endpoint '{owner}' currently has {count} registered tools advertised"),
                &format!("advertised_tools={count}"),
                "discover_on_demand = true",
            ] {
                assert!(logs.contains(expected), "{logs}");
            }
        }
        assert!(!logs.contains("PRIVATE_DESCRIPTION"));
        assert!(!logs.contains("private.invalid"));
        assert_eq!(m.catalog.read().views[owner].len(), api_count);
        running.cancel().await.unwrap();
    }
    assert_eq!(m.inner.lock().unwrap().state.records.len(), 1);
}
