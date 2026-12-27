#[path = "support/ports.rs"]
mod ports;
#[path = "support/socks.rs"]
mod socks;
use socks::{Fault, Socks};
use std::{collections::BTreeMap, time::Duration};
use x402_treazury::network::{IsolationId, Mode, NetworkContext, NetworkPolicy, SocksAuth};
fn policy(proxy: &Socks) -> NetworkPolicy {
    NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(proxy.address.into()),
        connect_timeout_seconds: Some(1),
        ..Default::default()
    }
}
async fn origin() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(|| async { "ok" });
    (
        address,
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }),
    )
}
#[test]
fn deterministic_tokens_and_strict_policy() {
    assert_eq!(
        NetworkPolicy::default().inspection()["connect_timeout_seconds"],
        15
    );
    assert_eq!(
        NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some("127.0.0.1:9150".parse().unwrap()),
            ..Default::default()
        }
        .inspection()["connect_timeout_seconds"],
        120
    );
    let a = IsolationId::evm("0x00000000000000000000000000000000000000aA").unwrap();
    let b = IsolationId::evm("0x00000000000000000000000000000000000000aa").unwrap();
    assert_eq!(a, b);
    assert_eq!(
        a.token("x402_treazury"),
        "7b2faaafb15df0e25569ca52f583da2dcd955ac2f50ca4344027ec22d0c01bb9"
    );
    assert_ne!(a.token("x"), a.token("y"));
    assert_ne!(
        a,
        IsolationId::treasury("0x00000000000000000000000000000000000000aa")
    );
    assert_ne!(IsolationId::bootstrap(), IsolationId::bootstrap());
    assert_eq!(
        IsolationId::discovery("https://EXAMPLE.com/a?secret=1").unwrap(),
        IsolationId::discovery("https://example.com:443/b").unwrap()
    );
    assert!(
        NetworkPolicy {
            mode: Mode::Tor,
            ..Default::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        NetworkPolicy {
            socks_endpoint: Some("127.0.0.1:9150".parse().unwrap()),
            ..Default::default()
        }
        .validate()
        .is_err()
    );
    for endpoint in [
        "1.1.1.1:9150",
        "[2001:db8::1]:9150",
        "tor:9150",
        "tor.local:9050",
        "unix:9050",
    ] {
        let policy = NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some(endpoint.parse().unwrap()),
            ..Default::default()
        };
        policy.validate().unwrap();
        assert_eq!(policy.inspection()["socks_endpoint"], endpoint);
    }
    #[cfg(unix)]
    {
        let endpoint = "unix:/run/tor/socks";
        let policy = NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some(endpoint.parse().unwrap()),
            ..Default::default()
        };
        policy.validate().unwrap();
        assert_eq!(policy.inspection()["socks_endpoint"], endpoint);
        assert!(
            NetworkPolicy {
                mode: Mode::Tor,
                socks_endpoint: Some(x402_treazury::network::SocksEndpoint::Unix(
                    "relative".into()
                )),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
    for endpoint in [
        "127.0.0.1:0",
        "tor",
        "tor:",
        "",
        "tor:70000",
        "a/b:9150",
        "unix:",
        "unix:relative/path",
    ] {
        assert!(
            endpoint
                .parse::<x402_treazury::network::SocksEndpoint>()
                .is_err(),
            "{endpoint}"
        );
    }
    assert!(
        NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some(
                "127.0.0.1:0"
                    .parse::<std::net::SocketAddr>()
                    .unwrap()
                    .into()
            ),
            ..Default::default()
        }
        .validate()
        .is_err()
    );
}
#[tokio::test]
async fn http_remote_dns_credentials_reuse_and_separation() {
    let (address, server) = origin().await;
    let proxy = Socks::start(
        BTreeMap::from([("unresolvable.invalid".into(), address)]),
        Fault::None,
    )
    .await;
    let context = NetworkContext::new(policy(&proxy)).unwrap();
    let a = IsolationId::evm("0x0000000000000000000000000000000000000001").unwrap();
    let b = IsolationId::evm("0x0000000000000000000000000000000000000002").unwrap();
    for id in [&a, &a, &b] {
        let client = context
            .http(id, "http://unresolvable.invalid/", Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            client
                .get("http://unresolvable.invalid/")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "ok"
        );
    }
    let records = proxy.records.lock().unwrap();
    assert_eq!(records.len(), 2, "same identity must reuse its connection");
    for (record, id) in records.iter().zip([&a, &b]) {
        assert_eq!(record.address_type, 3);
        assert_eq!(record.host, "unresolvable.invalid");
        assert_eq!(
            (record.user.clone(), record.password.clone()),
            context.credentials(id)
        );
    }
    assert_ne!(records[0].password, records[1].password);
    server.abort();
}
#[tokio::test]
async fn network_name_socks_endpoint_resolves_and_connects() {
    let (address, server) = origin().await;
    let proxy = Socks::start(
        BTreeMap::from([("service.invalid".into(), address)]),
        Fault::None,
    )
    .await;
    let context = NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(
            format!("localhost:{}", proxy.address.port())
                .parse()
                .unwrap(),
        ),
        connect_timeout_seconds: Some(2),
        ..Default::default()
    })
    .unwrap();
    let id = IsolationId::evm("0x0000000000000000000000000000000000000003").unwrap();
    let url = "http://service.invalid/";
    assert_eq!(
        context
            .http(&id, url, Duration::from_secs(2))
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
    server.abort();
}
#[cfg(unix)]
#[tokio::test]
async fn unix_socks_endpoint_resolves_remote_dns_and_connects() {
    let (address, server) = origin().await;
    let dir = tempfile::Builder::new()
        .prefix("x402socks")
        .tempdir_in("/tmp")
        .unwrap();
    let path = dir.path().join("s");
    let proxy = Socks::start_unix(
        BTreeMap::from([("service.invalid".into(), address)]),
        Fault::None,
        &path,
    )
    .await;
    let context = NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(format!("unix:{}", path.display()).parse().unwrap()),
        connect_timeout_seconds: Some(2),
        ..Default::default()
    })
    .unwrap();
    let id = IsolationId::evm("0x0000000000000000000000000000000000000004").unwrap();
    let url = "http://service.invalid/";
    assert_eq!(
        context
            .http(&id, url, Duration::from_secs(2))
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
    let records = proxy.records.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].host, "service.invalid");
    assert_eq!(records[0].address_type, 3);
    assert_eq!(
        (records[0].user.clone(), records[0].password.clone()),
        context.credentials(&id)
    );
    drop(records);
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socks_endpoint_routes_grpc_without_direct_fallback() {
    use zl_netutils::lightwallet_protocol::{BlockId, BlockRange};
    let (addr, server) = two_block_server().await;
    let dir = tempfile::Builder::new()
        .prefix("x402socks")
        .tempdir_in("/tmp")
        .unwrap();
    let path = dir.path().join("s");
    let proxy = Socks::start_unix(
        BTreeMap::from([("grpc.invalid".into(), addr)]),
        Fault::None,
        &path,
    )
    .await;
    let context = NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(format!("unix:{}", path.display()).parse().unwrap()),
        connect_timeout_seconds: Some(2),
        ..Default::default()
    })
    .unwrap();
    let id = IsolationId::treasury("unix");
    let mut client = context.grpc(&id, "http://grpc.invalid:1234").await.unwrap();
    let mut stream = client
        .get_block_range(
            BlockRange {
                pool_types: vec![],
                start: Some(BlockId {
                    height: 1,
                    hash: vec![],
                }),
                end: Some(BlockId {
                    height: 2,
                    hash: vec![],
                }),
            },
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(stream.message().await.unwrap().unwrap().height, 1);
    assert_eq!(stream.message().await.unwrap().unwrap().height, 2);
    let records = proxy.records.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].host, "grpc.invalid");
    assert_eq!(records[0].address_type, 3);
    drop(records);
    server.abort();
}

