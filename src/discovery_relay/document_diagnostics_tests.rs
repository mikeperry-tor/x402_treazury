use super::*;

#[test]
fn relay_http_status_keeps_specific_categories_through_shared_failure_caching() {
    for (status, kind) in [
        (StatusCode::FORBIDDEN, "access denied"),
        (StatusCode::NOT_FOUND, "not found"),
        (StatusCode::TOO_MANY_REQUESTS, "rate limited"),
        (StatusCode::SERVICE_UNAVAILABLE, "provider unavailable"),
    ] {
        let error = crate::payment::error::ExchangeError::api(
            anyhow::Error::new(super::super::RelayFailure::http_status(status.as_u16()))
                .context(crate::payment::ResponseFacts::provider(status)),
            false,
            false,
        );
        let expected = format!("Provider API HTTP {status}: {kind}.");
        assert_eq!(crate::payment::present_api_error(&error).unwrap(), expected);
        let shared = SharedFailure::capture(&error, "cached relay unavailable");
        assert_eq!(shared.status(), Some(status.as_u16()));
        assert_eq!(
            crate::payment::present_api_error(&shared.error()).unwrap(),
            expected
        );
    }
}

#[test]
fn relay_failure_retains_provider_status_across_typed_causes() {
    use crate::{discovery_relay::RelayFailure, rotation::error::AdmissionError};
    let partial = anyhow::Error::new(crate::payment::IncompleteResponse::Relay).context(
        crate::payment::ResponseFacts::provider(StatusCode::PARTIAL_CONTENT),
    );
    let safe = RelayFailure::from_error(&partial);
    assert_eq!(safe.kind(), "partial_response");
    assert_eq!(safe.status(), Some(206));

    let limited = anyhow::Error::new(crate::limits::DownloadLimit {
        kind: "payment challenge body",
        setting: "max_response_bytes",
        limit: 8,
    })
    .context(crate::payment::ResponseFacts::provider(
        StatusCode::PAYMENT_REQUIRED,
    ));
    let safe = RelayFailure::from_error(&limited);
    assert_eq!(safe.kind(), "download_limit");
    assert_eq!(safe.status(), Some(402));

    let capped = anyhow::Error::new(AdmissionError::PriceLimit("PRIVATE")).context(
        crate::payment::ResponseFacts::provider(StatusCode::PAYMENT_REQUIRED),
    );
    let safe = RelayFailure::from_error(&capped);
    assert_eq!(safe.kind(), "price_limit");
    assert_eq!(safe.status(), Some(402));

    let unknown = anyhow::Error::new(AdmissionError::OutcomeUnknown("PRIVATE"));
    let safe = RelayFailure::from_error(&unknown);
    assert_eq!(safe.kind(), "payment_outcome_unknown");
    assert_eq!(safe.status(), None);

    let fallback = anyhow::anyhow!("PRIVATE").context(crate::payment::ResponseFacts::provider(
        StatusCode::PAYMENT_REQUIRED,
    ));
    let safe = RelayFailure::from_error(&fallback);
    assert_eq!(safe.kind(), "payment_or_response");
    assert_eq!(safe.status(), Some(402));
}

#[test]
fn relay_admission_reasons_survive_presentation_and_shared_failure_caching() {
    use crate::{discovery_relay::RelayFailure, rotation::error::AdmissionError};
    for (admission, status, possible) in [
        (
            AdmissionError::PriceLimit("PRIVATE payment cap"),
            Some(StatusCode::PAYMENT_REQUIRED),
            false,
        ),
        (
            AdmissionError::WalletNotReady("PRIVATE wallet identity"),
            None,
            false,
        ),
        (
            AdmissionError::OutcomeUnknown("PRIVATE transport context"),
            None,
            true,
        ),
    ] {
        let original = anyhow::Error::new(admission).context("PRIVATE upstream prose");
        let safe = RelayFailure::from_error(&original);
        let mut failure = TargetFailure::from_cause(safe.cause(), safe.status(), false);
        failure.exchange.response = status.map(crate::payment::ResponseFacts::provider);
        let error = failure.error(possible);
        let expected = crate::payment::present_api_error(&error).unwrap();
        assert!(!expected.contains("PRIVATE"));
        assert_ne!(expected, "Response unavailable.");
        assert_eq!(expected.contains(crate::payment::RETRY_GUIDANCE), possible);
        if let Some(status) = status {
            assert!(expected.starts_with(&format!("Provider API HTTP {status}:")));
        }
        let shared = SharedFailure::capture(&error, "cached help unavailable");
        assert_eq!(shared.status(), status.map(|status| status.as_u16()));
        assert_eq!(shared.possible_payment(), possible);
        let cached = shared.error();
        assert_eq!(
            crate::payment::present_api_error(&cached).unwrap(),
            expected
        );
        assert!(!format!("{cached:#}").contains("PRIVATE"));
        // A second cache boundary retains the already-redacted RelayFailure too.
        let shared_again = SharedFailure::capture(&cached, "shared acquisition unavailable");
        assert_eq!(
            crate::payment::present_api_error(&shared_again.error()).unwrap(),
            expected
        );
    }
}

