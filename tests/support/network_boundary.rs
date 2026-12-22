//! Tests inside network.rs so private resolver/trust seams cannot become config.
use super::*;
use crate::test_socks::{Fault, Socks};
use reqwest::dns::Resolve;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::atomic::{AtomicUsize, Ordering},
};
struct Answers(Mutex<VecDeque<Option<Vec<SocketAddr>>>>);
impl Resolve for Answers {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let next = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected DNS lookup");
        Box::pin(async move {
            let addresses = next.ok_or_else(|| std::io::Error::other("fixture DNS failure"))?;
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}
fn answers(items: Vec<Option<Vec<SocketAddr>>>) -> Arc<Answers> {
    Arc::new(Answers(Mutex::new(items.into())))
}
#[tokio::test]
async fn public_resolver_preserves_public_answers_and_rejects_each_rebinding_result() {
    let good = "1.1.1.1:443".parse().unwrap();
    let good6 = "[2606:4700:4700::1111]:443".parse().unwrap();
    let bad = "127.0.0.1:443".parse().unwrap();
    let bad6 = "[::1]:443".parse().unwrap();
    let lookup = answers(vec![
        Some(vec![good, good6]),
        Some(vec![good, bad]),
        Some(vec![good6, bad6]),
        Some(vec![bad]),
        Some(vec![]),
        None,
    ]);
    let resolver = PublicResolver { lookup };
    let name = || "api.example.com".parse::<reqwest::dns::Name>().unwrap();
    assert_eq!(
        resolver.resolve(name()).await.unwrap().collect::<Vec<_>>(),
        vec![good, good6]
    );
    for _ in 0..5 {
        assert!(resolver.resolve(name()).await.is_err());
    }
    // The real system lookup, using the OS localhost mapping, also passes through
    // the validator. This requires no public DNS or remote connection.
    assert!(
        PublicResolver::default()
            .resolve("localhost".parse().unwrap())
            .await
            .is_err()
    );
}
#[tokio::test]
async fn direct_public_client_uses_guarded_resolver_and_separate_cache_entries() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let (address, server) = crate::test_tls::serve(axum::Router::new().fallback(move || {
        let h = h.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            "unexpected"
        }
    }))
    .await;
    let mut ctx = NetworkContext::new(NetworkPolicy::default())
        .unwrap()
        .with_test_root(crate::test_tls::CA);
    let dns = answers(vec![
        Some(vec![address]),
        Some(vec!["1.1.1.1:443".parse().unwrap(), address]),
    ]);
    ctx.test_dns = Some(dns.clone());
    let url = "https://api.example.com/";
    let id = IsolationId::discovery(url).unwrap();
    let _trusted = ctx.http(&id, url, Duration::from_secs(2)).unwrap();
    let public = ctx
        .http_policy(
            &id,
            url,
            Duration::from_secs(2),
            true,
            HttpPolicy::COMPATIBLE,
        )
        .unwrap();
    assert_eq!(
        ctx.http.lock().unwrap().len(),
        2,
        "public guard is part of cache identity"
    );
    for _ in 0..2 {
        assert!(public.get(url).send().await.is_err());
    }
    assert!(dns.0.lock().unwrap().is_empty());
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    server.abort();
}
#[tokio::test]
async fn http_and_grpc_keep_tls_verification_through_socks() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let (address, server) = crate::test_tls::serve(axum::Router::new().fallback(move || {
        let h = h.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            (
                [("content-type", "application/grpc"), ("grpc-status", "0")],
                vec![0u8, 0, 0, 0, 2, 16, 1],
            )
        }
    }))
    .await;
    let proxy = Socks::start(
        BTreeMap::from([
            ("grpc.example.com".into(), address),
            ("wrong.invalid".into(), address),
        ]),
        Fault::None,
    )
    .await;
    let policy = NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(proxy.address.into()),
        connect_timeout_seconds: Some(1),
        ..Default::default()
    };
    let identity = IsolationId::treasury("fixture");
    for (trust, url) in [
        (false, "https://grpc.example.com"),
        (true, "https://wrong.invalid"),
    ] {
        let mut ctx = NetworkContext::new(policy.clone()).unwrap();
        if trust {
            ctx = ctx.with_trusted_roots([crate::test_tls::CA]).unwrap();
        }
        assert!(
            ctx.http(&identity, url, Duration::from_secs(2))
                .unwrap()
                .get(url)
                .send()
                .await
                .is_err()
        );
        assert!(ctx.grpc(&identity, url).await.is_err());
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "failed TLS reached an application handler"
    );
    let ctx = NetworkContext::new(policy)
        .unwrap()
        .with_trusted_roots([crate::test_tls::CA])
        .unwrap();
    assert!(
        ctx.http(
            &identity,
            "https://grpc.example.com",
            Duration::from_secs(2)
        )
        .unwrap()
        .get("https://grpc.example.com")
        .send()
        .await
        .unwrap()
        .status()
        .is_success()
    );
    {
        use zingo_netutils::{
            Indexer,
            lightwallet_protocol::{BlockId, BlockRange},
        };
        let mut client = ctx
            .grpc(&identity, "https://grpc.example.com")
            .await
            .unwrap();
        let mut stream = client
            .get_block_range(
                BlockRange {
                    pool_types: vec![],
                    start: Some(BlockId {
                        height: 1,
                        hash: vec![],
                    }),
                    end: Some(BlockId {
                        height: 1,
                        hash: vec![],
                    }),
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(stream.message().await.unwrap().unwrap().height, 1);
    }
    assert!(
        hits.load(Ordering::SeqCst) > 0,
        "positive TLS control never reached server"
    );
    assert!(
        proxy
            .records
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.address_type == 3
                && (r.user.clone(), r.password.clone()) == ctx.credentials(&identity))
    );
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn http_and_grpc_keep_tls_over_unix_socks() {
    let (address, server) = crate::test_tls::serve(axum::Router::new().fallback(|| async {
        (
            [("content-type", "application/grpc"), ("grpc-status", "0")],
            vec![0u8, 0, 0, 0, 2, 16, 1],
        )
    }))
    .await;
    let dir = tempfile::Builder::new()
        .prefix("x402socks")
        .tempdir_in("/tmp")
        .unwrap();
    let path = dir.path().join("s");
    let proxy = Socks::start_unix(
        BTreeMap::from([("grpc.example.com".into(), address)]),
        Fault::None,
        &path,
    )
    .await;
    let ctx = NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(format!("unix:{}", path.display()).parse().unwrap()),
        connect_timeout_seconds: Some(1),
        ..Default::default()
    })
    .unwrap()
    .with_trusted_roots([crate::test_tls::CA])
    .unwrap();
    let identity = IsolationId::treasury("unix-tls");
    assert!(
        ctx.http(
            &identity,
            "https://grpc.example.com",
            Duration::from_secs(2)
        )
        .unwrap()
        .get("https://grpc.example.com")
        .send()
        .await
        .unwrap()
        .status()
        .is_success()
    );
    {
        use zingo_netutils::{
            Indexer,
            lightwallet_protocol::{BlockId, BlockRange},
        };
        let mut client = ctx
            .grpc(&identity, "https://grpc.example.com")
            .await
            .unwrap();
        let mut stream = client
            .get_block_range(
                BlockRange {
                    pool_types: vec![],
                    start: Some(BlockId {
                        height: 1,
                        hash: vec![],
                    }),
                    end: Some(BlockId {
                        height: 1,
                        hash: vec![],
                    }),
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(stream.message().await.unwrap().unwrap().height, 1);
    }
    assert!(
        proxy
            .records
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.address_type == 3
                && r.host == "grpc.example.com"
                && (r.user.clone(), r.password.clone()) == ctx.credentials(&identity))
    );
    server.abort();
}

