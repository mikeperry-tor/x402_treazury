//! Real TLS through authenticated SOCKS; no external destinations or funded keys.
use super::*;
use crate::test_socks::{Fault, Socks};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::{Semaphore, mpsc};

fn context(socks: &Socks) -> NetworkContext {
    NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(socks.address.into()),
        connect_timeout_seconds: Some(2),
        ..Default::default()
    })
    .unwrap()
    .with_test_root(crate::test_tls::CA)
}
fn wallet(n: u8) -> IsolationId {
    IsolationId::evm(&format!("0x{n:040x}")).unwrap()
}
fn client(ctx: &NetworkContext, id: &IsolationId, policy: HttpPolicy) -> reqwest::Client {
    ctx.http_policy(
        id,
        "https://api.example.com",
        Duration::from_secs(3),
        false,
        policy,
    )
    .unwrap()
}

#[tokio::test]
async fn http2_multiplexes_in_one_identity_and_separates_wallets_and_discovery() {
    let (entered, mut arrivals) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let gate = release.clone();
    let app = axum::Router::new()
        .route("/warm", axum::routing::get(|| async { "warm" }))
        .route(
            "/call",
            axum::routing::get(move || {
                let (entered, gate) = (entered.clone(), gate.clone());
                async move {
                    entered.send(()).unwrap();
                    gate.acquire().await.unwrap().forget();
                    "ok"
                }
            }),
        );
    let (address, server) =
        crate::test_tls::serve_with(app, &[&rustls::version::TLS13], &[b"h2"]).await;
    let socks = Socks::start(
        BTreeMap::from([("api.example.com".into(), address)]),
        Fault::None,
    )
    .await;
    let ctx = context(&socks);
    let a = client(&ctx, &wallet(1), HttpPolicy::default());
    let response = a.get("https://api.example.com/warm").send().await.unwrap();
    assert_eq!(response.version(), reqwest::Version::HTTP_2);
    response.bytes().await.unwrap();
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..4 {
        // Independently requesting a client models callers across listeners.
        let http = client(&ctx, &wallet(1), HttpPolicy::default());
        calls.spawn(async move {
            let response = http
                .get("https://api.example.com/call")
                .send()
                .await
                .unwrap();
            assert_eq!(response.version(), reqwest::Version::HTTP_2);
            assert_eq!(response.text().await.unwrap(), "ok");
        });
    }
    for _ in 0..4 {
        tokio::time::timeout(Duration::from_secs(2), arrivals.recv())
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(
        socks.records.lock().unwrap().len(),
        1,
        "all four live streams share TLS/SOCKS connection"
    );
    // A new wallet and discovery must not borrow the active wallet connection.
    for id in [
        wallet(2),
        IsolationId::discovery("https://api.example.com").unwrap(),
    ] {
        let response = client(&ctx, &id, HttpPolicy::default())
            .get("https://api.example.com/warm")
            .send()
            .await
            .unwrap();
        assert_eq!(response.version(), reqwest::Version::HTTP_2);
        response.bytes().await.unwrap();
    }
    let records = socks.records.lock().unwrap().clone();
    assert_eq!(records.len(), 3);
    for i in 0..3 {
        assert_eq!(records[i].address_type, 3);
        for j in i + 1..3 {
            assert_ne!(records[i].password, records[j].password);
        }
    }
    release.add_permits(4);
    while let Some(result) = calls.join_next().await {
        result.unwrap();
    }
    server.abort();
}

#[tokio::test]
#[cfg(unix)]
async fn unix_socks_https_enforces_trust_h2_identity_and_no_direct_fallback() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let (address, server) = crate::test_tls::serve_with(
        axum::Router::new().fallback(move || {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                "ok"
            }
        }),
        &[&rustls::version::TLS13],
        &[b"h2"],
    )
    .await;
    let dir = tempfile::Builder::new()
        .prefix("x402socks")
        .tempdir_in("/tmp")
        .unwrap();
    let socks = Socks::start_unix(
        BTreeMap::from([("api.example.com".into(), address)]),
        Fault::None,
        dir.path().join("s"),
    )
    .await;
    let policy = NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(SocksEndpoint::Unix(dir.path().join("s"))),
        connect_timeout_seconds: Some(2),
        ..Default::default()
    };
    let id = wallet(1);
    let untrusted = NetworkContext::new(policy.clone()).unwrap();
    let error = client(&untrusted, &id, HttpPolicy::default())
        .get("https://api.example.com/")
        .send()
        .await
        .unwrap_err();
    assert!(tls_failure(&error));
    assert_eq!(
        crate::catalog::diagnostics::Failure::from_error(&error.into(), "acquisition").code(),
        "tls_failure"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0);

    let trusted = NetworkContext::new(policy.clone())
        .unwrap()
        .with_test_root(crate::test_tls::CA);
    let response = client(&trusted, &id, HttpPolicy::default())
        .get("https://api.example.com/")
        .send()
        .await
        .unwrap();
    assert_eq!(response.version(), reqwest::Version::HTTP_2);
    assert_eq!(response.text().await.unwrap(), "ok");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let records = socks.records.lock().unwrap().clone();
    assert_eq!(records.len(), 2);
    for (record, context) in records.iter().zip([&untrusted, &trusted]) {
        assert_eq!(record.address_type, 3);
        assert_eq!(record.host, "api.example.com");
        assert_eq!(record.port, 443);
        assert_eq!(
            (record.user.clone(), record.password.clone()),
            context.credentials(&id)
        );
    }

    // An independently reachable destination must never replace a missing proxy.
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", destination.local_addr().unwrap());
    let missing = NetworkContext::new(NetworkPolicy {
        socks_endpoint: Some(SocksEndpoint::Unix(dir.path().join("missing"))),
        ..policy
    })
    .unwrap();
    assert!(
        missing
            .http(&id, &url, Duration::from_secs(2))
            .unwrap()
            .get(url)
            .send()
            .await
            .is_err()
    );
    assert_eq!(
        destination.into_std().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn compatibility_flags_are_independent_and_cannot_reuse_permissive_connections() {
    for (versions, alpn, permissive, expected) in [
        (
            vec![&rustls::version::TLS13],
            vec![b"http/1.1".as_slice()],
            HttpPolicy {
                allow_http1: true,
                allow_tls12: false,
            },
            reqwest::Version::HTTP_11,
        ),
        (
            vec![&rustls::version::TLS12],
            vec![b"h2".as_slice()],
            HttpPolicy {
                allow_http1: false,
                allow_tls12: true,
            },
            reqwest::Version::HTTP_2,
        ),
    ] {
        let (address, server) = crate::test_tls::serve_with(
            axum::Router::new().fallback(|| async { "ok" }),
            &versions,
            &alpn,
        )
        .await;
        let socks = Socks::start(
            BTreeMap::from([("api.example.com".into(), address)]),
            Fault::None,
        )
        .await;
        let ctx = context(&socks);
        let legacy = client(&ctx, &wallet(1), permissive);
        let response = legacy.get("https://api.example.com").send().await.unwrap();
        assert_eq!(response.version(), expected);
        response.bytes().await.unwrap();
        // Same identity/origin/timeout, differing policy: do not reuse the successful connection.
        assert!(
            client(&ctx, &wallet(1), HttpPolicy::default())
                .get("https://api.example.com")
                .send()
                .await
                .is_err()
        );
        assert_eq!(
            socks.records.lock().unwrap().len(),
            2,
            "one strict attempt; no protocol downgrade retry"
        );
        // The compatible connection is still usable.
        legacy
            .get("https://api.example.com")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(socks.records.lock().unwrap().len(), 2);
        server.abort();
    }
}

#[tokio::test]
async fn http_responses_renew_idle_budget_and_share_one_timeout_policy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                    assert!(request.len() <= 8192);
                }
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                for _ in 0..8 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    if stream.write_all(b"x").await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    let ctx = NetworkContext::new(NetworkPolicy::default()).unwrap();
    let id = IsolationId::discovery(&url).unwrap();
    let budget = Duration::from_millis(500);
    // Scale the idle interval down for this real-socket regression test.
    let download = ctx
        .http_policy(&id, &url, budget, false, HttpPolicy::COMPATIBLE)
        .unwrap();
    let api = ctx
        .http_policy(&id, &url, budget, false, HttpPolicy::COMPATIBLE)
        .unwrap();
    let (download, api) = tokio::join!(
        async { download.get(&url).send().await.unwrap().bytes().await },
        async { api.get(&url).send().await.unwrap().bytes().await },
    );
    assert_eq!(download.unwrap().as_ref(), b"xxxxxxxx");
    assert_eq!(api.unwrap().as_ref(), b"xxxxxxxx");
    assert_eq!(ctx.http.lock().unwrap().len(), 1);
    server.await.unwrap();
}