fn capture(kind: RequestKind, failure: &Failure, level: tracing::Level) -> String {
    let logs = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(level)
        .with_writer(logs.reopen().unwrap())
        .finish();
    let mut options = Options::new(
        "https://PRIVATE_HOST/PRIVATE_PATH?token=PRIVATE_TOKEN",
        IsolationId::bootstrap(),
        1024,
        "max_help_bytes",
    );
    options.kind = kind;
    tracing::subscriber::with_default(subscriber, || {
        log_origin_failure(&options, failure, (1, 3));
    });
    std::fs::read_to_string(logs.path()).unwrap()
}

#[test]
fn speculative_failures_are_debug_and_hidden_at_info() {
    if crate::test_log_capture::run_in_child(
        "discovery_relay::document::diagnostics_tests::speculative_failures_are_debug_and_hidden_at_info",
    ) {
        return;
    }
    let failure = Failure::status(
        anyhow::anyhow!("PRIVATE_UPSTREAM_PROSE"),
        StatusCode::NOT_FOUND,
        &HeaderMap::new(),
    );
    for kind in [
        RequestKind::OpenApiProbe,
        RequestKind::DirectoryProbe,
        RequestKind::DocumentationProbe,
    ] {
        assert!(capture(kind, &failure, tracing::Level::INFO).is_empty());
        let logs = capture(kind, &failure, tracing::Level::DEBUG);
        assert!(
            logs.contains("DEBUG") && logs.contains("http_status=404"),
            "{logs}"
        );
        assert!(
            !logs.contains("WARN") && !logs.contains("PRIVATE_"),
            "{logs}"
        );
    }
    let logs = capture(RequestKind::Document, &failure, tracing::Level::INFO);
    assert!(
        logs.contains("INFO") && logs.contains("document does not exist"),
        "{logs}"
    );
    assert!(!logs.contains("PRIVATE_"), "{logs}");
}

#[test]
fn partial_document_reason_is_independent_of_http_status() {
    if crate::test_log_capture::run_in_child(
        "discovery_relay::document::diagnostics_tests::partial_document_reason_is_independent_of_http_status",
    ) {
        return;
    }
    for status in [200, 206] {
        let failure = Failure::validation(IncompleteResponse::Document(status).into());
        let logs = capture(RequestKind::Document, &failure, tracing::Level::INFO);
        assert!(logs.contains(&format!("http_status={status}")), "{logs}");
        assert!(
            logs.contains("partial response rejected; a complete document is required"),
            "{logs}"
        );
        assert!(logs.contains("relay_fallback_eligible=false"), "{logs}");
        assert!(!logs.contains("unsuccessful HTTP status"), "{logs}");
    }
}

#[test]
fn byte_limit_rejection_retains_safe_fields_at_the_callers_severity() {
    if crate::test_log_capture::run_in_child(
        "discovery_relay::document::diagnostics_tests::byte_limit_rejection_retains_safe_fields_at_the_callers_severity",
    ) {
        return;
    }
    let failure = Failure::body(
        crate::limits::DownloadLimit {
            kind: "document",
            setting: "max_help_bytes",
            limit: 7,
        }
        .into(),
    );
    for kind in [RequestKind::Document, RequestKind::DocumentationProbe] {
        let logs = capture(kind, &failure, tracing::Level::DEBUG);
        for expected in [
            "document exceeds the download limit",
            "limit_bytes=7",
            "setting=\"max_help_bytes\"",
            "relay_fallback_eligible=false",
        ] {
            assert!(logs.contains(expected), "{logs}");
        }
        assert!(!logs.contains("WARN"), "{logs}");
        assert_eq!(
            logs.contains("INFO"),
            kind == RequestKind::Document,
            "{logs}"
        );
    }
}