#[tokio::test]
async fn auth_downgrades_refusals_and_timeouts_never_go_direct() {
    let (address, server) = origin().await;
    for fault in [Fault::NoAuth, Fault::BadAuth, Fault::Refuse, Fault::Stall] {
        let proxy = Socks::start(BTreeMap::new(), fault).await;
        let ctx = NetworkContext::new(policy(&proxy)).unwrap();
        let url = format!("http://{address}/");
        assert!(
            ctx.discovery(&url, Duration::from_secs(2))
                .unwrap()
                .get(&url)
                .send()
                .await
                .is_err()
        );
        assert!(
            ctx.grpc(&IsolationId::treasury("failure-test"), &url)
                .await
                .is_err()
        );
    }
    let closed_proxy = ports::non_ephemeral_address().await;
    let ctx = NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(closed_proxy.into()),
        connect_timeout_seconds: Some(1),
        ..Default::default()
    })
    .unwrap();
    let url = format!("http://{address}/");
    assert!(
        ctx.discovery(&url, Duration::from_secs(2))
            .unwrap()
            .get(url)
            .send()
            .await
            .is_err()
    );
    server.abort();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_credentials_eviction_and_runtime_recreation_preserve_inflight_identity() {
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let (e, r) = (entered.clone(), release.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new()
                .route(
                    "/hold",
                    axum::routing::get(move || {
                        let (e, r) = (e.clone(), r.clone());
                        async move {
                            e.notify_one();
                            r.notified().await;
                            "held"
                        }
                    }),
                )
                .route("/fast", axum::routing::get(|| async { "fast" })),
        )
        .await
        .unwrap();
    });
    let proxy = Socks::start(
        BTreeMap::from([("eviction.invalid".into(), address)]),
        Fault::None,
    )
    .await;
    let mut settings = policy(&proxy);
    settings.socks_auth = Some(SocksAuth::Legacy);
    let ctx = std::sync::Arc::new(NetworkContext::new(settings).unwrap());
    let id = IsolationId::treasury("uuid");
    let credentials = ctx.credentials(&id);
    assert_eq!(credentials.0, "x402_treazury");
    let client = ctx
        .http(&id, "http://eviction.invalid", Duration::from_secs(10))
        .unwrap();
    let pending = tokio::spawn(async move {
        client
            .get("http://eviction.invalid/hold")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    // Distinct identities are essential: repeated lookup of one key does not evict.
    for n in 0..260 {
        ctx.http(
            &IsolationId::treasury(&format!("other-{n}")),
            "http://eviction.invalid",
            Duration::from_secs(10),
        )
        .unwrap();
    }
    let client = ctx
        .http(&id, "http://eviction.invalid", Duration::from_secs(10))
        .unwrap();
    assert_eq!(
        client
            .get("http://eviction.invalid/fast")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "fast"
    );
    release.notify_one();
    assert_eq!(pending.await.unwrap(), "held");
    assert_eq!(proxy.records.lock().unwrap().len(), 2);
    for expected in [3, 4] {
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                for _ in 0..2 {
                    let client = ctx
                        .http(
                            &IsolationId::treasury("uuid"),
                            "http://eviction.invalid",
                            Duration::from_secs(5),
                        )
                        .unwrap();
                    assert_eq!(
                        client
                            .get("http://eviction.invalid/fast")
                            .send()
                            .await
                            .unwrap()
                            .text()
                            .await
                            .unwrap(),
                        "fast"
                    );
                }
            });
        })
        .await
        .unwrap();
        assert_eq!(proxy.records.lock().unwrap().len(), expected);
    }
    for record in proxy.records.lock().unwrap().iter() {
        assert_eq!((record.user.clone(), record.password.clone()), credentials);
    }
    server.abort();
}