#[tokio::test]
async fn socks_failures_never_reach_a_direct_http_or_grpc_target() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().fallback(move || {
                let h = h.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    "ok"
                }
            }),
        )
        .await
        .unwrap();
    });
    let url = format!("http://{address}/");
    let id = IsolationId::treasury("no-fallback");
    for fault in [Fault::NoAuth, Fault::BadAuth, Fault::Refuse, Fault::Stall] {
        let proxy = Socks::start(BTreeMap::new(), fault).await;
        let ctx = NetworkContext::new(NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some(proxy.address.into()),
            connect_timeout_seconds: Some(1),
            ..Default::default()
        })
        .unwrap();
        assert!(
            ctx.http(&id, &url, Duration::from_secs(2))
                .unwrap()
                .get(&url)
                .send()
                .await
                .is_err()
        );
        assert!(ctx.grpc(&id, &url).await.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
    let direct = NetworkContext::new(NetworkPolicy::default()).unwrap();
    assert_eq!(
        direct
            .http(&id, &url, Duration::from_secs(2))
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "direct control must be reachable"
    );
    server.abort();
}

#[tokio::test]
async fn interrupted_http_body_is_not_retried() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let c = connections.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            c.fetch_add(1, Ordering::SeqCst);
            let mut request = [0u8; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial",
                )
                .await
                .unwrap();
        }
    });
    let proxy = Socks::start(
        BTreeMap::from([("body.example.com".into(), address)]),
        Fault::None,
    )
    .await;
    let ctx = NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(proxy.address.into()),
        ..Default::default()
    })
    .unwrap();
    let url = "http://body.example.com/";
    let response = ctx
        .discovery(url, Duration::from_secs(2))
        .unwrap()
        .get(url)
        .send()
        .await
        .unwrap();
    assert!(response.text().await.is_err());
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    assert_eq!(proxy.records.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_eviction_release_and_runtime_recreation_keep_live_channels_usable() {
    use zingo_netutils::{
        Indexer,
        lightwallet_protocol::{BlockId, BlockRange},
    };
    async fn read(mut client: crate::network::GrpcIndexer) {
        let mut stream = client
            .get_block_range(
                BlockRange {
                    pool_types: vec![],
                    start: Some(BlockId {
                        height: 1,
                        hash: vec![],
                    }),
                    end: Some(BlockId {
                        height: 1,
                        hash: vec![],
                    }),
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(stream.message().await.unwrap().unwrap().height, 1);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().fallback(|| async {
                (
                    [("content-type", "application/grpc"), ("grpc-status", "0")],
                    vec![0u8, 0, 0, 0, 2, 16, 1],
                )
            }),
        )
        .await
        .unwrap();
    });
    let socks = Socks::start(
        BTreeMap::from([("grpc.invalid".into(), address)]),
        Fault::None,
    )
    .await;
    let ctx = Arc::new(
        NetworkContext::new(NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some(socks.address.into()),
            ..Default::default()
        })
        .unwrap(),
    );
    let id = IsolationId::treasury("retained");
    let url = "http://grpc.invalid:1234";
    let retained = ctx.grpc(&id, url).await.unwrap();
    read(retained.clone()).await;
    read(ctx.grpc(&id, url).await.unwrap()).await;
    assert_eq!(socks.records.lock().unwrap().len(), 1);
    // Populate cache ownership with channel clones, avoiding hundreds of unrelated
    // sockets. The real factory's next insertion must exercise its eviction path.
    {
        let mut cache = ctx.grpc.lock().await;
        for n in 0..255 {
            cache.insert(
                (
                    tokio::runtime::Handle::current().id(),
                    IsolationId::treasury(&format!("cache-{n}")),
                    url.into(),
                ),
                CachedClient::new(retained.clone()),
            );
        }
    }
    read(
        ctx.grpc(&IsolationId::treasury("trigger"), url)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(ctx.grpc.lock().await.len(), 256);
    read(retained.clone()).await;
    assert_eq!(socks.records.lock().unwrap().len(), 2);
    read(ctx.grpc(&id, url).await.unwrap()).await;
    assert_eq!(socks.records.lock().unwrap().len(), 3);
    ctx.release_grpc(&id).await;
    read(retained).await;
    read(ctx.grpc(&id, url).await.unwrap()).await;
    assert_eq!(socks.records.lock().unwrap().len(), 4);
    for expected in [5, 6] {
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let id = IsolationId::treasury("retained");
                for _ in 0..2 {
                    read(ctx.grpc(&id, url).await.unwrap()).await;
                }
                ctx.release_grpc(&id).await;
            });
        })
        .await
        .unwrap();
        assert_eq!(socks.records.lock().unwrap().len(), expected);
    }
    let credentials = ctx.credentials(&id);
    for (n, record) in socks.records.lock().unwrap().iter().enumerate() {
        if n != 1 {
            assert_eq!(
                (&record.user, &record.password),
                (&credentials.0, &credentials.1)
            );
        }
    }
    server.abort();
}

