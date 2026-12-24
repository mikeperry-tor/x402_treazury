//! The public-origin and paid-fallback consumer chain, through fixture SOCKS/TLS.
use super::*;
use axum::{
    body::Bytes,
    extract::State as AxumState,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

const ORIGIN: &str = "https://api.example.com/platform/v2/x402/discovery/search";
const RELAY: &str = "https://spec.example.com/curl";

#[derive(Clone, Default)]
struct Fixture {
    // Sequence records distinguish complete workflow replay from signing retries.
    calls: Arc<Mutex<Vec<(String, String)>>>,
    payers: Arc<Mutex<Vec<(String, String)>>>,
    curation: Arc<Mutex<Vec<(String, String)>>>,
    held: CancellationToken,
    release: CancellationToken,
    terminal_retry: Arc<Mutex<Option<Instant>>>,
}

fn search_response(query: &str) -> Value {
    json!({"resources":if query == "empty" { vec![] } else { vec![json!({
        "url":"https://merchant.example/path?exact=1", "method":"POST",
        "protocol":"http", "unknown":{"retained":true}
    })]}, "partialResults":query == "partial", "unknownTopLevel":"retained"})
}

fn query(url: &str) -> String {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "query")
        .unwrap()
        .1
        .into_owned()
}

async fn origin(
    AxumState(f): AxumState<Fixture>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    assert_eq!(method, Method::GET);
    for forbidden in ["payment-signature", "x-payment", "authorization"] {
        assert!(!headers.contains_key(forbidden));
    }
    let target = format!("https://api.example.com{uri}");
    let q = query(&target);
    let parsed = reqwest::Url::parse(&target).unwrap();
    let fields: Vec<_> = parsed.query_pairs().collect();
    assert!(
        fields
            .iter()
            .any(|(k, v)| k == "curatedOnly" && (v == "true" || v == "false"))
    );
    assert!(
        fields
            .iter()
            .any(|(k, v)| k == "network" && v == "eip155:8453")
    );
    assert!(fields.iter().any(|(k, v)| k == "scheme" && v == "exact"));
    f.curation.lock().unwrap().push((
        q.clone(),
        fields
            .iter()
            .find(|(key, _)| key == "curatedOnly")
            .unwrap()
            .1
            .to_string(),
    ));
    f.calls.lock().unwrap().push(("origin".into(), q.clone()));
    if let Some(status) = q.strip_prefix("status-") {
        return StatusCode::from_u16(status.parse().unwrap())
            .unwrap()
            .into_response();
    }
    match q.as_str() {
        "range-candidate" if sequence(&f, &q).len() == 1 => StatusCode::FORBIDDEN.into_response(),
        "range-initial" | "range-candidate" => (
            [("content-range", "bytes 0-100/999")],
            axum::Json(search_response(&q)),
        )
            .into_response(),
        "empty" | "partial" | "healthy" => axum::Json(search_response(&q)).into_response(),
        "promotion" if sequence(&f, &q).len() > 1 => {
            axum::Json(search_response(&q)).into_response()
        }
        "retry-after" => {
            let terminal = sequence(&f, &q).len() == 3;
            if terminal {
                *f.terminal_retry.lock().unwrap() = Some(Instant::now());
            }
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [("retry-after", if terminal { "1" } else { "0" })],
                "temporarily unavailable",
            )
                .into_response()
        }
        "malformed" => (StatusCode::OK, "not search JSON").into_response(),
        "nonretry" => StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS.into_response(),
        "large" => (
            StatusCode::OK,
            "x".repeat(crate::limits::RESPONSE_BYTES + 1),
        )
            .into_response(),
        _ => (
            StatusCode::FORBIDDEN,
            [("cf-mitigated", "challenge")],
            "origin fixture challenge",
        )
            .into_response(),
    }
}

