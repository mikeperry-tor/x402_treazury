use super::*;
use tokio::net::TcpListener;

fn tor_context(endpoint: std::net::SocketAddr) -> NetworkContext {
    NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(endpoint.into()),
        ..Default::default()
    })
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socks_startup_observation_reaches_socket() {
    let dir = tempfile::Builder::new()
        .prefix("x402socks")
        .tempdir_in("/tmp")
        .unwrap();
    let path = dir.path().join("s");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let context = NetworkContext::new(NetworkPolicy {
        mode: Mode::Tor,
        socks_endpoint: Some(format!("unix:{}", path.display()).parse().unwrap()),
        ..Default::default()
    })
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), context.wait_for_startup_socks())
        .await
        .unwrap();
    assert!(context.startup_socks.initialized());
    drop(listener);
}

#[tokio::test]
async fn direct_startup_needs_no_socks_observation() {
    let context = NetworkContext::new(NetworkPolicy::default()).unwrap();
    context.wait_for_startup_socks().await;
    assert!(!context.startup_socks.initialized());
    assert_eq!(context.http_cache_len(), 0);
}

#[tokio::test]
async fn unavailable_socks_coalesces_waiters_and_resumes_once_without_a_monitor() {
    if crate::test_log_capture::run_in_child(
        "network::startup_socks::tests::unavailable_socks_coalesces_waiters_and_resumes_once_without_a_monitor",
    ) {
        return;
    }
    use std::{future::Future, path::Path, pin::Pin};

    async fn wait_for_error_count(
        mut waiters: Pin<&mut impl Future<Output = ()>>,
        log: &Path,
        expected: usize,
    ) {
        // Keep the paused runtime runnable while the real local TCP refusal arrives.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "missing ERROR reminder"
            );
            tokio::select! {
                biased;
                _ = waiters.as_mut() => panic!("unreachable proxy released startup discovery"),
                _ = tokio::task::yield_now() => {},
            }
            let text = std::fs::read_to_string(log).unwrap();
            let count = text.matches("ERROR").count();
            assert!(count <= expected, "duplicate reminder: {text}");
            if count == expected {
                return;
            }
        }
    }

    let endpoint = crate::test_ports::non_ephemeral_address().await;
    let context = tor_context(endpoint);
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(log.reopen().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let waiters = async {
        tokio::join!(
            context.wait_for_startup_socks(),
            context.wait_for_startup_socks()
        );
    };
    tokio::pin!(waiters);
    // Keep both owners alive across multiple failed observations.
    assert!(
        tokio::time::timeout(RETRY + Duration::from_millis(100), &mut waiters)
            .await
            .is_err()
    );
    let text = std::fs::read_to_string(log.path()).unwrap();
    assert_eq!(text.matches("ERROR").count(), 1, "{text}");
    assert!(text.contains("tor_socks_unreachable"), "{text}");
    assert!(text.contains(&endpoint.to_string()), "{text}");
    assert!(text.contains("ConnectionRefused"), "{text}");
    assert!(!context.startup_socks.initialized());

    tokio::time::pause();
    for expected in [2, 3] {
        tokio::time::advance(Duration::from_secs(60)).await;
        wait_for_error_count(waiters.as_mut(), log.path(), expected).await;
    }
    tokio::time::resume();
    let listener = TcpListener::bind(endpoint).await.unwrap();
    tokio::time::timeout(RETRY * 2, &mut waiters)
        .await
        .expect("late SOCKS listener must release both startup owners");
    let (_connection, _) = listener.accept().await.unwrap();
    assert!(context.startup_socks.initialized());
    context.wait_for_startup_socks().await;
    assert!(
        tokio::time::timeout(RETRY + Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "completed startup observation must leave no monitor"
    );
    let text = std::fs::read_to_string(log.path()).unwrap();
    assert_eq!(text.matches("ERROR").count(), 3, "{text}");
    assert_eq!(text.matches("INFO").count(), 1, "{text}");
    assert!(text.contains("endpoint is reachable"), "{text}");
    assert!(
        text.contains("Tor bootstrap and destination connectivity are not yet verified"),
        "{text}"
    );
    assert!(!text.contains("<torS0X>") && !text.contains("tor-isolation"));
    assert!(text.contains("error_repeat_after_seconds=60"), "{text}");
}

#[tokio::test]
async fn cancelled_startup_observation_can_be_requested_again() {
    let endpoint = crate::test_ports::non_ephemeral_address().await;
    let context = tor_context(endpoint);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), context.wait_for_startup_socks())
            .await
            .is_err()
    );
    assert!(!context.startup_socks.initialized());
    let listener = TcpListener::bind(endpoint).await.unwrap();
    assert!(
        tokio::time::timeout(RETRY + Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "dropping the startup owner must cancel its probe loop"
    );
    tokio::time::timeout(Duration::from_secs(1), context.wait_for_startup_socks())
        .await
        .expect("a later startup owner must be able to initialize the cell");
    let (_connection, _) = listener.accept().await.unwrap();
    assert!(context.startup_socks.initialized());
}

