use super::tests::{TARGET, envelope, fixture, set_endpoint};
use super::*;
use crate::rotation::{
    base::BaseRpc,
    manager::ManagedPool,
    store::{AllocationKind, Store, StoreHandle},
};
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::{sync::atomic::Ordering, time::Duration};

impl Relay {
    async fn fetch_fixture(&self) -> Result<Arc<Response>> {
        self.fetch_when_ready_bounded(
            TARGET,
            4096,
            "max_spec_bytes",
            None,
            CatalogReadiness::default(),
            None,
        )
        .await
    }
}

#[tokio::test]
async fn explicit_deferred_relay_waits_for_capacity_and_retains_its_selected_payer() {
    if crate::test_log_capture::run_in_child(
        "discovery_relay::readiness_tests::explicit_deferred_relay_waits_for_capacity_and_retains_its_selected_payer",
    ) {
        return;
    }
    use crate::payment::SpendPolicy;
    use tracing::instrument::WithSubscriber;

    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let reserves = crate::rotation::test_capacity::small_reserve("2");
    let bootstrap = state
        .ensure_capacity_group("bootstrap", &reserves, None, 0)
        .unwrap();
    let destination = state
        .ensure_capacity_group("destination", &reserves, None, 0)
        .unwrap();
    state
        .allocate_capacity_kind(&bootstrap, AllocationKind::Small, true)
        .unwrap();
    let job = state.funding_jobs().unwrap().remove(0);
    state
        .record_credit(&job.wallet_id, "2000000", "fixture", 100)
        .unwrap();
    let (store, worker) = StoreHandle::spawn(state);
    let managed = |pool| {
        Arc::new(
            ManagedPool::new(
                store.clone(),
                pool,
                BaseRpc::new("http://127.0.0.1:1").unwrap(),
                SpendPolicy::dollars("1").unwrap(),
            )
            .unwrap(),
        )
    };
    let client = PaidClient::managed(managed(destination.clone()))
        .with_bootstrap(managed(bootstrap.clone()));
    let (transport, calls, server) = fixture(envelope(TARGET), false, false).await;
    let policy = Policy {
        wallet: Some("destination".into()),
        relays: BTreeMap::from([(
            "GET".into(),
            vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/curl/provider.toml")],
        )]),
        ..Default::default()
    };
    let mut relay = build(
        &policy,
        &dir.path().join("deployment.toml"),
        &[("api".into(), "destination".into())].into(),
        &[("destination".into(), client.clone())].into(),
    )
    .await
    .unwrap()
    .remove("api")
    .unwrap();
    Arc::get_mut(&mut relay).unwrap().sequence = transport.sequence.clone();
    let waiting = super::tests::dependency_wait_signal(&relay).await;
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(log.reopen().unwrap())
        .finish();
    let fetch = tokio::spawn({
        let relay = relay.clone();
        async move { relay.fetch_fixture().await }.with_subscriber(subscriber)
    });
    tokio::time::timeout(Duration::from_secs(5), waiting.notified())
        .await
        .unwrap();
    assert!(
        std::fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .any(|line| line.contains("WARN")
                && line.contains("relay_wallet_unavailable")
                && line.contains("destination"))
    );
    assert_eq!(calls.calls.load(Ordering::SeqCst), 0);
    let pool = destination.clone();
    store
        .call(move |s| {
            assert!(!s.has_bootstrap_demand(&pool)?);
            assert_eq!(s.funding_jobs()?.len(), 1);
            Ok(())
        })
        .await
        .unwrap();

    // A separate invocation supplies demand. The original waiter resumes on
    // ordinary capacity publication without substituting bootstrap authority.
    client.capture_effective(true).await.unwrap();
    let recipient = store
        .call(move |s| {
            assert!(s.has_bootstrap_demand(&destination)?);
            let job = s
                .allocate_capacity_kind(&destination, AllocationKind::Small, true)?
                .unwrap();
            let job = s.funding_job(&job)?.unwrap();
            s.record_credit(&job.wallet_id, "2000000", "fixture", 101)?;
            Ok(job.recipient.to_ascii_lowercase())
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), fetch)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(calls.signed.load(Ordering::SeqCst), 1);
    assert_eq!(calls.payers.lock().unwrap().as_slice(), [recipient]);
    relay.drain().await;
    drop((relay, client, store));
    worker.await.unwrap();
    server.abort();
}