#[test]
fn document_warning_waits_for_the_complete_fallback_outcome() {
    const CHILD: &str = "TREAZURY_DOCUMENT_DIAGNOSTICS_CHILD";
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(fallback_diagnostics_fixture());
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "discovery_relay::document::diagnostics_tests::document_warning_waits_for_the_complete_fallback_outcome", "--nocapture"])
        .env(CHILD, "1").output().unwrap();
    crate::exact::assert_passed(&output);
}

async fn fallback_diagnostics_fixture() {
    use crate::network::{Mode, NetworkContext, NetworkPolicy};
    use axum::{
        Router,
        http::StatusCode,
        routing::{get, post},
    };
    use std::collections::BTreeMap;
    use tracing::instrument::WithSubscriber;

    let app = Router::new()
        .route("/read", get(|| async { StatusCode::FORBIDDEN }))
        .route("/failed", post(|| async { StatusCode::NOT_IMPLEMENTED }))
        .route(
            "/success",
            post(|| async {
                axum::Json(serde_json::json!({
                    "url":"https://api.example.com/read", "method":"GET",
                    "statusCode":200, "headers":{}, "body":"complete",
                    "redirectChain":[], "error":null
                }))
            }),
        );
    let (address, server) = crate::test_tls::serve(app).await;
    let proxy = crate::test_socks::Socks::start(
        BTreeMap::from([("api.example.com".into(), address)]),
        crate::test_socks::Fault::None,
    )
    .await;
    crate::network::install_test_context(
        NetworkContext::new(NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some(proxy.address.into()),
            tor_isolation_retries: Some(0),
            cover_traffic_enabled: Some(false),
            ..Default::default()
        })
        .unwrap()
        .with_test_root(crate::test_tls::CA),
    );
    for (scenario, kind, debug) in [
        ("success", RequestKind::Document, false),
        ("success", RequestKind::Document, true),
        ("success", RequestKind::OpenApiProbe, false),
        ("success", RequestKind::OpenApiProbe, true),
        ("exhausted", RequestKind::Document, false),
        ("absent", RequestKind::Document, false),
        ("disabled", RequestKind::Document, false),
        ("no_authority", RequestKind::Document, false),
    ] {
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_env_filter(if debug {
                "warn,x402_treazury=debug"
            } else {
                "warn,x402_treazury=info"
            })
            .with_writer(logs.reopen().unwrap())
            .finish();
        let mut entries = vec![(
            "curl".into(),
            "https://api.example.com/failed".into(),
            crate::catalog::Config::default(),
        )];
        if scenario == "success" {
            entries.push((
                "curl".into(),
                "https://api.example.com/success".into(),
                crate::catalog::Config::default(),
            ));
        }
        let mut relay =
            super::super::SearchRelay::fixture_methods(BTreeMap::from([("GET".into(), entries)]))
                .unwrap();
        if scenario == "disabled" {
            relay.policy.provider_metadata = false;
        }
        let client = if scenario == "no_authority" {
            PaidClient::unsigned()
        } else {
            PaidClient::new(
                crate::payment::Payer::new(
                    &format!("{:064x}", 91),
                    crate::payment::SpendPolicy::dollars("0.01").unwrap(),
                )
                .unwrap(),
            )
        }
        .with_document_relay((scenario != "absent").then(|| Arc::new(relay)));
        let mut options = Options::new(
            "https://api.example.com/read",
            IsolationId::bootstrap(),
            4096,
            "max_help_bytes",
        );
        options.kind = kind;
        let result = read(&client, &options).with_subscriber(subscriber).await;
        let logs = std::fs::read_to_string(logs.path()).unwrap();
        if kind == RequestKind::Document {
            assert!(
                logs.contains("INFO") && logs.contains("http_status=403"),
                "{scenario}: {logs}"
            );
        } else {
            assert!(!logs.contains("INFO"), "{logs}");
        }
        if scenario == "success" {
            assert_eq!(&*result.unwrap().body, b"complete");
            assert!(!logs.contains("WARN"), "{logs}");
            for detail in [
                "Relay payment attempt failed",
                "Configured relay request failed",
                "Payment call completed",
                "Requesting the target response from a configured paid relay",
            ] {
                assert_eq!(logs.contains(detail), debug, "{logs}");
            }
            assert_eq!(
                logs.contains(
                    "Configured paid relay selected as fallback to retrieve this document"
                ),
                kind == RequestKind::Document,
                "{logs}"
            );
        } else {
            assert!(result.is_err(), "{scenario}");
            let warnings: Vec<_> = logs.lines().filter(|line| line.contains("WARN")).collect();
            assert_eq!(warnings.len(), 1, "{scenario}: {logs}");
            assert!(
                warnings[0].contains("paid fallback unavailable or failed"),
                "{logs}"
            );
        }
        assert!(!logs.contains("api.example.com"), "{logs}");
        client.drain().await;
    }
    server.abort();
}