#[tokio::test]
async fn oversized_protobuf_unary_warns_with_safe_status_code() {
    use tracing::instrument::WithSubscriber;
    use zingo_netutils::Indexer;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/PRIVATE_PATH?key=PRIVATE_KEY",
        listener.local_addr().unwrap()
    );
    let app = axum::Router::new().fallback(|| async {
        // The gRPC frame declares one byte beyond Tonic's inherited 4 MiB
        // receive bound. Rejection needs no oversized allocation or body.
        (
            [("content-type", "application/grpc")],
            vec![0u8, 0, 64, 0, 1],
        )
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let context = NetworkContext::new(NetworkPolicy::default()).unwrap();
    let mut client = context.grpc(&IsolationId::bootstrap(), &url).await.unwrap();
    let logs = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.reopen().unwrap())
        .finish();
    let error = client
        .get_latest_block(Duration::from_secs(2))
        .with_subscriber(subscriber)
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::OutOfRange);
    let text = std::fs::read_to_string(logs.path()).unwrap();
    assert!(
        text.contains("WARN") && text.contains("grpc_code=11"),
        "{text}"
    );
    assert!(
        !text.contains("PRIVATE_") && !text.contains("decoded message length"),
        "{text}"
    );
    server.abort();
}

#[tokio::test]
async fn trust_roots_cannot_change_after_transport_creation() {
    let context = NetworkContext::new(Default::default()).unwrap();
    let _transport = context
        .http(&IsolationId::bootstrap(), "https://localhost", None)
        .unwrap();
    assert!(context.with_trusted_roots([crate::test_tls::CA]).is_err());
    let context = NetworkContext::new(Default::default()).unwrap();
    assert!(
        context
            .with_trusted_roots([b"invalid certificate".as_slice()])
            .is_err()
    );
}

