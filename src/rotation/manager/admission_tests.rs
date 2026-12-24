//! Real signing and HTTP dispatch with advisory data unavailable.
use super::*;
use axum::serve::Listener as _;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture {
    dir: tempfile::TempDir,
    pool: ManagedPool,
    payer: PaymentCandidateHandle,
    url: String,
    signed: Arc<AtomicUsize>,
    #[cfg(unix)]
    received: Arc<tokio::sync::Notify>,
    #[cfg(unix)]
    release: Arc<tokio::sync::Semaphore>,
    worker: tokio::task::JoinHandle<()>,
    server: tokio::task::JoinHandle<()>,
}
impl PaymentOutcome {
    fn signed(self) -> reqwest::Response {
        let Self::Signed(response, _, _) = self else {
            panic!("expected a signed request")
        };
        response
    }
}
impl ManagedPool {
    pub(crate) async fn admit_fixture(
        &self,
        http: &reqwest::Client,
        payer: PaymentCandidateHandle,
        retry: reqwest::Request,
        challenge: reqwest::Response,
    ) -> Result<PaymentOutcome> {
        self.pay_with_cover_observed(
            http,
            payer,
            retry,
            challenge,
            None,
            AdmissionObservation {
                observed_price: None,
                progress: &mut crate::payment::SubmissionProgress::default().attempt(),
                hint: None,
                promotion: None,
                through: self.inventory_boundary().await?,
                attempted: &[],
            },
        )
        .await
    }
}
impl Fixture {
    fn route(&self) -> crate::catalog::RoutedRequest {
        crate::catalog::RoutedRequest {
            method: "GET".into(),
            url: self.url.clone(),
            headers: Default::default(),
            query: Default::default(),
            body: None,
            json_media_type: None,
        }
    }
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("state/state.sqlite")).unwrap()
    }
    async fn pay(&self) -> Result<PaymentOutcome> {
        let http = crate::network::NetworkContext::new(Default::default())?
            .with_test_root(crate::test_tls::CA)
            .http(
                &crate::network::IsolationId::evm(&self.payer.address)?,
                &self.url,
                None,
            )?;
        let retry = http.get(&self.url).build()?;
        let challenge = http.execute(retry.try_clone().unwrap()).await?;
        self.pool
            .admit_fixture(&http, self.payer.clone(), retry, challenge)
            .await
    }
    async fn close(self) {
        drop(self.pool);
        self.worker.await.unwrap();
        self.server.abort();
    }
}
async fn fixture() -> Fixture {
    fixture_with_held_response(false).await
}