pub(crate) async fn rpc(timestamp: u64, Json(v): Json<Value>) -> Json<Value> {
    let result = match v["method"].as_str().unwrap() {
        "eth_chainId" => json!("0x2105"),
        "eth_getBlockByNumber" => {
            let tag = v["params"][0].as_str().unwrap();
            let h = if matches!(tag, "latest" | "finalized") {
                100
            } else {
                u64::from_str_radix(tag.trim_start_matches("0x"), 16).unwrap()
            };
            json!({"number":format!("0x{h:x}"),"hash":format!("0x{h:064x}"),"timestamp":format!("0x{timestamp:x}")})
        }
        "eth_call" => json!(format!(
            "0x{:064x}",
            if v["params"][0]["data"]
                .as_str()
                .unwrap()
                .starts_with("0x70a08231")
            {
                5_000_000
            } else {
                0
            }
        )),
        other => panic!("unexpected RPC {other}"),
    };
    Json(json!({"jsonrpc":"2.0","id":v["id"],"result":result}))
}

#[tokio::test]
async fn fixed_bootstrap_cap_refusal_is_terminal_and_never_uses_destination_authority() {
    use crate::payment::SpendPolicy;
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let reserves = crate::rotation::test_capacity::small_reserve("2");
    let [bootstrap, destination] =
        [("bootstrap", "0.005"), ("destination", "0.02")].map(|(name, cap)| {
            let policy = SpendPolicy::dollars(cap).unwrap();
            let pool = state
                .ensure_capacity_group(name, &reserves, policy.max_atomic, 0)
                .unwrap();
            (pool, policy)
        });
    let job = state
        .allocate_capacity_kind(&bootstrap.0, AllocationKind::Small, true)
        .unwrap()
        .unwrap();
    let bootstrap_job = state.funding_job(&job).unwrap().unwrap();
    state
        .record_credit(&bootstrap_job.wallet_id, "1000000", "fixture", 100)
        .unwrap();
    let (store, worker) = StoreHandle::spawn(state);
    let managed = |(pool, policy): &(String, SpendPolicy)| {
        Arc::new(
            ManagedPool::new(
                store.clone(),
                pool.clone(),
                BaseRpc::new("http://127.0.0.1:1").unwrap(),
                policy.clone(),
            )
            .unwrap(),
        )
    };
    let (mut relay, calls, server) = fixture(envelope(TARGET), false, false).await;
    Arc::get_mut(&mut relay).unwrap().client = PaidClient::managed(managed(&bootstrap));
    for deferred in [false, true] {
        let result = if deferred {
            relay.fetch_fixture().await
        } else {
            relay.fetch(TARGET, 4096, "max_spec_bytes").await
        };
        let error = result.err().unwrap();
        assert_eq!(RelayFailure::from_error(&error).kind(), "price_limit");
        assert_eq!(
            RetryDisposition::from_error(&error),
            RetryDisposition::Terminal
        );
        assert_eq!(calls.calls.load(Ordering::SeqCst), 1);
        assert_eq!(calls.signed.load(Ordering::SeqCst), 0);
    }
    store
        .call(move |s| {
            assert!(!s.has_bootstrap_demand(&destination.0)?);
            assert_eq!(s.funding_jobs()?.len(), 1);
            Ok(())
        })
        .await
        .unwrap();
    relay.drain().await;
    drop((relay, store));
    worker.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn empty_relay_payer_waits_without_attempts_and_same_owner_resumes_after_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let snapshot = state.snapshot().unwrap();
    let reserves = serde_json::from_value(json!({"small":{"funding_amount_usdc":"5"}})).unwrap();
    let pool = state
        .ensure_capacity_group("relay", &reserves, None, 0)
        .unwrap();
    let (store, worker) = StoreHandle::spawn(state);
    let listener = crate::test_tls::listener().await;
    let base = format!("https://{}", listener.local_addr().unwrap());
    let timestamp = crate::rotation::base::now().unwrap();
    let rpc_task = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/", post(move |request| rpc(timestamp, request))),
        )
        .await
        .unwrap()
    });
    let manager = Arc::new(
        ManagedPool::new(
            store.clone(),
            pool.clone(),
            BaseRpc::new(&base).unwrap(),
            crate::payment::SpendPolicy::dollars("1").unwrap(),
        )
        .unwrap(),
    );
    let (mut relay, f, task) = fixture(envelope(TARGET), false, false).await;
    Arc::get_mut(&mut relay).unwrap().client = PaidClient::managed(manager.clone());
    // A previous uncertain provider outcome survives both a missing payer and a
    // terminal readiness error at the next authored position, including freshness.
    let first = relay.sequence.entries["GET"][0].clone();
    let mut next = first.clone();
    next.key.push_str(":next");
    next.position = 1;
    Arc::get_mut(&mut relay)
        .unwrap()
        .sequence
        .entries
        .get_mut("GET")
        .unwrap()
        .push(next);
    let scope = static_scope(&relay.key, "catalog");
    let key = relay.sequence.cache_keys(&scope)[0].clone();
    relay.state.lock().await.outcomes.insert(
        (key, TARGET.into()),
        Err(
            TargetFailure::new(RelayReason::InvalidRelayEnvelope, None, true)
                .at_relay(&first, "relay response validation")
                .submitted(crate::payment::error::Phase::Signed, true, false),
        ),
    );
    for terminal in [false, true] {
        if terminal {
            Arc::get_mut(&mut relay).unwrap().client = PaidClient::unsigned();
        }
        let error = relay
            .fetch_fresh(TARGET, 4096, "max_spec_bytes", vec![], None)
            .await
            .err()
            .unwrap();
        assert!(crate::payment::may_have_charged(&error));
        if !terminal {
            Arc::get_mut(&mut relay).unwrap().client =
                PaidClient::unavailable(crate::rotation::error::AdmissionError::WalletNotReady(
                    "fixture configuration unavailable",
                ));
            let failed = relay.capacity_after_wait(&error).await.unwrap_err();
            assert!(crate::payment::may_have_charged(&failed));
            assert_ne!(
                RetryDisposition::from_error(&failed),
                RetryDisposition::DependencyWait
            );
        }
        assert_eq!(
            RetryDisposition::from_error(&error),
            if terminal {
                RetryDisposition::Terminal
            } else {
                RetryDisposition::DependencyWait
            }
        );
        assert_eq!(f.calls.load(Ordering::SeqCst), 0);
        assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    }
    Arc::get_mut(&mut relay)
        .unwrap()
        .sequence
        .entries
        .get_mut("GET")
        .unwrap()
        .truncate(1);
    Arc::get_mut(&mut relay).unwrap().client = PaidClient::managed(manager.clone());
    *relay.state.lock().await = State::default();
    for _ in 0..8 {
        let error = relay
            .fetch(TARGET, 4096, "max_spec_bytes")
            .await
            .err()
            .unwrap();
        assert_eq!(
            RetryDisposition::from_error(&error),
            RetryDisposition::DependencyWait
        );
        let state = relay.state.lock().await;
        assert!(state.outcomes.is_empty());
        assert_eq!(f.calls.load(Ordering::SeqCst), 0);
        assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    }
    assert!(store.call(|s| s.funding_jobs()).await.unwrap().is_empty());
    let mut blocked = Box::pin(relay.fetch_fixture());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut blocked)
            .await
            .is_err()
    );
    let (mut sibling, sibling_fixture, sibling_task) = fixture(envelope(TARGET), true, false).await;
    let inner = Arc::get_mut(&mut sibling).unwrap();
    inner.state = relay.state.clone();
    inner.key = "independent-paying-profile".into();
    assert!(sibling.fetch(TARGET, 4096, "max_spec_bytes").await.is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut blocked)
            .await
            .is_err(),
        "another wallet's uncertain work cannot make this payer terminal"
    );
    assert_eq!(sibling_fixture.signed.load(Ordering::SeqCst), 1);
    drop(blocked);
    sibling.drain().await;
    sibling_task.abort();
    // Resume the independent readiness case with an empty cache.
    *relay.state.lock().await = State::default();
    // Cancelling an unsigned dependency waiter owns no financial work or attempt.
    assert!(
        tokio::time::timeout(Duration::from_millis(20), relay.fetch_fixture())
            .await
            .is_err()
    );
    {
        let state = relay.state.lock().await;
        assert!(state.outcomes.is_empty());
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    let mut waiting = Box::pin(relay.fetch_fixture());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut waiting)
            .await
            .is_err()
    );
    // Explicit fixture funding and canonical evidence; the readiness check itself
    // is forbidden from creating this capacity.
    let saved = pool.clone();
    store
        .call(move |s| s.allocate_capacity_kind(&saved, AllocationKind::Small, true))
        .await
        .unwrap()
        .unwrap();
    store
        .call(|s| {
            for job in s.funding_jobs()? {
                s.record_funding_balance(
                    &job.id,
                    &job.operation_id,
                    &job.wallet_id,
                    &job.recipient,
                    alloy_primitives::U256::from(5_000_000),
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    manager.reconcile().await.unwrap();
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    let original_role: String = db
        .query_row("SELECT role FROM wallets WHERE pool_id=?1", [&pool], |r| {
            r.get(0)
        })
        .unwrap();
    db.execute(
        "UPDATE wallets SET role='RETAINED' WHERE pool_id=?1",
        [&pool],
    )
    .unwrap();
    assert!(relay.client.discovery_ready().await.unwrap());
    let role: String = db
        .query_row("SELECT role FROM wallets WHERE pool_id=?1", [&pool], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(role, "RETAINED", "readiness cannot promote a role");
    // Restore the complete READY claim/role binding before executing payment;
    // this isolated read-only role check must not manufacture a new claim shape.
    db.execute(
        "UPDATE wallets SET role=?2 WHERE pool_id=?1",
        rusqlite::params![pool, original_role],
    )
    .unwrap();
    // Reuse this existing funded identity to exercise capacity disappearing
    // during a real server delay. No replacement allocation or funding is needed.
    drop(waiting);
    assert!(relay.client.discovery_ready().await.unwrap());
    let mut delayed = Box::pin(relay.fetch_with_capacity(
        TARGET,
        4096,
        "max_spec_bytes",
        Vec::new(),
        Some(crate::network::RetryAfter::after(Duration::from_secs(1))),
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut delayed)
            .await
            .is_err()
    );
    db.execute("UPDATE pools SET enabled=0 WHERE id=?1", [&pool])
        .unwrap();
    assert!(!relay.client.discovery_ready().await.unwrap());
    let error = tokio::time::timeout(Duration::from_secs(2), &mut delayed)
        .await
        .unwrap()
        .err()
        .unwrap();
    assert_eq!(
        RetryDisposition::from_error(&error),
        RetryDisposition::DependencyWait
    );
    drop(delayed);
    {
        let state = relay.state.lock().await;
        assert!(
            state.outcomes.is_empty(),
            "lost readiness cannot publish a terminal provider failure"
        );
    }
    assert!(super::tests::is_idle(&relay));
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);

    let dependency_wait = super::tests::dependency_wait_signal(&relay).await;
    let capacity_changes = relay.client.discovery_changes().await.unwrap().remove(0);
    let waiting = tokio::spawn({
        let relay = relay.clone();
        async move { relay.fetch_fixture().await }
    });
    tokio::time::timeout(Duration::from_secs(2), dependency_wait.notified())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), dependency_wait.notified())
            .await
            .is_err(),
        "a dependency wait cannot notify itself without a changed outcome/capacity fact"
    );
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    db.execute("UPDATE pools SET enabled=1 WHERE id=?1", [&pool])
        .unwrap();
    capacity_changes.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(f.calls.load(Ordering::SeqCst), 2);
    assert_eq!(f.signed.load(Ordering::SeqCst), 1);
    let cap: String = db
        .query_row(
            "SELECT payment_limit FROM pools WHERE id=?1",
            [&pool],
            |r| r.get(0),
        )
        .unwrap();
    db.execute(
        "UPDATE pools SET payment_limit='malformed' WHERE id=?1",
        [&pool],
    )
    .unwrap();
    let error = relay
        .fetch("https://example.com/other.json", 4096, "max_spec_bytes")
        .await
        .err()
        .unwrap();
    assert_eq!(
        RetryDisposition::from_error(&error),
        RetryDisposition::Terminal
    );
    {
        let state = relay.state.lock().await;
        assert_eq!(state.outcomes.len(), 1);
        assert!(state.outcomes.values().all(Result::is_ok));
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 2);
    assert_eq!(f.signed.load(Ordering::SeqCst), 1);
    db.execute(
        "UPDATE pools SET payment_limit=?2 WHERE id=?1",
        rusqlite::params![pool, cap],
    )
    .unwrap();
    relay.fetch(TARGET, 4096, "max_spec_bytes").await.unwrap();
    assert_eq!(
        f.calls.load(Ordering::SeqCst),
        2,
        "published success must not dispatch again"
    );
    assert_eq!(f.signed.load(Ordering::SeqCst), 1);
    assert_eq!(store.call(|s| s.snapshot()).await.unwrap(), snapshot);
    assert_eq!(store.call(|s| s.funding_jobs()).await.unwrap().len(), 1);
    relay.drain().await;
    drop(relay);
    drop(manager);
    drop(store);
    worker.await.unwrap();
    rpc_task.abort();
    task.abort();
}