#[test]
fn configured_trust_files_require_absolute_paths_and_snapshot_public_certificates() {
    let relative = NetworkPolicy {
        trusted_ca_files: vec!["fixture-ca.pem".into()],
        ..Default::default()
    };
    assert!(relative.validate().is_err());
    assert!(
        serde_json::to_value(NetworkPolicy::default())
            .unwrap()
            .get("trusted_ca_files")
            .is_none()
    );
    let parsed: NetworkConfig =
        toml::from_str("[network]\ntrusted_ca_files=['relative.pem']\n").unwrap();
    assert!(parsed.network.validate().is_err());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private-path.pem");
    let policy = NetworkPolicy {
        trusted_ca_files: vec![path.clone()],
        ..Default::default()
    };
    assert_eq!(
        policy.inspection()["trusted_ca_files"][0],
        path.to_str().unwrap()
    );
    assert!(
        NetworkPolicy::default()
            .inspection()
            .get("trusted_ca_files")
            .is_none()
    );
    let missing = NetworkContext::new(policy.clone())
        .err()
        .unwrap()
        .to_string();
    assert!(missing.contains("NotFound") && !missing.contains("private-path"));
    std::fs::write(&path, crate::test_tls::CA).unwrap();
    let context = NetworkContext::new(policy.clone()).unwrap();
    std::fs::write(&path, b"private credential text").unwrap();
    assert_eq!(context.trusted_roots, vec![crate::test_tls::CA.to_vec()]);
    let malformed = NetworkContext::new(policy.clone())
        .err()
        .unwrap()
        .to_string();
    assert_eq!(malformed, "invalid configured trust certificate");
    std::fs::write(
        &path,
        b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    assert_eq!(
        NetworkContext::new(policy).err().unwrap().to_string(),
        "invalid configured trust certificate"
    );
}