#[tokio::test]
async fn managed_payment_binds_the_original_offer_even_with_wide_metadata() {
    let f = fixture().await;
    let http = crate::network::NetworkContext::new(Default::default())
        .unwrap()
        .with_test_root(crate::test_tls::CA)
        .http(
            &crate::network::IsolationId::evm(&f.payer.address).unwrap(),
            &f.url,
            None,
        )
        .unwrap();
    let original = format!(
        r#"{{"scheme":"exact","network":"eip155:8453","asset":"{USDC}","amount":"7","payTo":"0x0000000000000000000000000000000000000003","maxTimeoutSeconds":60,"extra":{{"name":"USD Coin","version":"2","opaque":1e400}},"outputSchema":{{"example":18446744073709551617}}}}"#
    );
    let app = Router::new().route(
        "/wide",
        get({
            let original = original.clone();
            let payer = f.payer.address.clone();
            move |headers: HeaderMap| {
                let original = original.clone();
                let payer = payer.clone();
                async move {
                    let bytes = STANDARD
                        .decode(headers["payment-signature"].as_bytes())
                        .unwrap();
                    let mut fields: std::collections::BTreeMap<String, &RawValue> =
                        serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(fields.remove("accepted").unwrap().get(), original);
                    let payload = serde_json::to_value(fields).unwrap();
                    assert_eq!(
                        crate::test_signatures::recover_exact(&payload).to_string(),
                        payer
                    );
                    assert_eq!(payload["payload"]["authorization"]["value"], "7");
                    "paid"
                }
            }
        }),
    );
    let (address, server) = crate::test_tls::serve(app).await;
    let url = format!("https://{address}/wide");
    for (offer, allowed) in [
        (original.replace(r#""7""#, r#""101""#), false),
        (
            original.replace(r#""outputSchema":"#, r#""amount":"7","outputSchema":"#),
            false,
        ),
        (original.clone(), true),
    ] {
        let body =
            format!(r#"{{"x402Version":2,"resource":{{"url":"{url}"}},"accepts":[null,{offer}]}}"#);
        let response = axum::http::Response::builder()
            .status(402)
            .header("payment-required", STANDARD.encode(body))
            .body(Vec::<u8>::new())
            .unwrap()
            .into();
        let result = match crate::payment::bound_challenge(response, 4096, None).await {
            Ok(challenge) => {
                f.pool
                    .admit_fixture(
                        &http,
                        f.payer.clone(),
                        http.get(&url).build().unwrap(),
                        challenge,
                    )
                    .await
            }
            Err(error) => Err(error),
        };
        assert_eq!(
            matches!(result, Ok(PaymentOutcome::Signed(..))),
            allowed,
            "{result:?}"
        );
        assert!(!matches!(result, Ok(PaymentOutcome::Handoff(_))));
        let hashes: Vec<String> = f
            .db()
            .prepare("SELECT requirements_hash FROM payment_attempts")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        if allowed {
            assert_eq!(hashes, [keccak256(original.as_bytes()).to_string()]);
        } else {
            assert!(hashes.is_empty());
        }
    }
    server.abort();
    f.close().await;
}

#[tokio::test]
async fn managed_payment_rejects_conflicting_wide_v1_before_admission() {
    use crate::payment::{PaidClient, PinError, X402Version};
    let f = fixture().await;
    let signed = f.signed.clone();
    let app = Router::new().route("/pay", get(move |headers: HeaderMap| {
        let signed = signed.clone();
        async move {
            if headers.contains_key("x-payment") || headers.contains_key("payment-signature") {
                signed.fetch_add(1, Ordering::SeqCst);
                return "paid".into_response();
            }
            let header = serde_json::json!({"x402Version":1,"accepts":[{
                "scheme":"exact","network":"base","asset":USDC,"maxAmountRequired":"7",
                "resource":"https://localhost/pay","description":"legacy fixture","mimeType":"application/json",
                "payTo":format!("0x{:040x}",3),"maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}
            }]}).to_string();
            let body = header.replacen('{', r#"{"annotation":1e400,"#, 1).replace(r#""7""#, r#""8""#);
            (StatusCode::PAYMENT_REQUIRED,[("payment-required",STANDARD.encode(header))],body).into_response()
        }
    }));
    let (address, server) = crate::test_tls::serve(app).await;
    let client =
        PaidClient::managed(Arc::new(f.pool.clone())).with_x402_version(Some(X402Version::V1));
    let mut request = f.route();
    request.url = format!("https://{address}/pay");
    let error = client.execute(request).await.unwrap_err();
    client.drain().await;
    drop(client);
    assert_eq!(
        error.downcast_ref::<PinError>(),
        Some(&PinError::AmbiguousJson),
        "{error:#}"
    );
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    assert_eq!(
        f.db()
            .query_row("SELECT count(*) FROM payment_attempts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    server.abort();
    f.close().await;
}

#[tokio::test]
async fn managed_cleartext_request_cannot_create_payment_liability() {
    let f = fixture().await;
    let client = crate::payment::PaidClient::managed(Arc::new(f.pool.clone()));
    let mut request = f.route();
    request.url = request.url.replacen("https:", "http:", 1);
    let error = client.execute(request).await.unwrap_err();
    client.drain().await;
    drop(client);
    assert!(
        error
            .chain()
            .any(|cause| cause.to_string() == "provider URLs require HTTPS"),
        "{error:#}"
    );
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    assert_eq!(
        f.db()
            .query_row("SELECT count(*) FROM payment_attempts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    f.close().await;
}

#[tokio::test]
async fn managed_payment_header_overflow_creates_no_liability_or_dispatch() {
    let f = fixture().await;
    let http = crate::network::NetworkContext::new(Default::default())
        .unwrap()
        .with_test_root(crate::test_tls::CA)
        .http(
            &crate::network::IsolationId::evm(&f.payer.address).unwrap(),
            &f.url,
            None,
        )
        .unwrap();
    let mut retry = http.get(&f.url).build().unwrap();
    let challenge = http.execute(retry.try_clone().unwrap()).await.unwrap();
    for index in 0.. {
        let name =
            reqwest::header::HeaderName::from_bytes(format!("x-field-{index}").as_bytes()).unwrap();
        if retry
            .headers_mut()
            .try_insert(
                name,
                reqwest::header::HeaderValue::from_static("capacity-secret"),
            )
            .is_err()
        {
            break;
        }
    }
    let error = f
        .pool
        .admit_fixture(&http, f.payer.clone(), retry, challenge)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("representation capacity"));
    assert_eq!(
        crate::payment::ResponseFacts::from_error(&error)
            .unwrap()
            .provider,
        Some(StatusCode::PAYMENT_REQUIRED)
    );
    assert!(
        crate::payment::present_api_error(&error)
            .unwrap()
            .contains("reduce request headers")
    );
    assert!(!format!("{error:#?}").contains("capacity-secret"));
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    let db = f.db();
    assert_eq!(
        db.query_row("SELECT count(*) FROM payment_attempts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT balance FROM wallets WHERE id=?1",
            [&f.payer.wallet],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "2"
    );
    drop(db);
    f.close().await;
}
async fn fixture_with_held_response(hold: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let mut store = super::super::store::Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let pool = crate::rotation::test_capacity::declare_and_allocate!(
        store,
        "advisory",
        crate::rotation::test_capacity::two_reserves("5"),
        Some(U256::from(100)),
        0
    )
    .unwrap();
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    let (wallet, address): (String, String) = db
        .query_row(
            "SELECT id,address FROM wallets ORDER BY sequence LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    db.execute(
        "UPDATE wallets SET role='ACTIVE',balance='2' WHERE id=?1",
        [&wallet],
    )
    .unwrap();
    db.execute(
        "UPDATE reserve_claims SET wallet_id=NULL,generation=generation+1 WHERE wallet_id=?1",
        [&wallet],
    )
    .unwrap();
    let signed = Arc::new(AtomicUsize::new(0));
    let observed = signed.clone();
    let received = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let (notify, barrier) = (received.clone(), release.clone());
    let state_path = dir.path().join("state/state.sqlite");
    let app = Router::new().route("/pay",get(move |headers: HeaderMap| {
        let (signed,path,notify,barrier) = (observed.clone(),state_path.clone(),notify.clone(),barrier.clone());
        async move {
            if let Some(signature) = headers.get("payment-signature") {
                let payload: Value = serde_json::from_slice(&STANDARD.decode(signature.as_bytes()).unwrap()).unwrap();
                let nonce = payload["payload"]["authorization"]["nonce"].as_str().unwrap();
                let db = rusqlite::Connection::open(path).unwrap();
                assert_eq!(db.query_row("SELECT count(*) FROM payment_attempts WHERE nonce=?1",[nonce],|r|r.get::<_,i64>(0)).unwrap(),1);
                signed.fetch_add(1,Ordering::SeqCst);
                notify.notify_one();
                if hold { barrier.acquire().await.unwrap().forget(); }
                return "paid".into_response();
            }
            let challenge = serde_json::json!({"x402Version":2,"resource":{"url":"https://example.com/pay"},"accepts":[{"scheme":"exact","network":"eip155:8453","asset":USDC,"amount":"7","payTo":"0x0000000000000000000000000000000000000003","maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}}]});
            (StatusCode::PAYMENT_REQUIRED,[("payment-required",STANDARD.encode(serde_json::to_vec(&challenge).unwrap()))]).into_response()
        }
    }));
    let timestamp = now().unwrap();
    let app = app.route("/rpc", post(move |Json(request): Json<Value>| async move {
        let result = match request["method"].as_str().unwrap() {
            "eth_chainId" => serde_json::json!("0x2105"),
            "eth_getBlockByNumber" => {
                let tag = request["params"][0].as_str().unwrap();
                let height = if matches!(tag, "latest" | "finalized") { 100 } else { u64::from_str_radix(&tag[2..], 16).unwrap() };
                serde_json::json!({"number":format!("0x{height:x}"),"hash":format!("0x{height:064x}"),"timestamp":format!("0x{timestamp:x}")})
            },
            "eth_call" => {
                let value = if request["params"][0]["data"].as_str().unwrap().starts_with("0x70a08231") { 0 } else { 1 };
                serde_json::json!(format!("0x{value:064x}"))
            },
            method => panic!("unexpected fixture method {method}"),
        };
        Json(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
    }));
    let listener = crate::test_tls::listener().await;
    let url = format!("https://{}/pay", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (store, worker) = StoreHandle::spawn(store);
    let pool = ManagedPool::new(
        store,
        pool,
        BaseRpc::new("http://127.0.0.1:1").unwrap(),
        SpendPolicy {
            max_atomic: Some(U256::from(100)),
        },
    )
    .unwrap();
    Fixture {
        dir,
        pool,
        payer: PaymentCandidateHandle { wallet, address },
        url,
        signed,
        #[cfg(unix)]
        received,
        #[cfg(unix)]
        release,
        worker,
        server,
    }
}

#[tokio::test]
async fn qualification_canonical_loop_ignores_bad_historical_readiness_and_resolves_later_wallet() {
    let mut f = fixture().await;
    f.pool.base = BaseRpc::new(&f.url.replace("/pay", "/rpc")).unwrap();
    f.pay().await.unwrap().signed().text().await.unwrap();
    let other: PaymentCandidateHandle = f
        .db()
        .query_row(
            "SELECT id,address FROM wallets WHERE id!=?1",
            [&f.payer.wallet],
            |r| {
                Ok(PaymentCandidateHandle {
                    wallet: r.get(0)?,
                    address: r.get(1)?,
                })
            },
        )
        .unwrap();
    let wallet = other.wallet.clone();
    f.pool
        .store
        .call(move |s| s.record_credit(&wallet, "5000000", "fixture", 100))
        .await
        .unwrap();
    let http = crate::network::NetworkContext::new(Default::default())
        .unwrap()
        .with_test_root(crate::test_tls::CA)
        .http(
            &crate::network::IsolationId::evm(&other.address).unwrap(),
            &f.url,
            None,
        )
        .unwrap();
    let request = http.get(&f.url).build().unwrap();
    let challenge = http.execute(request.try_clone().unwrap()).await.unwrap();
    f.pool
        .admit_fixture(&http, other, request, challenge)
        .await
        .unwrap()
        .signed()
        .text()
        .await
        .unwrap();
    f.db().execute("UPDATE funding_jobs SET readiness_requirement='1',readiness_support='malformed',readiness_disputed=NULL WHERE wallet_id=?1",[&f.payer.wallet]).unwrap();
    // Invoke the same qualification observation loop used by maintenance, without
    // installing a process-global spending guard in this unfunded fixture.
    f.pool.qualification_observation(true).await.unwrap();
    assert_eq!(
        f.db()
            .query_row(
                "SELECT count(*) FROM payment_resolutions WHERE outcome='USED'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        2
    );
    assert_eq!(
        f.db()
            .query_row(
                "SELECT count(*) FROM payment_attempts WHERE state='POSSIBLY_SUBMITTED'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    f.close().await;
}
#[tokio::test]
async fn malformed_text_address_hands_off_without_signing_to_a_healthy_sibling() {
    for estimate in ["100", "0"] {
        let mut f = fixture().await;
        let other: PaymentCandidateHandle = f
            .db()
            .query_row(
                "SELECT id,address FROM wallets WHERE id!=?1",
                [&f.payer.wallet],
                |r| {
                    Ok(PaymentCandidateHandle {
                        wallet: r.get(0)?,
                        address: r.get(1)?,
                    })
                },
            )
            .unwrap();
        let healthy = other.wallet.clone();
        f.pool
            .store
            .call(move |s| s.record_credit(&healthy, "5000000", "fixture", 100))
            .await
            .unwrap();
        f.db()
            .execute("UPDATE wallets SET balance=?1", [estimate])
            .unwrap();
        f.db()
            .execute(
                "UPDATE wallets SET address='invalid EVM address' WHERE id=?1",
                [&f.payer.wallet],
            )
            .unwrap();
        let initial = f
            .pool
            .next_candidate(None, i64::MAX, &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(initial.wallet, other.wallet);
        assert_eq!(initial.address, other.address);
        let PaymentOutcome::Handoff(selected) = f.pay().await.unwrap() else {
            panic!("expected unsigned handoff")
        };
        assert_eq!(selected.wallet, other.wallet);
        assert_eq!(selected.address, other.address);
        assert_eq!(f.signed.load(Ordering::SeqCst), 0);
        assert_eq!(
            f.db()
                .query_row("SELECT count(*) FROM payment_attempts", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap(),
            0
        );
        f.payer = selected;
        assert!(f.pay().await.unwrap().signed().status().is_success());
        assert_eq!(f.signed.load(Ordering::SeqCst), 1);
        let attempted: Vec<String> = f
            .db()
            .prepare("SELECT wallet_id FROM payment_attempts")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(attempted, vec![other.wallet]);
        f.close().await;
    }
}

#[tokio::test]
async fn old_low_missing_and_malformed_estimates_and_readiness_do_not_gate_signing() {
    let f = fixture().await;
    for estimate in ["100", "2", "", "malformed"] {
        let db = f.db();
        db.execute("UPDATE wallets SET balance=?1,block_height=1,block_hash='old',unresolved_exposure='malformed' WHERE id=?2",rusqlite::params![estimate,f.payer.wallet]).unwrap();
        db.execute(
            "UPDATE funding_jobs SET readiness_support='malformed',readiness_disputed='old'",
            [],
        )
        .unwrap();
        drop(db);
        assert!(f.pay().await.unwrap().signed().status().is_success());
        let after: String = f
            .db()
            .query_row(
                "SELECT balance FROM wallets WHERE id=?1",
                [&f.payer.wallet],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            after,
            match estimate {
                "100" => "93",
                "2" => "0",
                other => other,
            }
        );
    }
    assert_eq!(f.signed.load(Ordering::SeqCst), 4);
    f.db()
        .execute(
            "UPDATE wallets SET balance=x'ff' WHERE id=?1",
            [&f.payer.wallet],
        )
        .unwrap();
    assert!(f.pay().await.unwrap().signed().status().is_success());
    assert_eq!(f.signed.load(Ordering::SeqCst), 5);
    f.close().await;
}

#[tokio::test]
async fn failed_journal_rolls_back_estimate_and_discloses_no_signature() {
    let f = fixture().await;
    f.db().execute_batch("CREATE TRIGGER reject_attempt BEFORE INSERT ON payment_attempts BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    assert!(f.pay().await.is_err());
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    let (balance, count): (String, i64) = f
        .db()
        .query_row(
            "SELECT balance,(SELECT count(*) FROM payment_attempts) FROM wallets WHERE id=?1",
            [&f.payer.wallet],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((balance.as_str(), count), ("2", 0));
    f.close().await;
}

#[tokio::test]
async fn concurrent_signatures_keep_unique_journals_and_one_debit_each() {
    let f = fixture().await;
    f.db()
        .execute(
            "UPDATE wallets SET balance='100' WHERE id=?1",
            [&f.payer.wallet],
        )
        .unwrap();
    let (a, b) = tokio::join!(f.pay(), f.pay());
    a.unwrap();
    b.unwrap();
    let (balance,count,nonces): (String,i64,i64) = f.db().query_row("SELECT balance,(SELECT count(*) FROM payment_attempts),(SELECT count(DISTINCT nonce) FROM payment_attempts) FROM wallets WHERE id=?1",[&f.payer.wallet],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!((balance.as_str(), count, nonces), ("86", 2, 2));
    f.close().await;
}

#[tokio::test]
async fn estimate_replacement_during_signing_is_used_without_revision_gate() {
    let mut f = fixture().await;
    let path = f.dir.path().join("state/state.sqlite");
    let wallet = f.payer.wallet.clone();
    f.pool.test_admission_hook = Some(Arc::new(move |stage| {
        let (path, wallet) = (path.clone(), wallet.clone());
        Box::pin(async move {
            if let AdmissionTestStage::Signed {
                nonce,
                valid_before,
            } = stage
            {
                assert!(!nonce.is_empty());
                assert!(valid_before > now().unwrap());
                let db = rusqlite::Connection::open(path).unwrap();
                db.execute("UPDATE wallets SET balance='50' WHERE id=?1", [wallet])
                    .unwrap();
            }
        })
    }));
    assert!(f.pay().await.unwrap().signed().status().is_success());
    assert_eq!(
        f.db()
            .query_row(
                "SELECT balance FROM wallets WHERE id=?1",
                [&f.payer.wallet],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "43"
    );
    f.close().await;
}

#[tokio::test]
async fn revoked_authority_at_commit_still_prevents_disclosure() {
    let mut f = fixture().await;
    let path = f.dir.path().join("state/state.sqlite");
    f.pool.test_admission_hook = Some(Arc::new(move |stage| {
        let path = path.clone();
        Box::pin(async move {
            if let AdmissionTestStage::Signed { .. } = stage {
                rusqlite::Connection::open(path)
                    .unwrap()
                    .execute("UPDATE pools SET payment_limit='1'", [])
                    .unwrap();
            }
        })
    }));
    assert!(f.pay().await.is_err());
    assert_eq!(f.signed.load(Ordering::SeqCst), 0);
    assert_eq!(
        f.db()
            .query_row("SELECT count(*) FROM payment_attempts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    f.close().await;
}

#[tokio::test]
async fn new_advisory_authorization_can_resolve_and_unknown_estimate_refreshes_to_zero() {
    let mut f = fixture().await;
    f.db()
        .execute(
            "UPDATE wallets SET balance='' WHERE id=?1",
            [&f.payer.wallet],
        )
        .unwrap();
    assert!(f.pay().await.unwrap().signed().status().is_success());
    let endpoint = f.url.replace("/pay", "/rpc");
    f.pool.base = BaseRpc::new(&endpoint).unwrap();
    let pool = f.pool.pool.clone();
    let query = f
        .pool
        .store
        .call(move |s| s.chain_query(&pool))
        .await
        .unwrap();
    let view = f.pool.base.view(query).await.unwrap();
    let pool = f.pool.pool.clone();
    f.pool
        .store
        .call(move |s| s.publish_scoped_evidence(&pool, view))
        .await
        .unwrap();
    let (balance, pending, resolutions): (String,i64,i64) = f.db().query_row("SELECT balance,(SELECT count(*) FROM payment_attempts WHERE state='POSSIBLY_SUBMITTED'),(SELECT count(*) FROM payment_resolutions) FROM wallets WHERE id=?1",[&f.payer.wallet],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!((balance.as_str(), pending, resolutions), ("0", 0, 1));
    f.close().await;
}

#[cfg(unix)]
#[path = "crash_tests.rs"]
mod crash_tests;
#[cfg(unix)]
#[path = "io_failure_tests.rs"]
mod io_failure_tests;
#[path = "ownership_tests.rs"]
mod ownership_tests;