#[tokio::test]
async fn fresh_catalog_disk_hit_does_not_wait_for_absent_socks() {
    let endpoint = crate::test_ports::non_ephemeral_address().await;
    let context = tor_context(endpoint);
    let directory = tempfile::tempdir().unwrap();
    let base = "https://api.example.com";
    let cfg = crate::catalog::Config {
        spec: format!("{base}/openapi.json"),
        http_cache_directory: Some(directory.path().join("cache")),
        http_cache_direct_warm_target: Some(context.policy.clone()),
        wait_for_startup_socks: true,
        ..Default::default()
    };
    let document = serde_json::json!({
        "openapi":"3.0.0", "info":{"title":"fixture", "version":"1"},
        "paths":{"/price":{"get":{"operationId":"price", "responses":{"200":{"description":"ok"}}}}}
    });
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("cache-control", "max-age=600".parse().unwrap());
    let metadata =
        crate::http_cache::Metadata::from_headers(&headers, Duration::ZERO, None).unwrap();
    crate::http_cache::Slot::new(&cfg, &cfg.spec, "catalog", cfg.max_spec_bytes)
        .unwrap()
        .write(Some(crate::http_cache::Entry {
            hints: None,
            metadata,
            data: serde_json::to_vec(&document).unwrap(),
        }))
        .await;
    let loaded = tokio::time::timeout(
        Duration::from_secs(2),
        crate::catalog::load_and_commit_json_discovery(&cfg, &context),
    )
    .await
    .expect("fresh catalog must remain available while SOCKS is absent")
    .unwrap();
    assert_eq!(loaded, document);
    let tools = crate::catalog::build_tools(&cfg, &loaded, "fixture").unwrap();
    assert_eq!(tools.len(), 1);
    assert!(!context.startup_socks.initialized());
    assert_eq!(context.http_cache_len(), 0);
}

#[tokio::test]
async fn cancelling_initializer_transfers_startup_probe_to_pending_waiter() {
    let endpoint = crate::test_ports::non_ephemeral_address().await;
    let context = tor_context(endpoint);
    let mut initializer = Box::pin(context.wait_for_startup_socks());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut initializer)
            .await
            .is_err()
    );
    let mut waiter = Box::pin(context.wait_for_startup_socks());
    assert!(futures_util::poll!(&mut waiter).is_pending());
    assert!(!context.startup_socks.initialized());
    drop(initializer);

    let listener = TcpListener::bind(endpoint).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), &mut waiter)
        .await
        .expect("the existing pending waiter must take over a cancelled initializer");
    let (_connection, _) = listener.accept().await.unwrap();
    assert!(context.startup_socks.initialized());
    assert_eq!(context.http_cache_len(), 0);
    context.wait_for_startup_socks().await;
    assert!(
        tokio::time::timeout(RETRY + Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "handoff completion must leave no startup monitor"
    );
}

#[tokio::test]
async fn dropped_initializer_preserves_error_repeat_interval_across_handoff() {
    if crate::test_log_capture::run_in_child(
        "network::startup_socks::tests::dropped_initializer_preserves_error_repeat_interval_across_handoff",
    ) {
        return;
    }
    let log = tempfile::NamedTempFile::new().unwrap();
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(log.reopen().unwrap())
        .init();
    let endpoint = crate::test_ports::non_ephemeral_address().await;
    let context = tor_context(endpoint);
    let mut first = Box::pin(context.wait_for_startup_socks());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut first)
            .await
            .is_err()
    );
    drop(first);
    let mut second = Box::pin(context.wait_for_startup_socks());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut second)
            .await
            .is_err()
    );
    let text = std::fs::read_to_string(log.path()).unwrap();
    assert_eq!(
        text.matches("tor_socks_unreachable").count(),
        1,
        "re-entering startup_socks within ERROR_REPEAT must not duplicate ERROR logs: {text}"
    );
    let listener = TcpListener::bind(endpoint).await.unwrap();
    tokio::time::timeout(RETRY + Duration::from_secs(1), &mut second)
        .await
        .expect("second waiter must complete once SOCKS is reachable");
    let (_connection, _) = listener.accept().await.unwrap();
    let final_text = std::fs::read_to_string(log.path()).unwrap();
    assert_eq!(final_text.matches("INFO").count(), 1, "{final_text}");
    assert!(final_text.contains(&endpoint.to_string()), "{final_text}");
}