#[tokio::test]
async fn http_responses_time_out_on_stalled_headers_or_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for headers in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
                assert!(request.len() <= 8192);
            }
            if headers {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nx")
                    .await
                    .unwrap();
            }
            std::future::pending::<()>().await;
        });
        let ctx = NetworkContext::new(NetworkPolicy::default()).unwrap();
        let id = IsolationId::discovery(&url).unwrap();
        let http = ctx
            .http_policy(
                &id,
                &url,
                Duration::from_millis(200),
                false,
                HttpPolicy::COMPATIBLE,
            )
            .unwrap();
        let result = async { http.get(&url).send().await?.bytes().await }.await;
        assert!(result.unwrap_err().is_timeout());
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn evicted_transport_handle_finishes_sibling_http2_streams_without_recreating_cache_entry() {
    let (entered, mut arrivals) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let gate = release.clone();
    let app = axum::Router::new()
        .route("/warm", axum::routing::get(|| async { "warm" }))
        .route(
            "/hold",
            axum::routing::get(move || {
                let (entered, gate) = (entered.clone(), gate.clone());
                async move {
                    entered.send(()).unwrap();
                    gate.acquire().await.unwrap().forget();
                    "held"
                }
            }),
        );
    let (address, server) =
        crate::test_tls::serve_with(app, &[&rustls::version::TLS13], &[b"h2"]).await;
    let socks = Socks::start(
        BTreeMap::from([("api.example.com".into(), address)]),
        Fault::None,
    )
    .await;
    let ctx = context(&socks);
    let owner = wallet(1);
    let handle = ctx
        .http_transport(
            &owner,
            "https://api.example.com",
            Duration::from_secs(3),
            false,
            HttpPolicy::default(),
            SelectionPolicy::Fixed,
        )
        .unwrap();
    let mut held = tokio::task::JoinSet::new();
    for _ in 0..2 {
        let retained = handle.clone();
        held.spawn(async move {
            let response = retained
                .client
                .get("https://api.example.com/hold")
                .send()
                .await
                .unwrap();
            assert_eq!(response.version(), reqwest::Version::HTTP_2);
            assert_eq!(response.text().await.unwrap(), "held");
        });
    }
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(2), arrivals.recv())
            .await
            .unwrap()
            .unwrap();
    }
    for n in 2..=257 {
        let other = IsolationId::evm(&format!("0x{n:040x}")).unwrap();
        ctx.http_transport(
            &other,
            "https://api.example.com",
            Duration::from_secs(3),
            false,
            HttpPolicy::default(),
            SelectionPolicy::Fixed,
        )
        .unwrap();
    }
    assert!(!ctx.http.lock().unwrap().keys().any(|k| k.identity == owner));
    let after_eviction = handle
        .client
        .get("https://api.example.com/warm")
        .send()
        .await
        .unwrap();
    assert_eq!(after_eviction.version(), reqwest::Version::HTTP_2);
    assert_eq!(after_eviction.text().await.unwrap(), "warm");
    release.add_permits(2);
    while let Some(joined) = held.join_next().await {
        joined.unwrap();
    }
    assert!(!ctx.http.lock().unwrap().keys().any(|k| k.identity == owner));
    let records = socks.records.lock().unwrap().clone();
    assert_eq!(records.len(), 1);
    assert_eq!(
        (records[0].user.clone(), records[0].password.clone()),
        ctx.credentials(&owner)
    );
    server.abort();
}