#[tokio::test]
async fn private_target_keeps_origin_status() {
    let relay = super::super::SearchRelay::fixture_methods(std::collections::BTreeMap::from([(
        "GET".into(),
        vec![(
            "curl".into(),
            "https://api.example.com/relay".into(),
            crate::catalog::Config::default(),
        )],
    )]))
    .unwrap();
    let client = PaidClient::unsigned().with_document_relay(Some(Arc::new(relay)));
    let options = Options::new(
        "https://127.0.0.1/private",
        IsolationId::bootstrap(),
        4096,
        "max_help_bytes",
    );
    let failure = Failure::status(
        anyhow::Error::new(DocumentStatus(403)),
        StatusCode::FORBIDDEN,
        &HeaderMap::new(),
    );
    let error = fallback(&client, &options, failure).await.err().unwrap();
    assert_eq!(error.downcast_ref::<DocumentStatus>().unwrap().0, 403);
}

#[tokio::test]
async fn interrupted_downloads_keep_response_status_and_transport_cause() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for status in [200, 503] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/PRIVATE_PATH", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = crate::test_tls::acceptor().accept(stream).await.unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                stream.write_all(format!("HTTP/1.1 {status} Response\r\nContent-Length: 100\r\nConnection: close\r\n\r\nPRIVATE_BODY").as_bytes()).await.unwrap();
                // Close TLS cleanly while leaving the HTTP body incomplete.
                stream.shutdown().await.unwrap();
            }
        });
        let mut options = Options::new(&url, IsolationId::bootstrap(), 4096, "max_help_bytes");
        options.public_only = false;
        options.transport.allow_http1 = true;
        let failure = origin(&options).await.unwrap_err();
        let shared = SharedFailure::capture(&failure.error, "document failed");
        assert_eq!(shared.status(), Some(status), "{failure:?}");
        if status == 200 {
            assert!(matches!(failure.kind, acquisition::FailureKind::Transport));
            assert!(shared.transport().is_some());
            assert!(!failure_reason(shared.exchange, shared.status()).contains("unsuccessful"));
            let transport = failure.error.downcast_ref::<reqwest::Error>().unwrap();
            assert_eq!(
                failure.fallback,
                network::eligible_retry_transport(transport)
            );
        } else {
            assert!(matches!(
                failure.kind,
                acquisition::FailureKind::HttpStatus(_)
            ));
            assert!(failure.fallback);
        }
        let cfg = crate::catalog::Config {
            spec: url,
            allow_http1: true,
            ..Default::default()
        };
        let error = crate::catalog::load_json_discovery_bounded(&cfg, network::global(), None)
            .await
            .err()
            .unwrap();
        let diagnostic = crate::catalog::diagnostics::Failure::from_error(&error, "acquisition");
        assert_eq!(diagnostic.http_status, Some(status));
        assert_eq!(
            diagnostic.code(),
            if status == 200 {
                "request_failed"
            } else {
                "http_status"
            }
        );
        for marker in ["PRIVATE_PATH", "PRIVATE_BODY"] {
            assert!(!diagnostic.reason.contains(marker));
            assert!(!shared.to_string().contains(marker));
        }
        server.await.unwrap();
    }
}