#[tokio::test]
async fn definitive_unsigned_failure_is_published_once_without_a_second_retry_loop() {
    let (mut relay, f, unused) = fixture(envelope(TARGET), false, false).await;
    unused.abort();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = crate::test_tls::listener().await;
    set_endpoint(
        &mut relay,
        format!("https://{}/curl", listener.local_addr().unwrap()),
    );
    let app = Router::new().route(
        "/curl",
        post({
            let calls = calls.clone();
            move |headers: axum::http::HeaderMap| {
                let calls = calls.clone();
                async move {
                    assert!(!headers.contains_key("payment-signature"));
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for _ in 0..3 {
        let error = relay
            .fetch(TARGET, 4096, "max_spec_bytes")
            .await
            .err()
            .unwrap();
        assert_eq!(
            RetryDisposition::from_error(&error),
            RetryDisposition::Terminal
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "published failure cannot redispatch accepted work"
        );
    }
    let error = relay
        .fetch(
            "https://example.com/independent.json",
            4096,
            "max_spec_bytes",
        )
        .await
        .err()
        .unwrap();
    assert_eq!(
        RetryDisposition::from_error(&error),
        RetryDisposition::Terminal
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "an independent target retains its acquisition"
    );
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    relay.drain().await;
    server.abort();
}

#[tokio::test]
async fn immutable_unavailability_is_terminal_and_drain_retains_cancelled_paid_owner() {
    let (mut relay, f, task) = fixture(envelope(TARGET), false, false).await;
    Arc::get_mut(&mut relay).unwrap().client = PaidClient::unavailable(
        crate::rotation::error::AdmissionError::WalletNotReady("fixture configuration unavailable"),
    );
    let error = relay
        .fetch(TARGET, 4096, "max_spec_bytes")
        .await
        .err()
        .unwrap();
    assert_eq!(
        RetryDisposition::from_error(&error),
        RetryDisposition::Terminal
    );
    {
        let state = relay.state.lock().await;
        assert!(state.outcomes.is_empty());
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    task.abort();

    let (mut relay, f, task) = fixture(envelope(TARGET), false, true).await;
    // Relay transport inherits the provider's read-inactivity setting; an
    // unrelated payer-client timeout is not the provider configuration.
    Arc::get_mut(&mut relay)
        .unwrap()
        .sequence
        .entries
        .get_mut("GET")
        .unwrap()[0]
        .cfg
        .read_timeout_seconds = Some(0.2);
    let accepted = relay.clone();
    let request = tokio::spawn(async move { accepted.fetch_fixture().await });
    tokio::time::timeout(Duration::from_secs(2), f.arrived.notified())
        .await
        .unwrap();
    request.abort();
    let _ = request.await;
    tokio::time::timeout(Duration::from_secs(2), relay.drain())
        .await
        .unwrap();
    assert_eq!(relay.state.lock().await.outcomes.len(), 1);
    assert_eq!(f.signed.load(Ordering::SeqCst), 1);
    let error = relay
        .fetch(TARGET, 4096, "max_spec_bytes")
        .await
        .err()
        .unwrap();
    assert!(crate::payment::may_have_charged(&error));
    let mut second_waiter = (*relay).clone();
    second_waiter.client = PaidClient::unavailable(
        crate::rotation::error::AdmissionError::WalletNotReady("fixture payer became unavailable"),
    );
    let error = second_waiter.fetch_fixture().await.err().unwrap();
    assert!(crate::payment::may_have_charged(&error));
    let error = second_waiter
        .fetch_fresh(TARGET, 4096, "max_spec_bytes", Vec::new(), None)
        .await
        .err()
        .unwrap();
    assert!(crate::payment::may_have_charged(&error));
    assert_eq!(f.signed.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn cheaper_relay_uses_low_marked_signer_and_shares_uncertain_response() -> Result<()> {
    use axum::http::{HeaderMap, StatusCode};
    use base64::{Engine, engine::general_purpose::STANDARD};

    let dir = tempfile::tempdir()?;
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )?;
    let reserves = crate::rotation::test_capacity::small_reserve("5");
    let pool = state.ensure_capacity_group("relay", &reserves, None, 0)?;
    let id = state
        .allocate_capacity_kind(&pool, AllocationKind::Small, true)?
        .unwrap();
    let job = state.funding_job(&id)?.unwrap();
    state.record_credit(&job.wallet_id, "20000", "fixture", 100)?;
    let (store, worker) = StoreHandle::spawn(state);
    let client = PaidClient::managed(Arc::new(ManagedPool::new(
        store.clone(),
        pool.clone(),
        BaseRpc::new("http://127.0.0.1:1")?,
        crate::payment::SpendPolicy::dollars("1")?,
    )?));

    let wire: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/x402/insufficient-funds.json"
    ))?;
    let mut challenge = wire["verification"].clone();
    challenge.as_object_mut().unwrap().remove("error");
    challenge["accepts"][0]["amount"] = json!("30000");
    let challenge = STANDARD.encode(challenge.to_string());
    let settlement = STANDARD.encode(wire["settlement"].to_string());
    let listener = crate::test_tls::listener().await;
    let url = format!("https://{}/pay", listener.local_addr()?);
    let api = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/pay",
                post(move |headers: HeaderMap| {
                    let (name, value) = if headers.contains_key("payment-signature") {
                        ("payment-response", settlement.clone())
                    } else {
                        ("payment-required", challenge.clone())
                    };
                    async move { (StatusCode::PAYMENT_REQUIRED, [(name, value)], "") }
                }),
            ),
        )
        .await
        .unwrap();
    });
    let error = client
        .execute_response(RoutedRequest {
            method: "POST".into(),
            url,
            query: Default::default(),
            body: None,
            headers: Default::default(),
            json_media_type: None,
        })
        .await
        .err()
        .unwrap();
    assert!(
        crate::payment::ResponseFacts::from_error(&error)
            .unwrap()
            .insufficient_funds
    );
    let wallet = job.wallet_id;
    store
        .call(move |s| {
            assert!(
                s.pending_balances(&pool, -1)?
                    .iter()
                    .any(|(_, id)| id.as_ref() == Some(&wallet))
            );
            Ok(())
        })
        .await?;

    let (mut relay, fixture, server) = fixture(envelope(TARGET), false, true).await;
    Arc::get_mut(&mut relay).unwrap().client = client;
    super::tests::set_timeout(&mut relay, Duration::from_millis(200));
    let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(relay.fetch_fixture(), relay.fetch_fixture(),)
    })
    .await?;
    for outcome in [
        first,
        second,
        relay
            .fetch_fresh(TARGET, 4096, "max_spec_bytes", vec![], None)
            .await,
    ] {
        assert!(crate::payment::may_have_charged(&outcome.err().unwrap()));
    }
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.signed.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture.payers.lock().unwrap().as_slice(),
        [job.recipient.to_ascii_lowercase()]
    );
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite"))?;
    let amounts = db
        .prepare("SELECT amount FROM payment_attempts ORDER BY amount")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(amounts, ["10000", "30000"]);
    relay.drain().await;
    drop((relay, store));
    worker.await?;
    api.abort();
    server.abort();
    Ok(())
}