#[tokio::test]
async fn grpc_remote_dns_authenticated_streaming_and_channel_isolation() {
    use zl_netutils::lightwallet_protocol::{BlockId, BlockRange};
    let (addr, server) = two_block_server().await;
    let proxy = Socks::start(BTreeMap::from([("grpc.invalid".into(), addr)]), Fault::None).await;
    let ctx = NetworkContext::new(policy(&proxy)).unwrap();
    for id in [
        IsolationId::treasury("one"),
        IsolationId::treasury("one"),
        IsolationId::treasury("two"),
    ] {
        let mut client = ctx.grpc(&id, "http://grpc.invalid:1234").await.unwrap();
        let mut stream = client
            .get_block_range(
                BlockRange {
                    pool_types: vec![],
                    start: Some(BlockId {
                        height: 1,
                        hash: vec![],
                    }),
                    end: Some(BlockId {
                        height: 2,
                        hash: vec![],
                    }),
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(stream.message().await.unwrap().unwrap().height, 1);
        assert_eq!(stream.message().await.unwrap().unwrap().height, 2);
    }
    assert_eq!(proxy.records.lock().unwrap().len(), 2);
    assert!(
        proxy
            .records
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.address_type == 3)
    );
    server.abort();
}

#[test]
fn policy_inspection_does_not_connect_or_require_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.toml");
    std::fs::write(
        &source,
        "spec = 'https://unreachable.invalid/openapi.json'\n",
    )
    .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .args(["config", "show", "--provider"])
        .arg(&source)
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["network"]["mode"], "direct");
    assert_eq!(value["network"]["cover_traffic_enabled"], false);
    let policy = dir.path().join("tor.toml");
    std::fs::write(
        &policy,
        "[network]\nmode='tor'\nsocks_endpoint='127.0.0.1:1'\n",
    )
    .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .args(["config", "show", "--provider"])
        .arg(&source)
        .arg("--network-config")
        .arg(&policy)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["network"]["mode"], "tor");
    assert_eq!(value["network"]["cover_traffic_enabled"], true);
    assert_eq!(value["network"]["isolation_namespace"], "x402_treazury");
    assert_eq!(value["network"]["socks_auth"], "tor_extended");
    #[cfg(unix)]
    {
        let unix_policy = dir.path().join("unix.toml");
        std::fs::write(
            &unix_policy,
            "[network]\nmode='tor'\nsocks_endpoint='unix:/run/tor/socks'\n",
        )
        .unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
            .args(["config", "show", "--provider"])
            .arg(&source)
            .arg("--network-config")
            .arg(&unix_policy)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["network"]["socks_endpoint"], "unix:/run/tor/socks");
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .args(["serve", "--config", "missing.toml", "--network-config"])
        .arg(policy)
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[tokio::test]
#[ignore = "requires an explicit live Tor SOCKS endpoint; read-only, no wallet or funds"]
async fn live_tor_unfunded_smoke() {
    live_tor::smoke().await;
}