async fn relay(
    AxumState(f): AxumState<Fixture>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    assert_eq!(method, Method::POST);
    assert!(!headers.contains_key("authorization"));
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["method"], "GET");
    let target = body["url"].as_str().unwrap();
    assert!(target.starts_with(ORIGIN));
    let q = query(target);
    if q == "unsigned-relay-failure" {
        assert!(!headers.contains_key("payment-signature"));
        f.calls.lock().unwrap().push(("unsigned_failure".into(), q));
        return (
            StatusCode::NOT_IMPLEMENTED,
            "PRIVATE_UNSIGNED_RELAY_FAILURE",
        )
            .into_response();
    }
    if q == "retry-after" {
        assert!(
            f.terminal_retry.lock().unwrap().unwrap().elapsed() >= Duration::from_secs(1),
            "terminal origin Retry-After must elapse before any paid relay request"
        );
    }
    let Some(signature) = headers.get("payment-signature") else {
        f.calls.lock().unwrap().push(("challenge".into(), q));
        let challenge = json!({"x402Version":2,"resource":{"url":RELAY},"accepts":[{
            "scheme":"exact","network":"eip155:8453","asset":crate::payment::USDC,
            "amount":"1","payTo":"0x0000000000000000000000000000000000000003",
            "maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}
        }]});
        return (
            StatusCode::PAYMENT_REQUIRED,
            [(
                "payment-required",
                STANDARD.encode(serde_json::to_vec(&challenge).unwrap()),
            )],
            "",
        )
            .into_response();
    };
    let signature: Value =
        serde_json::from_slice(&STANDARD.decode(signature.as_bytes()).unwrap()).unwrap();
    f.payers.lock().unwrap().push((
        q.clone(),
        signature["payload"]["authorization"]["from"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase(),
    ));
    f.calls.lock().unwrap().push(("signed".into(), q.clone()));
    if q == "held" {
        f.held.cancel();
        f.release.cancelled().await;
    }
    if q == "uncertain" {
        return (StatusCode::BAD_GATEWAY, "PRIVATE_RELAY_FAILURE").into_response();
    }
    if q == "outer_large" {
        return (
            StatusCode::OK,
            "PRIVATE_OUTER_RELAY_BODY".repeat(crate::limits::RESPONSE_BYTES / 22 + 1),
        )
            .into_response();
    }
    let headers = if q == "relay-range" {
        json!({"content-type":"application/json", "Content-Range":"bytes 0-100/999"})
    } else {
        json!({"content-type":"application/json"})
    };
    axum::Json(json!({
        "url":target,"method":"GET","statusCode":200,"headers":headers,
        "body":search_response(&q).to_string(),"redirectChain":[],"error":null
    }))
    .into_response()
}

#[test]
fn coinbase_search_retries_fresh_scopes_and_retains_endpoint_paid_work() {
    // The network factory is process-global; keep test injection in its own process.
    const CHILD: &str = "TREAZURY_COINBASE_NETWORK_CHILD";
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Runtime::new().unwrap().block_on(fixture());
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "discovery::tests::coinbase_network_tests::coinbase_search_retries_fresh_scopes_and_retains_endpoint_paid_work",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output().unwrap();
    crate::exact::assert_passed(&output);
}

async fn capture_warnings<T>(work: impl std::future::Future<Output = T>) -> (T, String) {
    use tracing::instrument::WithSubscriber;
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(log.reopen().unwrap())
        .finish();
    let result = work.with_subscriber(subscriber).await;
    (result, std::fs::read_to_string(log.path()).unwrap())
}

async fn invoke(m: &Arc<Manager>, owner: &str, q: &str) -> anyhow::Result<Value> {
    let output = m
        .invoke_coinbase_search(owner, json!({"q":q}).as_object().unwrap(), false)
        .await?;
    Ok(serde_json::from_str(&output.text)?)
}

fn coinbase_listeners() -> BTreeMap<String, crate::deployment::ListenerConfig> {
    let mut configured = listeners();
    for listener in configured.values_mut() {
        listener.remote_provider_directories = vec![
            policy::RemoteDirectory::Coinbase,
            policy::RemoteDirectory::CoinbaseCurated,
        ];
    }
    configured
}