#[tokio::test]
async fn bounded_deferred_waiters_leave_room_for_an_independent_ready_wallet() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let reserves = serde_json::from_value(json!({"small":{"funding_amount_usdc":"5"}})).unwrap();
    let pool = state
        .ensure_capacity_group("waiting", &reserves, None, 0)
        .unwrap();
    let (store, worker) = StoreHandle::spawn(state);
    let manager = Arc::new(
        ManagedPool::new(
            store.clone(),
            pool,
            BaseRpc::new("http://127.0.0.1:1").unwrap(),
            crate::payment::SpendPolicy::dollars("1").unwrap(),
        )
        .unwrap(),
    );
    let (mut waiting, empty, empty_task) = fixture(envelope(TARGET), false, false).await;
    Arc::get_mut(&mut waiting).unwrap().client = PaidClient::managed(manager.clone());
    let (mut ready, paid, paid_task) = fixture(envelope(TARGET), false, false).await;
    let ready_inner = Arc::get_mut(&mut ready).unwrap();
    ready_inner.key = "independent".into();
    ready_inner.state = waiting.state.clone();
    let gate = Arc::new(crate::network::DiscoveryCapacity::new(1));
    let mut waiters = Vec::new();
    for _ in 0..140 {
        let relay = waiting.clone();
        let gate = gate.clone();
        waiters.push(tokio::spawn(async move {
            relay
                .fetch_when_ready_bounded(
                    TARGET,
                    4096,
                    "max_spec_bytes",
                    Some(gate),
                    CatalogReadiness::default(),
                    None,
                )
                .await
        }));
    }
    tokio::time::timeout(
        Duration::from_secs(5),
        ready.fetch_when_ready_bounded(
            TARGET,
            4096,
            "max_spec_bytes",
            Some(gate),
            CatalogReadiness::default(),
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(waiters.iter().all(|waiter| !waiter.is_finished()));
    assert_eq!(empty.signed.load(Ordering::SeqCst), 0);
    assert_eq!(paid.signed.load(Ordering::SeqCst), 1);
    for waiter in waiters {
        waiter.abort();
        let _ = waiter.await;
    }
    waiting.drain().await;
    ready.drain().await;
    assert!(store.call(|s| s.funding_jobs()).await.unwrap().is_empty());
    drop(waiting);
    drop(ready);
    drop(manager);
    drop(store);
    worker.await.unwrap();
    empty_task.abort();
    paid_task.abort();
}

#[tokio::test]
async fn fixed_bootstrap_relay_waiters_ignore_destination_credit_and_share_acquisition() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let reserves = crate::rotation::test_capacity::small_reserve("2");
    let bootstrap = state
        .ensure_capacity_group(
            "bootstrap",
            &reserves,
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0,
        )
        .unwrap();
    let destination = state
        .ensure_capacity_group(
            "destination",
            &reserves,
            Some(alloy_primitives::U256::from(1_000_000u64)),
            0,
        )
        .unwrap();
    state
        .allocate_capacity_kind(&destination, AllocationKind::Small, true)
        .unwrap();
    let job = state.funding_jobs().unwrap().remove(0);
    let (store, worker) = StoreHandle::spawn(state);
    let manager_store = store.clone();
    let manager = move |pool| {
        Arc::new(
            ManagedPool::new(
                manager_store.clone(),
                pool,
                BaseRpc::new("http://127.0.0.1:1").unwrap(),
                crate::payment::SpendPolicy::dollars("1").unwrap(),
            )
            .unwrap(),
        )
    };
    let participant = PaidClient::managed(manager(destination.clone()))
        .with_bootstrap(manager(bootstrap.clone()));
    let (mut implicit, implicit_calls, implicit_server) =
        fixture(envelope(TARGET), false, false).await;
    Arc::get_mut(&mut implicit).unwrap().client = PaidClient::managed(manager(bootstrap.clone()));
    let dependency_wait = super::tests::dependency_wait_signal(&implicit).await;
    let gate = Arc::new(crate::network::DiscoveryCapacity::new(1));
    let mut waiting = Vec::new();
    for _ in 0..2 {
        let relay = implicit.clone();
        let gate = gate.clone();
        waiting.push(tokio::spawn(async move {
            relay
                .fetch_when_ready_bounded(
                    TARGET,
                    4096,
                    "max_spec_bytes",
                    Some(gate),
                    CatalogReadiness::default(),
                    None,
                )
                .await
        }));
        // This existing hook runs after ordinary capacity notices have been enabled and
        // the empty bootstrap has returned DependencyWait. No elapsed-time guess.
        tokio::time::timeout(Duration::from_secs(5), dependency_wait.notified())
            .await
            .unwrap();
    }
    assert_eq!(implicit_calls.calls.load(Ordering::SeqCst), 0);

    // Exercise explicit-wallet resolution and production relay construction. Only
    // the transport sequence is replaced with the existing local TLS fixture.
    let (explicit_fixture, explicit_calls, explicit_server) =
        fixture(envelope(TARGET), false, false).await;
    let config: crate::deployment::MetaConfig = serde_json::from_value(json!({
        "version":1,
        "wallets":{
            "destination":{"mode":"zcash_rotation","max_api_payment_usdc":"1"},
            "operator":{"mode":"static","private_key_env":"UNREAD"}},
        "sources":{"api":{"spec":"unused.json"}},
        "servers":{"one":{"listen":"127.0.0.1:0","wallet":"destination","sources":["api"]}}
    }))
    .unwrap();
    let policy = Policy {
        wallet: Some("operator".into()),
        relays: BTreeMap::from([(
            "GET".into(),
            vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/curl/provider.toml")],
        )]),
        ..Default::default()
    };
    let bindings = resolve_wallets(
        &policy,
        &config,
        &crate::rotation::assignment::resolve(&config).unwrap(),
        ["api".into()],
    )
    .unwrap();
    assert_eq!(bindings["api"], "operator");
    let clients = BTreeMap::from([
        ("operator".into(), explicit_fixture.client.clone()),
        ("destination".into(), participant.clone()),
    ]);
    let mut explicit = build(
        &policy,
        &dir.path().join("deployment.toml"),
        &bindings,
        &clients,
    )
    .await
    .unwrap()
    .remove("api")
    .unwrap();
    Arc::get_mut(&mut explicit).unwrap().sequence = explicit_fixture.sequence.clone();
    explicit
        .fetch_when_ready_bounded(
            TARGET,
            4096,
            "max_spec_bytes",
            Some(gate),
            CatalogReadiness::default(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(explicit_calls.signed.load(Ordering::SeqCst), 1);
    assert_eq!(implicit_calls.calls.load(Ordering::SeqCst), 0);
    assert!(waiting.iter().all(|waiter| !waiter.is_finished()));

    // Destination credit cannot change the metadata fee payer.
    store
        .call(move |state| {
            state.record_funding_balance(
                &job.id,
                &job.operation_id,
                &job.wallet_id,
                &job.recipient,
                alloy_primitives::U256::ONE,
            )
        })
        .await
        .unwrap();
    // Force an ordinary readiness recheck after destination credit. It still
    // observes the fixed bootstrap inventory and cannot switch payer.
    implicit.client.discovery_changes().await.unwrap()[0].notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), dependency_wait.notified())
        .await
        .unwrap();
    assert!(waiting.iter().all(|waiter| !waiter.is_finished()));
    assert_eq!(implicit_calls.calls.load(Ordering::SeqCst), 0);
    let bootstrap_pool = bootstrap.clone();
    store
        .call(move |state| {
            let id = state
                .allocate_capacity_kind(&bootstrap_pool, AllocationKind::Small, true)?
                .unwrap();
            let job = state.funding_job(&id)?.unwrap();
            state.record_credit(&job.wallet_id, "2000000", "fixture", 100)?;
            Ok(())
        })
        .await
        .unwrap();
    for waiter in waiting {
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    assert_eq!(implicit_calls.calls.load(Ordering::SeqCst), 2);
    assert_eq!(implicit_calls.signed.load(Ordering::SeqCst), 1);
    store
        .call(move |state| {
            assert!(!state.has_bootstrap_demand(&destination)?);
            assert!(!state.has_bootstrap_demand(&bootstrap)?);
            assert_eq!(state.funding_jobs()?.len(), 2);
            Ok(())
        })
        .await
        .unwrap();
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    let journal: (i64, String) = db
        .query_row(
            "SELECT COUNT(*),p.name FROM payment_attempts a JOIN pools p ON p.id=a.pool_id GROUP BY p.name",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(journal, (1, "bootstrap".into()));
    drop(db);
    implicit.drain().await;
    explicit.drain().await;
    drop((implicit, explicit, explicit_fixture, clients, participant));
    drop(manager);
    drop(store);
    worker.await.unwrap();
    implicit_server.abort();
    explicit_server.abort();
}