#[tokio::test]
async fn public_only_tor_uses_remote_dns_and_existing_isolation_without_fallback() {
    let proxy = Socks::start(BTreeMap::new(), Fault::Refuse).await;
    let context = NetworkContext::new(policy(&proxy)).unwrap();
    let url = "https://api.example.com/openapi.json";
    let compatible = x402_treazury::network::HttpPolicy {
        allow_http1: true,
        allow_tls12: true,
    };
    for id in [
        IsolationId::discovery(url).unwrap(),
        IsolationId::evm("0x0000000000000000000000000000000000000001").unwrap(),
    ] {
        let client = context
            .http_policy(&id, url, Duration::from_secs(2), true, compatible)
            .unwrap();
        assert!(client.get(url).send().await.is_err());
        let records = proxy.records.lock().unwrap();
        let record = records.last().unwrap();
        assert_eq!(record.host, "api.example.com");
        assert_eq!(record.address_type, 3);
        assert_eq!(
            (record.user.clone(), record.password.clone()),
            context.credentials(&id)
        );
    }
    assert_eq!(proxy.records.lock().unwrap().len(), 2);
    assert!(
        context
            .http_policy(
                &IsolationId::bootstrap(),
                "https://127.0.0.1/",
                Duration::from_secs(2),
                true,
                compatible
            )
            .is_err()
    );
}

#[path = "support/live_tor.rs"]
mod live_tor;

#[tokio::test]
#[ignore = "requires the dedicated qualification Tor instance to have stopped"]
async fn live_tor_proxy_unavailable() {
    live_tor::unavailable().await;
}

#[test]
#[ignore = "requires external loopback control listeners and explicit sandbox expectations"]
fn live_tor_egress_controls() {
    live_tor::egress_controls();
}

#[test]
#[ignore = "requires the external confined listener qualification observer"]
fn live_tor_inbound_listeners() {
    use std::io::{Read, Write};
    let listeners: Vec<_> = std::env::var("TOR_MCP_PORTS")
        .expect("set TOR_MCP_PORTS")
        .split(',')
        .map(|p| std::net::TcpListener::bind(("127.0.0.1", p.parse::<u16>().unwrap())).unwrap())
        .collect();
    assert!(!listeners.is_empty());
    for listener in listeners {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut data = [0; 13];
        stream.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"qualification");
        stream.write_all(b"accepted").unwrap();
    }
}

#[test]
fn direct_and_tor_share_read_timeout_defaults_and_overrides() {
    let configured: NetworkPolicy = toml::from_str("read_timeout_seconds=240").unwrap();
    assert_eq!(configured.read_timeout_seconds, Some(240));
    assert!(
        toml::from_str::<NetworkPolicy>("read_timeout_seconds=240\nmisspelled_setting=true")
            .is_err()
    );
    for policy in [
        NetworkPolicy::default(),
        NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some("127.0.0.1:9150".parse().unwrap()),
            ..Default::default()
        },
    ] {
        let ctx = NetworkContext::new(policy.clone()).unwrap();
        assert_eq!(ctx.read_timeout(None), Duration::from_secs(60));
        assert_eq!(
            ctx.read_timeout(Duration::from_millis(50)),
            Duration::from_millis(50)
        );
        assert_eq!(policy.inspection()["read_timeout_seconds"], 60);
        for value in [1, 60, 600] {
            let ctx = NetworkContext::new(NetworkPolicy {
                read_timeout_seconds: Some(value),
                ..policy.clone()
            })
            .unwrap();
            assert_eq!(ctx.read_timeout(None), Duration::from_secs(value));
        }
        for value in [0, 86401] {
            assert!(
                NetworkContext::new(NetworkPolicy {
                    read_timeout_seconds: Some(value),
                    ..policy.clone()
                })
                .is_err()
            );
        }
    }
}