fn sequence(f: &Fixture, q: &str) -> Vec<String> {
    f.calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, query)| query == q)
        .map(|(stage, _)| stage.clone())
        .collect()
}

async fn fixture() {
    use crate::{
        discovery_relay::SearchRelay,
        network::{IsolationId, Mode, NetworkContext, NetworkPolicy, ScopeObservation},
        test_socks::{Fault, Socks},
    };
    let f = Fixture::default();
    let app = axum::Router::new()
        .route("/platform/v2/x402/discovery/search", any(origin))
        .route("/curl", any(relay))
        .with_state(f.clone());
    let (address, task) = crate::test_tls::serve(app).await;
    let proxy = Socks::start(
        BTreeMap::from([
            ("api.example.com".into(), address),
            ("spec.example.com".into(), address),
        ]),
        Fault::None,
    )
    .await;
    crate::network::install_test_context(
        NetworkContext::new(NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some(proxy.address.into()),
            cover_traffic_enabled: Some(false),
            ..Default::default()
        })
        .unwrap()
        .with_test_root(crate::test_tls::CA),
    );
    let observations = Arc::new(Mutex::new(Vec::<ScopeObservation>::new()));
    let captured = observations.clone();
    crate::network::install_http_scope_observer(move |observation| {
        captured.lock().unwrap().push(observation.clone());
        Ok(())
    })
    .unwrap();
    let mut ls = coinbase_listeners();
    ls.get_mut("reader").unwrap().wallet = Some("split".into());
    let payers = [(1, "shared"), (2, "split")]
        .into_iter()
        .map(|(key, name)| {
            (
                name.into(),
                PaidClient::new(
                    Payer::new(
                        &format!("{key:064x}"),
                        SpendPolicy::dollars("0.01").unwrap(),
                    )
                    .unwrap(),
                ),
            )
        })
        .collect();
    let m = Manager::new_with_search(
        ls,
        payers,
        Arc::new(CatalogState::default()),
        vec![],
        Some(Arc::new(SearchRelay::fixture(
            RELAY.into(),
            crate::catalog::Config::default(),
        ))),
    )
    .await
    .unwrap();
    *m.fixture_coinbase.lock().unwrap() = Some(ORIGIN.into());

    // Invalid selectors, listener permission and origin policy cannot spend or connect.
    let before = proxy.accepted.load(Ordering::SeqCst);
    for args in [
        json!({"mode":"browse"}),
        json!({"local_only":true}),
        json!({"page":1}),
        json!({"wallet":"split"}),
        json!({"limit":21}),
        json!({"curated_only":true}),
        json!({"curated_only":false}),
        json!({"tags":["Weather"]}),
        json!({"bundle_slugs":["weather-kit"]}),
        json!({"extensions":["bazaar"]}),
        json!({"pay_to":"merchant"}),
        json!({"url_substring":"api/weather"}),
        json!({"max_price_usd":-0.05}),
        json!({"max_price_usd":"0.05"}),
        json!({"q":"é".repeat(401)}),
    ] {
        assert!(
            server(&m, "writer")
                .invoke(directory::SEARCH, args.as_object().unwrap())
                .await
                .is_err()
        );
    }
    assert!(invoke(&m, "hidden", "retry").await.is_err());
    *m.fixture_coinbase.lock().unwrap() = Some("https://other.internal/search".into());
    assert!(invoke(&m, "writer", "retry").await.is_err());
    *m.fixture_coinbase.lock().unwrap() = Some(ORIGIN.into());
    assert_eq!(proxy.accepted.load(Ordering::SeqCst), before);
    assert!(f.calls.lock().unwrap().is_empty());
    assert!(
        f.payers.lock().unwrap().is_empty(),
        "rejected inputs must not disclose payment signatures"
    );
    assert!(
        m.inner.lock().unwrap().state.records.is_empty(),
        "rejected inputs must not register sources"
    );
    assert!(
        observations.lock().unwrap().is_empty(),
        "rejected inputs must not even select an HTTP scope"
    );

    let unsigned = Manager::new(
        coinbase_listeners(),
        BTreeMap::from([("shared".into(), PaidClient::unsigned())]),
        Arc::new(CatalogState::default()),
        vec![],
    )
    .await
    .unwrap();
    *unsigned.fixture_coinbase.lock().unwrap() = Some(ORIGIN.into());
    assert!(
        invoke(&unsigned, "writer", "identity-unavailable")
            .await
            .is_err()
    );
    assert_eq!(
        proxy.accepted.load(Ordering::SeqCst),
        before,
        "unavailable public identity cannot allocate a wallet or use Curl"
    );

    let first_record = proxy.records.lock().unwrap().len();
    let (first, logs) = crate::limits::tests::capture(invoke(&m, "writer", "retry")).await;
    let first = first.unwrap();
    assert!(!logs.contains("WARN"), "successful relay fallback: {logs}");
    assert_eq!(first, search_response("retry"));
    assert_eq!(
        sequence(&f, "retry"),
        ["origin", "origin", "origin", "challenge", "signed"]
    );
    {
        let records = proxy.records.lock().unwrap();
        let scopes: BTreeSet<_> = records[first_record..]
            .iter()
            .filter(|r| r.host == "api.example.com")
            .map(|r| (r.user.clone(), r.password.clone()))
            .collect();
        assert_eq!(
            scopes.len(),
            3,
            "initial scope plus two fresh Tor isolation attempts"
        );
        assert!(records.iter().any(|r| r.host == "spec.example.com"));
        assert!(
            records.iter().all(|r| r.address_type == 3),
            "SOCKS must resolve public hostnames remotely"
        );
    }
    let disabled = Manager::new(
        m.listeners.clone(),
        m.payers.clone(),
        Arc::new(CatalogState::default()),
        vec![],
    )
    .await
    .unwrap();
    *disabled.fixture_coinbase.lock().unwrap() = Some(ORIGIN.into());
    let (result, logs) =
        crate::limits::tests::capture(invoke(&disabled, "writer", "disabled")).await;
    assert!(result.is_err());
    assert!(
        logs.lines().any(|line| line.contains("WARN")
            && line.contains("Coinbase directory search failed; no valid result was obtained")
            && line.contains("http_status=403")
            && line.contains("unsuccessful HTTP status")),
        "{logs}"
    );
    assert_eq!(
        sequence(&f, "disabled"),
        ["origin", "origin", "origin"],
        "ordinary deployments have no implied paid fallback authority"
    );
    let (result, logs) = capture_warnings(invoke(&m, "writer", "unsigned-relay-failure")).await;
    let error = result.unwrap_err();
    assert!(!crate::payment::may_have_charged(&error));
    assert!(!format!("{error:#}").contains("payment or side effects may have occurred"));
    assert!(
        crate::payment::present_api_error(&error)
            .is_none_or(|text| !text.contains(crate::payment::RETRY_GUIDANCE))
    );
    let warnings: Vec<_> = logs.lines().filter(|line| line.contains("WARN")).collect();
    assert_eq!(warnings.len(), 1, "{logs}");
    for fact in [
        "Coinbase directory search failed",
        "http_status=501",
        "The server returned an unsuccessful HTTP status",
        "authorization_may_charge=false",
        "listener=\"writer\"",
    ] {
        assert!(warnings[0].contains(fact), "{logs}");
    }
    for private in [
        "PRIVATE_UNSIGNED_RELAY_FAILURE",
        "api.example.com",
        "spec.example.com",
        "unsigned-relay-failure",
    ] {
        assert!(!logs.contains(private), "{logs}");
    }
    assert_eq!(
        sequence(&f, "unsigned-relay-failure"),
        ["origin", "origin", "origin", "unsigned_failure"]
    );

    // Explicit discovery permission is independent of both sibling preferences.
    for (enabled, api_requests, provider_metadata, q) in [
        (false, true, true, "discovery-disabled"),
        (true, false, false, "metadata-disabled"),
    ] {
        let configured = Manager::new_with_search(
            m.listeners.clone(),
            m.payers.clone(),
            Arc::new(CatalogState::default()),
            vec![],
            Some(Arc::new(
                SearchRelay::fixture(RELAY.into(), Default::default()).with_policy(
                    crate::discovery_relay::Policy {
                        source_discovery: enabled,
                        api_requests,
                        provider_metadata,
                        ..Default::default()
                    },
                ),
            )),
        )
        .await
        .unwrap();
        *configured.fixture_coinbase.lock().unwrap() = Some(ORIGIN.into());
        let result = invoke(&configured, "writer", q).await;
        assert_eq!(result.is_ok(), enabled);
        let mut expected = vec!["origin"; 3];
        if enabled {
            expected.extend(["challenge", "signed"]);
        }
        assert_eq!(
            sequence(&f, q),
            expected,
            "sibling permission cannot authorize or suppress Coinbase discovery"
        );
        if !enabled {
            assert_eq!(
                invoke(&configured, "writer", "healthy").await.unwrap(),
                search_response("healthy")
            );
            assert_eq!(sequence(&f, "healthy"), ["origin"]);
        }
    }
    // The same directory URL used by a raw API call remains API work.
    let mut raw_url = reqwest::Url::parse(ORIGIN).unwrap();
    raw_url.set_query(
        super::super::coinbase::request(json!({"q":"raw-directory"}).as_object().unwrap(), false)
            .unwrap()
            .query(),
    );
    assert!(
        m.invoke_raw(
            "writer",
            json!({"method":"GET", "url":raw_url.as_str()})
                .as_object()
                .unwrap()
        )
        .await
        .is_err()
    );
    assert_eq!(
        sequence(&f, "raw-directory"),
        ["origin", "origin", "origin"],
        "default API-off cannot reuse directory discovery permission"
    );
    invoke(&m, "writer", "retry").await.unwrap();
    assert_eq!(
        sequence(&f, "retry").len(),
        10,
        "repeated search must perform fresh origin and paid workflows"
    );
    invoke(&m, "writer", "retry-after").await.unwrap();
    assert_eq!(
        sequence(&f, "retry-after"),
        ["origin", "origin", "origin", "challenge", "signed"],
        "the terminal eligible response still delays the first relay request"
    );

    let client = m.source_client("writer").unwrap();
    let identity = client.documentation_identity().await.unwrap();
    let selected = || {
        crate::network::global()
            .http_participating(
                &identity,
                ORIGIN,
                import::read_timeout(None),
                true,
                client.transport(),
            )
            .unwrap()
    };
    let original = selected();
    let promoted = invoke(&m, "writer", "promotion").await.unwrap();
    assert_eq!(promoted, search_response("promotion"));
    assert_eq!(sequence(&f, "promotion"), ["origin", "origin"]);
    let winner = selected();
    assert!(
        !Arc::ptr_eq(&original, &winner),
        "complete valid candidate response promotes its scope"
    );
    let winner_credentials = crate::network::global().credentials(&winner.scope);
    assert!(
        proxy
            .records
            .lock()
            .unwrap()
            .iter()
            .any(|record| record.host == "api.example.com"
                && (record.user.clone(), record.password.clone()) == winner_credentials)
    );
    let scopes_before = observations.lock().unwrap().len();
    invoke(&m, "writer", "promotion").await.unwrap();
    assert!(
        Arc::ptr_eq(&winner, &selected()),
        "the next invocation selects the promoted candidate"
    );
    assert_eq!(
        observations.lock().unwrap().len(),
        scopes_before,
        "selected candidate is reused without creating another isolation attempt"
    );
    assert_eq!(sequence(&f, "promotion"), ["origin", "origin", "origin"]);

    for (q, attempts) in [("range-initial", 1), ("range-candidate", 2)] {
        let error = format!("{:#}", invoke(&m, "writer", q).await.unwrap_err());
        assert!(error.contains("partial_response"), "{error}");
        assert_eq!(sequence(&f, q), vec!["origin"; attempts]);
        assert!(
            Arc::ptr_eq(&winner, &selected()),
            "ranged origin JSON cannot promote its candidate or purchase fallback"
        );
    }
    let error = format!(
        "{:#}",
        invoke(&m, "writer", "relay-range").await.unwrap_err()
    );
    assert!(error.contains("partial_response"));
    assert!(error.contains("do not automatically repeat"));
    assert_eq!(
        sequence(&f, "relay-range"),
        ["origin", "origin", "origin", "challenge", "signed"],
        "explicitly ranged target content fails without replaying paid work"
    );
    assert!(Arc::ptr_eq(&winner, &selected()));

    for q in ["empty", "partial"] {
        let result = invoke(&m, "writer", q).await.unwrap();
        assert_eq!(result, search_response(q));
        assert_eq!(
            sequence(&f, q),
            ["origin"],
            "valid empty/partial is successful"
        );
    }
    for q in ["malformed", "nonretry"] {
        let result = invoke(&m, "writer", q).await.unwrap();
        assert_eq!(result, search_response(q));
        assert_eq!(
            sequence(&f, q),
            ["origin", "challenge", "signed"],
            "complete invalid JSON and nonretryable statuses do not earn isolation retries"
        );
    }
    for status in [
        400, 401, 403, 405, 406, 407, 408, 409, 417, 421, 423, 428, 429, 451, 500, 502, 503, 504,
        501, 505, 520,
    ] {
        let q = format!("status-{status}");
        let result = invoke(&m, "writer", &q).await.unwrap();
        assert_eq!(result, search_response(&q));
        let attempts = if [400, 403, 408, 429, 500, 502, 503, 504].contains(&status) {
            3
        } else {
            1
        };
        let mut expected = vec!["origin"; attempts];
        expected.extend(["challenge", "signed"]);
        assert_eq!(
            sequence(&f, &q),
            expected,
            "status {status} has one origin sequence before one fallback"
        );
    }
    for status in [206, 402, 404, 410, 422] {
        let q = format!("status-{status}");
        let (result, logs) = capture_warnings(invoke(&m, "writer", &q)).await;
        let error = result.unwrap_err();
        let captured = crate::discovery_relay::document::SharedFailure::capture(
            &error,
            "directory_request_failed",
        );
        assert_eq!(captured.status(), Some(status));
        let presented = crate::payment::present_api_error(&captured.error()).unwrap();
        assert!(
            presented.starts_with(&format!("Provider API HTTP {status}")),
            "{presented}"
        );
        assert!(!presented.contains(crate::payment::RETRY_GUIDANCE));
        if status == 206 {
            assert!(
                logs.lines()
                    .any(|line| line.contains("Coinbase directory search failed")
                        && line.contains("http_status=206")
                        && line.contains("server did not deliver a complete response")),
                "{logs}"
            );
        } else {
            assert!(
                logs.lines()
                    .any(|line| line.contains("Coinbase directory search failed")
                        && line.contains(&format!("http_status={status}"))
                        && line.contains("unsuccessful HTTP status")
                        && line.contains("authorization_may_charge=false")),
                "{logs}"
            );
        }
        assert_eq!(
            sequence(&f, &q),
            ["origin"],
            "partial delivery and unpaid target challenges are terminal"
        );
    }
    assert!(invoke(&m, "writer", "large").await.is_err());
    assert_eq!(
        sequence(&f, "large"),
        ["origin"],
        "download policy rejection must never authorize Curl"
    );
    let outer_error = format!(
        "{:#}",
        invoke(&m, "writer", "outer_large").await.unwrap_err()
    );
    assert!(outer_error.contains("max_response_bytes"), "{outer_error}");
    assert!(
        outer_error.contains(&crate::limits::RESPONSE_BYTES.to_string()),
        "{outer_error}"
    );
    assert!(
        outer_error.contains("do not automatically repeat"),
        "{outer_error}"
    );
    assert!(!outer_error.contains("PRIVATE_OUTER_RELAY_BODY"));
    assert_eq!(
        sequence(&f, "outer_large"),
        ["origin", "origin", "origin", "challenge", "signed"],
        "a signed oversized outer response must fail visibly without another authorization"
    );

    let (result, logs) = capture_warnings(invoke(&m, "reader", "uncertain")).await;
    let error = result.unwrap_err().to_string();
    assert!(
        logs.lines()
            .any(|line| line.contains("Coinbase directory search failed")
                && line.contains("authorization_may_charge=true")
                && line.contains("http_status=502")
                && line.contains("do not automatically repeat")),
        "{logs}"
    );
    assert!(!logs.contains("PRIVATE_RELAY_FAILURE"), "{logs}");
    assert!(!error.contains("PRIVATE_RELAY_FAILURE"));
    assert!(error.contains("do not automatically repeat"));
    assert_eq!(
        sequence(&f, "uncertain"),
        ["origin", "origin", "origin", "challenge", "signed"],
        "uncertain signed fallback has no enclosing replay"
    );
    invoke(&m, "reader", "after-failure").await.unwrap();
    assert_eq!(
        sequence(&f, "after-failure"),
        ["origin", "origin", "origin", "challenge", "signed"],
        "runtime failures cannot poison later searches"
    );

    let grouped_start = f.curation.lock().unwrap().len();
    let grouped: Value = serde_json::from_str(
        &server(&m, "writer")
            .invoke(
                directory::SEARCH,
                json!({"q":"healthy"}).as_object().unwrap(),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        grouped,
        json!({"coinbase": search_response("healthy"), "coinbase_curated": search_response("healthy")})
    );
    let mut scopes: Vec<_> = f.curation.lock().unwrap()[grouped_start..]
        .iter()
        .map(|(_, scope)| scope.clone())
        .collect();
    scopes.sort();
    assert_eq!(
        scopes,
        ["false", "true"],
        "each configured scope starts exactly once"
    );

    let held = tokio::spawn({
        let m = m.clone();
        async move {
            m.invoke_search_remote("writer", json!({"q":"held"}).as_object().unwrap())
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), f.held.cancelled())
        .await
        .unwrap();
    held.abort();
    assert!(held.await.unwrap_err().is_cancelled());
    // An accepted signed request retains ownership after its waiter disappears,
    // while independent public and paid searches remain able to make progress.
    tokio::time::timeout(Duration::from_secs(10), invoke(&m, "reader", "healthy"))
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), invoke(&m, "reader", "concurrent"))
        .await
        .unwrap()
        .unwrap();
    let mut drain = tokio::spawn({
        let client = m.source_client("writer").unwrap();
        async move { client.drain().await }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut drain)
            .await
            .is_err(),
        "drain must retain cancelled signed work"
    );
    f.release.cancel();
    tokio::time::timeout(Duration::from_secs(10), drain)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        sequence(&f, "held")
            .iter()
            .filter(|stage| stage.as_str() == "signed")
            .count(),
        2,
        "both paid directory scopes finish exactly once despite outer cancellation"
    );

    let address = |key| {
        let signer: crate::payment::signer::EvmSigner = format!("{key:064x}").parse().unwrap();
        signer.address().to_string().to_ascii_lowercase()
    };
    for (q, payer) in f.payers.lock().unwrap().iter() {
        assert_eq!(
            *payer,
            address(
                if ["uncertain", "after-failure", "concurrent"].contains(&q.as_str()) {
                    2
                } else {
                    1
                }
            )
        );
    }
    for key in 1..=2 {
        let canonical =
            crate::network::global().credentials(&IsolationId::evm(&address(key)).unwrap());
        assert!(
            observations
                .lock()
                .unwrap()
                .iter()
                .any(|o| o.origin == "https://api.example.com" && o.canonical == canonical)
        );
    }
    assert!(
        m.inner.lock().unwrap().state.records.is_empty(),
        "discovery never registers or allocates a source"
    );
    m.source_client("reader").unwrap().drain().await;
    task.abort();
}