#[tokio::test]
async fn participating_candidates_use_distinct_socks_pools_and_promote_without_interrupting_held_streams()
 {
    let (entered, mut arrivals) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let gate = release.clone();
    let app = axum::Router::new()
        .route("/warm", axum::routing::get(|| async { "warm" }))
        .route(
            "/hold",
            axum::routing::get(move || {
                let (entered, gate) = (entered.clone(), gate.clone());
                async move {
                    entered.send(()).unwrap();
                    gate.acquire().await.unwrap().forget();
                    "held"
                }
            }),
        );
    let (address, server) =
        crate::test_tls::serve_with(app, &[&rustls::version::TLS13], &[b"h2"]).await;
    let socks = Socks::start(
        BTreeMap::from([("api.example.com".into(), address)]),
        Fault::None,
    )
    .await;
    let ctx = context(&socks);
    let owner = wallet(1);
    let selected = ctx
        .http_participating(
            &owner,
            "https://api.example.com",
            Duration::from_secs(3),
            false,
            HttpPolicy::default(),
        )
        .unwrap();
    assert_eq!(selected.identity, owner);
    assert_ne!(selected.scope, owner);

    let retained_selected = selected.clone();
    let held_stream = tokio::spawn(async move {
        let response = retained_selected
            .client
            .get("https://api.example.com/hold")
            .send()
            .await
            .unwrap();
        assert_eq!(response.version(), reqwest::Version::HTTP_2);
        assert_eq!(response.text().await.unwrap(), "held");
    });
    tokio::time::timeout(Duration::from_secs(2), arrivals.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(socks.records.lock().unwrap().len(), 1);

    // Cloning the client reuses the same physical HTTP/2 + SOCKS connection.
    let cloned_client = selected.client.clone();
    assert_eq!(
        cloned_client
            .get("https://api.example.com/warm")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "warm"
    );
    assert_eq!(socks.records.lock().unwrap().len(), 1);

    // Two private candidates have distinct auth and physical pools without replacing selected.
    let cand1 = ctx.http_candidate(&selected).unwrap();
    let cand2 = ctx.http_candidate(&selected).unwrap();
    assert!(Arc::ptr_eq(
        &ctx.http_participating(
            &owner,
            "https://api.example.com",
            Duration::from_secs(3),
            false,
            HttpPolicy::default(),
        )
        .unwrap(),
        &selected
    ));

    for cand in [&cand1, &cand2] {
        let resp = cand
            .client
            .get("https://api.example.com/warm")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.version(), reqwest::Version::HTTP_2);
        assert_eq!(resp.text().await.unwrap(), "warm");
    }

    let records = socks.records.lock().unwrap().clone();
    assert_eq!(records.len(), 3);
    for (rec, handle) in records.iter().zip([&selected, &cand1, &cand2]) {
        assert_eq!(rec.address_type, 3);
        assert_eq!(
            (rec.user.clone(), rec.password.clone()),
            ctx.credentials(&handle.scope)
        );
        assert_ne!(
            (rec.user.clone(), rec.password.clone()),
            ctx.credentials(&owner)
        );
    }

    // Promote cand2; lost promotion race from cand1 cannot overwrite it.
    assert!(ctx.promote_http(&selected, &cand2));
    assert!(!ctx.promote_http(&selected, &cand1));
    let winner = ctx
        .http_participating(
            &owner,
            "https://api.example.com",
            Duration::from_secs(3),
            false,
            HttpPolicy::default(),
        )
        .unwrap();
    assert!(Arc::ptr_eq(&winner, &cand2));

    // Later acquisitions reuse the promoted winner's pool; old retained handles remain usable.
    for retained in [&winner, &selected, &cand1] {
        assert_eq!(
            retained
                .client
                .get("https://api.example.com/warm")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "warm"
        );
    }
    assert_eq!(socks.records.lock().unwrap().len(), 3);

    release.add_permits(1);
    held_stream.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn outbound_requests_do_not_advertise_a_product_user_agent() {
    let app = axum::Router::new().route(
        "/ua",
        axum::routing::get(|headers: axum::http::HeaderMap| async move {
            headers
                .get("user-agent")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("none")
                .to_owned()
        }),
    );
    let (address, server) =
        crate::test_tls::serve_with(app, &[&rustls::version::TLS13], &[b"h2"]).await;
    let socks = Socks::start(
        BTreeMap::from([("api.example.com".into(), address)]),
        Fault::None,
    )
    .await;
    let ctx = context(&socks);
    let response = client(
        &ctx,
        &IsolationId::discovery("https://api.example.com").unwrap(),
        HttpPolicy::default(),
    )
    .get("https://api.example.com/ua")
    .send()
    .await
    .unwrap();
    assert_eq!(response.text().await.unwrap(), "none");
    drop(server);
}