#[tokio::test]
async fn tor_read_inactivity_covers_headers_and_body() {
    use axum::{body::Body, response::Response, routing::get};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route(
            "/headers",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                "ok"
            }),
        )
        .route(
            "/body",
            get(|| async {
                Response::new(Body::from_stream(futures_util::stream::once(async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok::<_, std::io::Error>("ok")
                })))
            }),
        )
        .route(
            "/stream",
            get(|| async {
                Response::new(Body::from_stream(futures_util::stream::unfold(
                    0,
                    |n| async move {
                        if n == 6 {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        Some((Ok::<_, std::io::Error>("x"), n + 1))
                    },
                )))
            }),
        )
        .route(
            "/stalled",
            get(|| async {
                Response::new(Body::from_stream(futures_util::stream::pending::<
                    Result<&'static str, std::io::Error>,
                >()))
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let proxy = Socks::start(
        BTreeMap::from([("budgets.invalid".into(), address)]),
        Fault::None,
    )
    .await;
    let ctx = NetworkContext::new(NetworkPolicy {
        read_timeout_seconds: Some(1),
        ..policy(&proxy)
    })
    .unwrap();
    let http = ctx.discovery("http://budgets.invalid", None).unwrap();
    for path in ["headers", "body"] {
        let body = http
            .get(format!("http://budgets.invalid/{path}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "ok");
    }
    let started = std::time::Instant::now();
    assert_eq!(
        http.get("http://budgets.invalid/stream")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "xxxxxx"
    );
    assert!(started.elapsed() > Duration::from_secs(1));
    let response = http
        .get("http://budgets.invalid/stalled")
        .send()
        .await
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(3), response.text())
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.is_timeout(), "{error}");
    let direct = NetworkContext::new(NetworkPolicy::default()).unwrap();
    let url = format!("http://{address}/headers");
    assert!(
        direct
            .discovery(&url, Duration::from_millis(20))
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap_err()
            .is_timeout()
    );
    assert!(
        proxy
            .records
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.host == "budgets.invalid")
    );
    server.abort();
}

#[tokio::test]
async fn grpc_progress_is_per_response_and_ignores_legacy_total_deadlines() {
    use axum::body::Bytes;
    use zl_netutils::lightwallet_protocol::{BlockId, TxFilter};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut connection = h2::server::handshake(socket).await.unwrap();
                while let Some(Ok((request, mut respond))) = connection.accept().await {
                    assert!(!request.headers().contains_key("grpc-timeout"));
                    tokio::spawn(async move {
                        if request.uri().path().ends_with("GetLightdInfo") {
                            // Silent headers must expire even while another RPC progresses.
                            tokio::time::sleep(Duration::from_secs(35)).await;
                            return;
                        }
                        let response = axum::http::Response::builder()
                            .header("content-type", "application/grpc")
                            .body(())
                            .unwrap();
                        let mut send = respond.send_response(response, false).unwrap();
                        if request.uri().path().ends_with("GetBlock") {
                            send.send_data(Bytes::from_static(&[0, 0]), false).unwrap();
                            tokio::time::sleep(Duration::from_secs(35)).await;
                            return;
                        }
                        // RawTransaction.data: 30,000 bytes in one protobuf message.
                        // Its complete message takes >20s, but each DATA gap is <1s.
                        let mut bytes = vec![0, 0, 0, 117, 52, 10, 176, 234, 1];
                        bytes.resize(30009, 7);
                        for chunk in bytes.chunks(500) {
                            if send
                                .send_data(Bytes::copy_from_slice(chunk), false)
                                .is_err()
                            {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(350)).await;
                        }
                        let mut trailers = axum::http::HeaderMap::new();
                        trailers.insert("grpc-status", "0".parse().unwrap());
                        let _ = send.send_trailers(trailers);
                    });
                }
            });
        }
    });
    let context = NetworkContext::new(NetworkPolicy {
        read_timeout_seconds: Some(1),
        ..Default::default()
    })
    .unwrap();
    let mut active = context
        .grpc(
            &IsolationId::treasury("progress"),
            &format!("http://{address}"),
        )
        .await
        .unwrap();
    let mut headers = active.clone();
    let mut stalled = active.clone();
    let mut streaming = active.clone();
    let work = async {
        let active = active.get_transaction(TxFilter::default(), Duration::from_millis(10));
        let headers = headers.get_lightd_info(Duration::from_secs(30));
        let stalled = stalled.get_block(BlockId::default(), Duration::from_secs(30));
        let streaming = async {
            let mut stream = streaming.get_mempool_stream().await.unwrap();
            assert_eq!(
                stream.message().await.unwrap().unwrap().data,
                vec![7; 30000]
            );
            assert!(stream.message().await.unwrap().is_none());
        };
        let (active, headers, stalled, ()) = tokio::join!(active, headers, stalled, streaming);
        assert_eq!(active.unwrap().data, vec![7; 30000]);
        let headers = headers.unwrap_err();
        assert_eq!(headers.code(), tonic::Code::DeadlineExceeded);
        assert!(headers.message().contains("grpc_headers_inactivity"));
        let stalled = stalled.unwrap_err();
        assert_eq!(stalled.code(), tonic::Code::DeadlineExceeded);
        assert!(stalled.message().contains("grpc_body_inactivity"));
    };
    tokio::time::timeout(Duration::from_secs(35), work)
        .await
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn grpc_reconnect_uses_connection_budget_before_response_inactivity() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::sync::CancellationToken;
    let silent = Arc::new(AtomicBool::new(false));
    let silent_server = silent.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(move || {
        let silent = silent_server.clone();
        async move {
            if silent.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            (
                [("content-type", "application/grpc"), ("grpc-status", "0")],
                vec![0u8; 5],
            )
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let socks = Socks::start(
        BTreeMap::from([("reconnect.invalid".into(), address)]),
        Fault::None,
    )
    .await;
    // Add latency before the second SOCKS handshake, below the configured
    // connection budget but above response inactivity. The first channel is
    // actively closed after one successful call to exercise tonic reconnection.
    let bridge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_address = bridge.local_addr().unwrap();
    let socks_address = socks.address;
    let close_first = CancellationToken::new();
    let closed = Arc::new(tokio::sync::Notify::new());
    let (stop, notice) = (close_first.clone(), closed.clone());
    let bridge_task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        let mut count = 0;
        loop {
            let (mut downstream, _) = bridge.accept().await.unwrap();
            let first = count == 0;
            count += 1;
            let (stop, notice) = (stop.clone(), notice.clone());
            connections.spawn(async move {
                if !first {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                let mut upstream = TcpStream::connect(socks_address).await.unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream) => {},
                    _ = stop.cancelled(), if first => {},
                }
                drop(downstream);
                drop(upstream);
                if first {
                    notice.notify_one();
                }
            });
        }
    });
    let context = NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(proxy_address.into()),
        connect_timeout_seconds: Some(5),
        read_timeout_seconds: Some(1),
        ..Default::default()
    })
    .unwrap();
    let mut client = context
        .grpc(
            &IsolationId::treasury("reconnect"),
            "http://reconnect.invalid:1234",
        )
        .await
        .unwrap();
    client
        .get_lightd_info(Duration::from_millis(10))
        .await
        .unwrap();
    close_first.cancel();
    closed.notified().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = std::time::Instant::now();
    tokio::time::timeout(
        Duration::from_secs(8),
        client.get_lightd_info(Duration::from_millis(10)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(socks.records.lock().unwrap().len(), 2);
    silent.store(true, Ordering::SeqCst);
    let error = tokio::time::timeout(
        Duration::from_secs(3),
        client.get_lightd_info(Duration::from_secs(30)),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
    assert!(error.message().contains("grpc_headers_inactivity"));
    bridge_task.abort();
    server.abort();
}

#[tokio::test]
async fn grpc_stream_capacity_stall_is_bounded_before_dispatch() {
    for tor in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut connection = h2::server::Builder::new()
                .max_concurrent_streams(0)
                .handshake::<_, axum::body::Bytes>(socket)
                .await
                .unwrap();
            assert!(
                connection.accept().await.is_none(),
                "stalled requests must not dispatch"
            );
        });
        let socks = Socks::start(
            BTreeMap::from([("capacity.invalid".into(), address)]),
            Fault::None,
        )
        .await;
        let context = NetworkContext::new(NetworkPolicy {
            mode: if tor { Mode::Tor } else { Mode::Direct },
            socks_endpoint: tor.then_some(socks.address.into()),
            connect_timeout_seconds: Some(1),
            read_timeout_seconds: Some(1),
            ..Default::default()
        })
        .unwrap();
        let url = if tor {
            "http://capacity.invalid:1234".into()
        } else {
            format!("http://{address}")
        };
        let mut client = context
            .grpc(&IsolationId::treasury("capacity"), &url)
            .await
            .unwrap();
        // Let the initial SETTINGS arrive before making an RPC.
        tokio::time::sleep(Duration::from_millis(100)).await;
        for _ in 0..2 {
            let error = tokio::time::timeout(
                Duration::from_secs(3),
                client.get_lightd_info(Duration::from_secs(30)),
            )
            .await
            .expect("readiness must not hang")
            .unwrap_err();
            assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
            assert!(
                error.message().contains("grpc_dispatch_inactivity"),
                "{error}"
            );
        }
        drop(client);
        drop(context);
        assert!(
            !server.is_finished(),
            "zero-capacity origin must receive no RPCs"
        );
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn grpc_queued_timeout_and_cancellation_do_not_dispatch_when_capacity_returns() {
    use axum::{
        body::Bytes,
        http::{HeaderMap, Response},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use zl_netutils::lightwallet_protocol::BlockRange;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    let requests = Arc::new(AtomicUsize::new(0));
    let (done, seen) = (release.clone(), requests.clone());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut connection = h2::server::Builder::new()
            .max_concurrent_streams(1)
            .handshake::<_, Bytes>(socket)
            .await
            .unwrap();
        let mut replies = tokio::task::JoinSet::new();
        while let Some(request) = connection.accept().await {
            let (request, mut respond) = request.unwrap();
            let done = done.clone();
            let seen = seen.clone();
            replies.spawn(async move {
                let streaming = request.uri().path().ends_with("GetBlockRange");
                // A gRPC method cannot execute without its complete protobuf
                // body. HTTP/2 may open a pending stream before noticing reset.
                let mut request_body = request.into_body();
                let mut bytes = Vec::new();
                while let Some(data) = request_body.data().await {
                    let Ok(data) = data else { return };
                    bytes.extend_from_slice(&data);
                }
                assert_eq!(bytes, [0; 5]);
                seen.fetch_add(1, Ordering::SeqCst);
                let mut body = respond
                    .send_response(
                        Response::builder()
                            .header("content-type", "application/grpc")
                            .body(())
                            .unwrap(),
                        false,
                    )
                    .unwrap();
                loop {
                    body.send_data(Bytes::from_static(&[0; 5]), false).unwrap();
                    if !streaming {
                        break;
                    }
                    tokio::select! {
                        _ = done.notified() => break,
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {},
                    }
                }
                let mut trailers = HeaderMap::new();
                trailers.insert("grpc-status", "0".parse().unwrap());
                body.send_trailers(trailers).unwrap();
            });
        }
        while let Some(result) = replies.join_next().await {
            result.unwrap();
        }
    });
    let context = NetworkContext::new(NetworkPolicy {
        connect_timeout_seconds: Some(1),
        read_timeout_seconds: Some(1),
        ..Default::default()
    })
    .unwrap();
    let mut client = context
        .grpc(
            &IsolationId::treasury("queue"),
            &format!("http://{address}"),
        )
        .await
        .unwrap();
    let mut stream = client
        .get_block_range(BlockRange::default(), Duration::from_secs(30))
        .await
        .unwrap();
    let receiving = tokio::spawn(async move { while stream.message().await.unwrap().is_some() {} });
    // One live response occupies the peer's only stream. Its DATA must neither
    // renew a queued call's readiness nor make a cancelled call dispatch later.
    let mut cancelled_client = client.clone();
    let cancelled = tokio::spawn(async move {
        cancelled_client
            .get_lightd_info(Duration::from_secs(30))
            .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancelled.abort();
    assert!(cancelled.await.unwrap_err().is_cancelled());
    let error = tokio::time::timeout(
        Duration::from_secs(3),
        client.get_lightd_info(Duration::from_secs(30)),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        error.message().contains("grpc_dispatch_inactivity"),
        "{error}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), receiving)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(3),
        client.get_lightd_info(Duration::from_secs(30)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "cancelled calls must not reach the provider"
    );
    drop(client);
    drop(context);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();
}

async fn two_block_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(|| async {
        let frames = vec![0, 0, 0, 0, 2, 16, 1, 0, 0, 0, 0, 2, 16, 2];
        (
            [("content-type", "application/grpc"), ("grpc-status", "0")],
            frames,
        )
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, server)
}

#[tokio::test]
async fn grpc_truncated_streams_without_status_classify_as_retryable_lost() {
    use axum::body::Bytes;
    use pepper_sync::{
        SyncClient,
        error::{ServerError, SyncRecoveryObservables},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use zl_netutils::lightwallet_protocol::BlockRange;

    let attempt = Arc::new(AtomicUsize::new(0));
    let server_attempt = attempt.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let server_attempt = server_attempt.clone();
            tokio::spawn(async move {
                let mut connection = h2::server::handshake(socket).await.unwrap();
                while let Some(Ok((_request, mut respond))) = connection.accept().await {
                    let case = server_attempt.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let response = axum::http::Response::builder()
                            .header("content-type", "application/grpc")
                            .body(())
                            .unwrap();
                        let mut send = respond.send_response(response, false).unwrap();
                        match case {
                            // Case 0: one complete CompactBlock protobuf message followed by
                            // clean HTTP/2 END_STREAM without a grpc-status trailer.
                            0 => {
                                send.send_data(Bytes::from_static(&[0, 0, 0, 0, 2, 16, 1]), true)
                                    .unwrap();
                            }
                            // Case 1: partial protobuf frame followed by clean HTTP/2 END_STREAM
                            // without a grpc-status trailer.
                            1 => {
                                send.send_data(Bytes::from_static(&[0, 0, 0, 0, 12, 16, 1]), true)
                                    .unwrap();
                            }
                            // Case 2: complete message followed by a statusless trailers frame
                            // (omitting grpc-status).
                            _ => {
                                send.send_data(Bytes::from_static(&[0, 0, 0, 0, 2, 16, 1]), false)
                                    .unwrap();
                                let mut trailers = axum::http::HeaderMap::new();
                                trailers.insert("x-proxy-note", "cut".parse().unwrap());
                                send.send_trailers(trailers).unwrap();
                            }
                        }
                    });
                }
            });
        }
    });

    let context = NetworkContext::new(NetworkPolicy {
        read_timeout_seconds: Some(5),
        ..Default::default()
    })
    .unwrap();
    let mut client = context
        .grpc(
            &IsolationId::treasury("stream-cut"),
            &format!("http://{address}"),
        )
        .await
        .unwrap();

    // Case 0: first complete block arrives, then stream ends without grpc-status -> Lost.
    let mut stream =
        SyncClient::get_block_range(&mut client, BlockRange::default(), Duration::from_secs(5))
            .await
            .unwrap();
    let first = stream.next().await.unwrap().expect("first block");
    assert_eq!(first.height, 1);
    let err = stream
        .next()
        .await
        .expect_err("missing grpc-status trailer must fail as StreamCut");
    assert!(matches!(err, zl_netutils::IndexerError::Lost(_)), "{err:?}");
    assert_eq!(
        ServerError::RequestFailed(err).recovery_recommendation(),
        SyncRecoveryObservables::MaybeRecoverableServer
    );

    // Case 1: partial protobuf frame followed by EOF without trailers -> Lost.
    let mut stream =
        SyncClient::get_block_range(&mut client, BlockRange::default(), Duration::from_secs(5))
            .await
            .unwrap();
    let err = stream
        .next()
        .await
        .expect_err("partial protobuf frame followed by EOF must fail as StreamCut");
    assert!(matches!(err, zl_netutils::IndexerError::Lost(_)), "{err:?}");
    assert_eq!(
        ServerError::RequestFailed(err).recovery_recommendation(),
        SyncRecoveryObservables::MaybeRecoverableServer
    );

    // Case 2: complete message followed by a statusless trailers frame -> Lost.
    let mut stream =
        SyncClient::get_block_range(&mut client, BlockRange::default(), Duration::from_secs(5))
            .await
            .unwrap();
    let first = stream.next().await.unwrap().expect("first block");
    assert_eq!(first.height, 1);
    let err = stream
        .next()
        .await
        .expect_err("statusless trailers frame must fail as StreamCut");
    assert!(matches!(err, zl_netutils::IndexerError::Lost(_)), "{err:?}");
    assert_eq!(
        ServerError::RequestFailed(err).recovery_recommendation(),
        SyncRecoveryObservables::MaybeRecoverableServer
    );

    server.abort();
}
