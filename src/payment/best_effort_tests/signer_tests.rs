use super::*;
use rusqlite::OptionalExtension;

#[derive(Clone, Copy)]
enum Fault {
    Damaged(WalletSignerFailure),
    KeyQuery,
    JournalWrite,
}

#[derive(Clone, Copy)]
enum Call {
    Routed(&'static str),
    Manual,
    Prebound,
}

#[derive(Clone, Copy)]
enum Outcome {
    Fallback,
    Terminal,
    SignedThenDamaged,
}

async fn signer_flow(role: &str, fault: Fault, call: Call, sole: bool, outcome: Outcome) {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"fixture",
    )
    .unwrap();
    let pool = crate::rotation::test_capacity::declare_and_allocate!(
        state,
        "pool",
        crate::rotation::test_capacity::two_reserves("5"),
        Some(U256::from(1_000_000)),
        0
    )
    .unwrap();
    let db_path = dir.path().join("state/state.sqlite");
    let db = rusqlite::Connection::open(&db_path).unwrap();
    let mut wallets = db
        .prepare("SELECT id,address FROM wallets ORDER BY sequence")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .into_iter();
    let first = wallets.next().unwrap();
    let second = wallets.next().unwrap();
    let mixed = matches!(outcome, Outcome::SignedThenDamaged);
    let ((damaged, damaged_address), (healthy, healthy_address)) = if mixed {
        (second, first)
    } else {
        (first, second)
    };
    for wallet in [&damaged, &healthy] {
        state
            .record_credit(wallet, "5000000", "fixture", 100)
            .unwrap();
    }
    let set_role = |wallet: &str, role: &str| {
        db.execute("UPDATE wallets SET role=?2 WHERE id=?1", (wallet, role))
            .unwrap();
        if role != "READY" {
            db.execute(
                "UPDATE reserve_claims SET wallet_id=NULL,generation=generation+1 WHERE wallet_id=?1",
                [wallet],
            )
            .unwrap();
        }
    };
    set_role(&damaged, role);
    if sole {
        set_role(&healthy, "RETIRED");
    } else if mixed {
        set_role(&healthy, "ACTIVE");
    } else if role == "ACTIVE" {
        // Serving through a previously promoted wallet cannot change the active role.
        set_role(&healthy, "RETAINED");
    }
    match fault {
        Fault::Damaged(WalletSignerFailure::InvalidCiphertextType) => {
            db.execute("UPDATE wallets SET key='fixture' WHERE id=?1", [&damaged])
                .unwrap();
        }
        Fault::Damaged(WalletSignerFailure::Unseal) => {
            db.execute(
                "UPDATE wallets SET key=zeroblob(60) WHERE id=?1",
                [&damaged],
            )
            .unwrap();
        }
        Fault::Damaged(WalletSignerFailure::InvalidKey) => {
            state
                .set_wallet_secret_for_test(&pool, &damaged, &[0; 32])
                .unwrap();
        }
        Fault::Damaged(WalletSignerFailure::AddressMismatch) => {
            let other_key = state.wallet_secret(&pool, &healthy).unwrap();
            state
                .set_wallet_secret_for_test(&pool, &damaged, &other_key)
                .unwrap();
        }
        Fault::KeyQuery => {
            db.execute("ALTER TABLE wallets RENAME COLUMN key TO fixture_key", [])
                .unwrap();
        }
        Fault::JournalWrite => {
            db.execute_batch(
                "CREATE TRIGGER reject_payment_journal BEFORE INSERT ON payment_attempts
                 BEGIN SELECT RAISE(ABORT, 'fixture journal write failure'); END;",
            )
            .unwrap();
        }
    }
    let wallet_state = || -> (String, String, bool, bool) {
        db.query_row(
            "SELECT role,balance,low_balance,refresh_pending FROM wallets WHERE id=?1",
            [&damaged],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    };
    let claim_state = || -> Option<(String, i64)> {
        db.query_row(
            "SELECT slot,generation FROM reserve_claims WHERE wallet_id=?1",
            [&damaged],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .unwrap()
    };
    let initial = wallet_state();
    let initial_claim = claim_state();
    let f = Fixture {
        signed: Arc::default(),
        requests: Arc::default(),
        rejects: usize::from(mixed),
        wire: if mixed {
            Wire::ChangingSettlement
        } else {
            Wire::Settlement
        },
        db: db_path,
        rpc: Arc::default(),
        second_started: Arc::default(),
        release: Arc::default(),
        authority: None,
    };
    let listener = crate::test_tls::listener().await;
    let origin = format!("https://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/pay", any(seller))
        .with_state(f.clone());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<crate::test_tls::PeerAddr>(),
        )
        .await
        .unwrap();
    });
    let (store, worker) = StoreHandle::spawn(state);
    let manager = Arc::new(
        ManagedPool::new(
            store.clone(),
            pool,
            BaseRpc::new(&format!("{origin}/rpc")).unwrap(),
            SpendPolicy {
                max_atomic: Some(U256::from(1_000_000)),
            },
        )
        .unwrap(),
    );
    let client = PaidClient::managed(manager.clone());
    let method = match call {
        Call::Routed(method) => method,
        Call::Manual | Call::Prebound => "GET",
    };
    let mut route = RoutedRequest {
        json_media_type: None,
        headers: BTreeMap::from([
            ("idempotency-key".into(), "same-logical-call-key".into()),
            ("x-quote-id".into(), "same-quote".into()),
        ]),
        method: method.into(),
        url: format!("{origin}/pay"),
        query: BTreeMap::from([("original".into(), json!("same & bytes"))]),
        body: (method == "POST").then(|| json!({"original": [1, true, "same"]})),
    };
    let payment = async {
        match call {
            Call::Routed(_) => client.execute(route).await.map(drop),
            Call::Manual => {
                let mut headers = std::mem::take(&mut route.headers);
                headers.insert("Authorization".into(), "Bearer manual-secret".into());
                let headers =
                    crate::discovery::raw::ManualRawHeaders::parse(Some(&json!(headers))).unwrap();
                client.execute_manual_raw(route, headers).await.map(drop)
            }
            Call::Prebound => {
                let payer = manager
                    .next_candidate(None, i64::MAX, &[])
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(payer.wallet, damaged);
                let http = crate::test_tls::client(&route.url);
                let request = build_request(route).unwrap();
                let response = http.execute(request.try_clone().unwrap()).await.unwrap();
                manager
                    .admit_fixture(&http, payer, request, response)
                    .await
                    .map(drop)
            }
        }
    };
    let (result, logs) = crate::limits::tests::capture(tokio::time::timeout(
        std::time::Duration::from_secs(10),
        payment,
    ))
    .await;
    let result = result.expect("signer traversal must finish within the captured inventory");
    client.drain().await;
    let requests = f.requests.lock().unwrap().clone();
    let signed = f.signed.lock().unwrap().clone();
    let signed_count = usize::from(!matches!(outcome, Outcome::Terminal));
    assert_eq!(requests.len(), 1 + 2 * signed_count);
    assert_eq!(signed.len(), signed_count);
    if let Some((payer, _)) = signed.first() {
        assert_eq!(payer.to_lowercase(), healthy_address.to_lowercase());
    }
    for request in &requests[1..] {
        assert_eq!(
            (&request.1, &request.2, &request.3),
            (&requests[0].1, &requests[0].2, &requests[0].3)
        );
    }
    match outcome {
        Outcome::Fallback => {
            result.unwrap();
            assert_ne!(requests[0].0, requests[1].0);
            assert_eq!(requests[1].0, requests[2].0);
        }
        Outcome::SignedThenDamaged => {
            let error = result.unwrap_err();
            assert!(crate::payment::may_have_charged(&error));
            assert_eq!(
                error.downcast_ref::<WalletSignerFailure>(),
                Some(&WalletSignerFailure::Unseal)
            );
            assert_eq!(requests[0].0, requests[1].0);
            assert_ne!(requests[1].0, requests[2].0);
            assert_eq!(
                crate::output::ObservedPrice::from_error(&error)
                    .unwrap()
                    .amount,
                U256::from(200),
            );
            let (wallet, amount, state): (String, String, String) = db
                .query_row(
                    "SELECT wallet_id,amount,state FROM payment_attempts WHERE nonce=?1",
                    [&signed[0].1],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(wallet, healthy);
            assert_eq!(amount, "100");
            assert_eq!(state, "POSSIBLY_SUBMITTED");
            let signer_failure = logs
                .lines()
                .find(|line| line.contains("failure_kind=\"damaged_payment_signer\""))
                .unwrap();
            assert!(signer_failure.contains("WARN"));
            assert!(signer_failure.contains(&format!("wallet_id={damaged}")));
            assert!(signer_failure.contains("authorization_may_charge=true"));
            assert!(
                !logs
                    .to_lowercase()
                    .contains(&damaged_address.to_lowercase())
            );
            assert!(
                !logs
                    .to_lowercase()
                    .contains(&healthy_address.to_lowercase())
            );
        }
        Outcome::Terminal => {
            let error = result.unwrap_err();
            match fault {
                Fault::Damaged(reason) => {
                    assert_eq!(error.downcast_ref::<WalletSignerFailure>(), Some(&reason));
                    assert_eq!(
                        crate::payment::error::ExchangeError::capture(&error).private_handoff,
                        matches!(call, Call::Manual)
                    );
                    assert!(!crate::payment::may_have_charged(&error));
                }
                Fault::KeyQuery | Fault::JournalWrite => {
                    assert!(error.is::<rusqlite::Error>());
                    assert!(!error.is::<WalletSignerFailure>());
                    assert_eq!(
                        crate::payment::may_have_charged(&error),
                        matches!(fault, Fault::JournalWrite)
                    );
                }
            }
        }
    }
    assert_eq!(wallet_state(), initial);
    assert_eq!(claim_state(), initial_claim);
    for table in ["payment_attempts", "payment_admission_evidence"] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            signed_count as i64,
        );
    }
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM payment_attempts WHERE wallet_id=?1",
            [&damaged],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        0,
    );
    assert_eq!(
        store
            .call(|state| Ok(state.funding_jobs()?.len()))
            .await
            .unwrap(),
        2
    );
    drop(client);
    drop(manager);
    drop(store);
    worker.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn damaged_signer_fallback_uses_fresh_wallet_bound_challenges() {
    for (role, method) in [("ACTIVE", "GET"), ("READY", "POST"), ("RETAINED", "HEAD")] {
        for reason in [
            WalletSignerFailure::Unseal,
            WalletSignerFailure::AddressMismatch,
        ] {
            signer_flow(
                role,
                Fault::Damaged(reason),
                Call::Routed(method),
                false,
                Outcome::Fallback,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn damaged_signer_stops_at_sole_private_prebound_and_nonreplayable_payers() {
    for (reason, call, sole) in [
        (
            WalletSignerFailure::InvalidCiphertextType,
            Call::Routed("GET"),
            true,
        ),
        (WalletSignerFailure::AddressMismatch, Call::Manual, false),
        (WalletSignerFailure::InvalidKey, Call::Prebound, false),
        (WalletSignerFailure::Unseal, Call::Routed("PUT"), false),
    ] {
        signer_flow(
            "ACTIVE",
            Fault::Damaged(reason),
            call,
            sole,
            Outcome::Terminal,
        )
        .await;
    }
}

#[tokio::test]
async fn storage_failures_do_not_trigger_damaged_signer_fallback() {
    for fault in [Fault::KeyQuery, Fault::JournalWrite] {
        signer_flow(
            "ACTIVE",
            fault,
            Call::Routed("GET"),
            false,
            Outcome::Terminal,
        )
        .await;
    }
}

#[tokio::test]
async fn damaged_final_signer_preserves_the_first_signed_authorization() {
    if crate::test_log_capture::run_in_child(
        "payment::best_effort_tests::signer_tests::damaged_final_signer_preserves_the_first_signed_authorization",
    ) {
        return;
    }
    signer_flow(
        "READY",
        Fault::Damaged(WalletSignerFailure::Unseal),
        Call::Routed("POST"),
        false,
        Outcome::SignedThenDamaged,
    )
    .await;
}
