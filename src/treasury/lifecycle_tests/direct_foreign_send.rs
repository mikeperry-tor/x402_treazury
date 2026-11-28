//! Foreign acceptance and dry preview retain a source owner without NEAR availability.
use super::*;
use crate::direct_swap::{Config, Service};
use axum::{
    Json, Router,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct ObservedSubmission {
    inner: submission::GrpcSubmission,
    submitted: tokio::sync::mpsc::UnboundedSender<()>,
}
impl TransactionSubmission for ObservedSubmission {
    async fn preflight(&mut self, tx: &PreparedTransaction, retry: bool) -> Result<()> {
        self.inner.preflight(tx, retry).await
    }
    async fn submit(&mut self, tx: BroadcastTransaction) -> Result<SubmissionOutcome> {
        let result = self.inner.submit(tx).await?;
        self.submitted.send(()).unwrap();
        Ok(result)
    }
    async fn lookup(&mut self, tx: &PreparedTransaction) -> Result<TransactionPresence> {
        self.inner.lookup(tx).await
    }
}

struct NoForeignSpend;
impl TransactionSubmission for NoForeignSpend {
    async fn submit(&mut self, _: BroadcastTransaction) -> Result<SubmissionOutcome> {
        panic!("admission and preview must not submit")
    }
    async fn lookup(&mut self, _: &PreparedTransaction) -> Result<TransactionPresence> {
        panic!("admission and preview must not inspect source transactions")
    }
}

#[tokio::test(flavor = "current_thread")]
async fn foreign_preview_acceptance_and_native_only_source_recovery_preserve_bound_work() {
    let (dir, net, mut owner, endpoint) = funded_fixture(2).await;
    // Keep this fixture's already-scanned SDK snapshot stable while checking dry
    // preview. Submission still uses the real synthetic-chain gRPC boundary.
    owner.sync_settings = None;
    let store = owner.store.clone();
    let treasury_id = owner.status().await.unwrap().treasury_id;
    let quote_calls = Arc::new(AtomicUsize::new(0));
    let status_calls = Arc::new(AtomicUsize::new(0));
    let calls = quote_calls.clone();
    let statuses = status_calls.clone();
    let app=Router::new()
        .route("/v0/tokens",get(||async{Json(json!([
            {"assetId":"nep141:zec.omft.near","blockchain":"zec","decimals":8,"symbol":"ZEC"},
            {"assetId":"foreign:usd","blockchain":"foreign","decimals":6,"symbol":"USD"}
        ]))}))
        .route("/v0/quote",post(move |Json(request):Json<Value>|{
            assert_eq!(request["quoteWaitingTimeMs"], 3000);
            let calls=calls.clone();
            async move {
                calls.fetch_add(1,Ordering::SeqCst);
                assert_eq!(request["swapType"],"EXACT_OUTPUT");
                assert_eq!(request["amount"],"5000000");
                let input = match request["recipient"].as_str().unwrap() {
                    "customer-destination" => "50000".into(),
                    "oversized-quote" => alloy_primitives::U256::MAX.to_string(),
                    _ => panic!("unexpected quote recipient"),
                };
                let mut response=json!({"quoteRequest":request,"quote":{"amountIn":input,"minAmountIn":"49500","amountOut":"5000000","minAmountOut":"5000000"}});
                if response["quoteRequest"]["dry"]==false {
                    response["quote"]["depositAddress"]=json!(DEPOSIT);
                    response["quote"]["deadline"]=response["quoteRequest"]["deadline"].clone();
                }
                Json(response)
            }
        }))
        .route("/v0/status",get(move ||{
            let statuses=statuses.clone();
            async move { statuses.fetch_add(1,Ordering::SeqCst); Json(json!({"status":"PENDING_DEPOSIT"})) }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let http = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (treasury, commands) = super::super::actor::channel();
    let actor_stop = CancellationToken::new();
    let actor = tokio::spawn(owner.run_commands(commands, NoForeignSpend, actor_stop.clone()));
    let service = Service::new(
        store.clone(),
        treasury.clone(),
        crate::rotation::near::NearClient::synthetic_at(&origin).unwrap(),
        serde_json::from_value(json!({"auto_fund":false,"poll_seconds":1})).unwrap(),
    );
    let config = Config {
        send: true,
        max_send_zec: Some("0.001".into()),
        ..Default::default()
    };
    let destination = json!({"asset_id":"foreign:usd","chain":"foreign","amount":"5000000","recipient":"customer-destination"});
    let before = store.call(|s| Ok(s.snapshot()?.0)).await.unwrap();
    let preview = service
        .invoke(
            "owner",
            &config,
            "x402_treazury_swap_preview",
            destination.clone(),
        )
        .await
        .unwrap();
    assert_eq!(preview["executable"], false);
    assert!(preview["quote"]["deposit"].is_null());
    assert_eq!(
        store.call(|s| Ok(s.snapshot()?.0)).await.unwrap(),
        before,
        "dry preview must not derive an address or save an SDK snapshot"
    );
    store
        .call(|s| {
            assert!(s.direct_request("owner", "send", "accepted").is_err());
            assert!(!s.status()?.outgoing_pending);
            Ok(())
        })
        .await
        .unwrap();
    let mut request = destination.clone();
    request["request_id"] = json!("accepted");
    let accepted = service
        .invoke("owner", &config, "x402_treazury_swap_send", request.clone())
        .await
        .unwrap();
    let operation = accepted["operation"]["id"].as_str().unwrap().to_owned();
    assert_eq!(accepted["operation"]["quote"]["request"]["dry"], false);
    assert_eq!(accepted["operation"]["quote"]["deposit"], DEPOSIT);
    assert_eq!(accepted["operation"]["quote"]["input"], "50000");
    let duplicate = service
        .invoke("owner", &config, "x402_treazury_swap_send", request.clone())
        .await
        .unwrap();
    assert_eq!(duplicate["operation"]["id"], operation);
    assert_eq!(
        quote_calls.load(Ordering::SeqCst),
        2,
        "identical acceptance may not mint another executable quote"
    );
    let mut conflicting = request.clone();
    conflicting["recipient"] = json!("different-recipient");
    assert!(
        service
            .invoke("owner", &config, "x402_treazury_swap_send", conflicting)
            .await
            .is_err()
    );
    let mut denied = request;
    denied["request_id"] = json!("too-small");
    let denied_config = Config {
        send: true,
        max_send_zec: Some("0.00059999".into()),
        ..Default::default()
    };
    assert!(
        service
            .invoke(
                "owner",
                &denied_config,
                "x402_treazury_swap_send",
                denied.clone()
            )
            .await
            .is_err()
    );
    let rejected = service
        .invoke("owner", &config, "x402_treazury_swap_send", denied.clone())
        .await
        .unwrap();
    assert_eq!(rejected["operation"]["state"], "rejected_debit_limit");
    assert!(rejected["operation"]["quote"].is_null());
    assert!(rejected["operation"]["authority"].is_null());
    assert!(rejected["source"]["source_error"].is_string());
    assert_eq!(rejected["source"]["preparation_accepted"], false);
    let rejected_id = rejected["operation"]["id"].as_str().unwrap().to_owned();
    denied["recipient"] = json!("different-recipient");
    assert!(
        service
            .invoke("owner", &config, "x402_treazury_swap_send", denied)
            .await
            .is_err()
    );
    let mut oversized = destination;
    oversized["recipient"] = json!("oversized-quote");
    oversized["request_id"] = json!("oversized-quote");
    assert!(
        service
            .invoke(
                "owner",
                &config,
                "x402_treazury_swap_send",
                oversized.clone()
            )
            .await
            .is_err()
    );
    let oversized_rejection = service
        .invoke("owner", &config, "x402_treazury_swap_send", oversized)
        .await
        .unwrap();
    assert_eq!(
        oversized_rejection["operation"]["state"],
        "rejected_debit_limit"
    );
    assert!(oversized_rejection["operation"]["quote"].is_null());
    assert!(oversized_rejection["operation"]["authority"].is_null());
    assert_eq!(oversized_rejection["source"]["preparation_accepted"], false);
    assert_eq!(quote_calls.load(Ordering::SeqCst), 4);
    store
        .call(|s| {
            assert!(
                s.direct_request("owner", "send", "too-small")?
                    .authority
                    .is_none()
            );
            assert!(!s.status()?.outgoing_pending);
            assert!(s.funding_jobs()?.is_empty());
            assert!(s.status()?.pools.is_empty());
            Ok(())
        })
        .await
        .unwrap();
    // Reopen accepted work without NEAR. The first actor had no scan transport
    // while verifying dry preview; source preparation needs its real SDK sync.
    actor_stop.cancel();
    drop((service, treasury, store));
    actor.await.unwrap().unwrap();
    let mut owner = Treasury::open_with_network(
        dir.path().join("state"),
        dir.path().join("key"),
        treasury_id.clone(),
        TreasuryNetwork::Synthetic,
    )
    .await
    .unwrap();
    owner.configure_sync(SyncSettings::new(endpoint.clone(), 2).unwrap());
    let store = owner.store.clone();
    let (treasury, commands) = super::super::actor::channel();
    let (submitted, mut broadcast) = tokio::sync::mpsc::unbounded_channel();
    let sender = ObservedSubmission {
        inner: submission::GrpcSubmission::with_network(
            endpoint.clone(),
            endpoint,
            TreasuryNetwork::Synthetic,
        )
        .unwrap(),
        submitted,
    };
    let actor_stop = CancellationToken::new();
    let actor = tokio::spawn(owner.run_commands(commands, sender, actor_stop.clone()));
    let source_only = Service::native(store.clone(), treasury.clone(), 1);
    for (request_id, rejection) in [
        ("too-small", rejected),
        ("oversized-quote", oversized_rejection),
    ] {
        let saved = source_only
            .invoke(
                "owner",
                &config,
                "x402_treazury_swap_status",
                json!({"kind":"send","request_id":request_id}),
            )
            .await
            .unwrap();
        assert_eq!(saved["operation"], rejection["operation"]);
        assert!(saved["source"]["operation"].is_null());
    }
    let service_stop = CancellationToken::new();
    let progress = tokio::spawn({
        let service = source_only.clone();
        let stop = service_stop.clone();
        async move { service.run(stop).await }
    });
    assert!(
        broadcast.recv().await.is_some(),
        "persisted foreign source failed to submit without a NEAR backend"
    );
    treasury.preview_address().await.unwrap(); // Command barrier after journal publication.
    service_stop.cancel();
    progress.await.unwrap().unwrap();
    assert!(
        broadcast.try_recv().is_err(),
        "source owner must not duplicate submission"
    );
    assert_eq!(quote_calls.load(Ordering::SeqCst), 4);
    assert_eq!(
        status_calls.load(Ordering::SeqCst),
        0,
        "native-only recovery cannot perform provider I/O"
    );
    let saved = operation.clone();
    store
        .call(move |s| {
            let prepared = PreparedTransaction::load(s, &saved)?;
            assert_eq!(
                prepared.network_identity()?,
                crate::network::IsolationId::direct_swap(&treasury_id, &saved)
            );
            assert_eq!(prepared.facts().unwrap().amount_zatoshis, 50_000);
            assert_eq!(s.direct_send_binding(&saved)?.unwrap().recipient, DEPOSIT);
            assert_eq!(s.operation(&saved)?.submission, "BROADCAST");
            assert!(matches!(
                s.direct_send_action(&rejected_id, None)?,
                crate::rotation::store::direct_swap::DirectSendAction::NoAutomaticAction
            ));
            assert!(s.operation(&rejected_id).is_err());
            assert!(s.funding_jobs()?.is_empty());
            assert!(s.status()?.pools.is_empty());
            Ok(())
        })
        .await
        .unwrap();
    assert!(net.chain.read().await.taddr_request_log().is_empty());
    actor_stop.cancel();
    drop((source_only, treasury, store));
    actor.await.unwrap().unwrap();
    http.abort();
}

#[tokio::test]
async fn direct_refund_status_checks_exact_receiver_amount_owner_and_scan() {
    use crate::direct_swap::route::{Asset, SwapType, ZEC, request_on, validate_quote_on};
    use crate::rotation::store::{DirectSendAuthority, SyncPhase};

    let (_dir, net, mut owner, endpoint) = funded_fixture(2).await;
    let stop = CancellationToken::new();
    let store = owner.store_handle();
    let (id, unrelated_id) = store.call(|s| {
        let send = s.reserve_direct(
            "owner", "send", "refund", json!({"asset_id":"foreign:usd","chain":"foreign","amount":"1000","recipient":"destination"})
        )?.0;
        let unrelated = s.reserve_native("other", "receive", "unrelated", json!({"amount":"20000"}))?.0;
        Ok((send.id, unrelated.id))
    }).await.unwrap();
    let refund = owner.direct_address(id.clone()).await.unwrap();
    let unrelated = owner.direct_address(unrelated_id).await.unwrap();
    let start = now().unwrap();
    let deadline = start + 3600;
    let origin = Asset {
        asset_id: ZEC.into(),
        blockchain: "zec".into(),
        decimals: 8,
        symbol: "ZEC".into(),
        metadata: Default::default(),
    };
    let destination = Asset {
        asset_id: "foreign:usd".into(),
        blockchain: "foreign".into(),
        decimals: 6,
        symbol: "USD".into(),
        metadata: Default::default(),
    };
    let chain = owner.network.chain();
    let request = request_on(
        &chain,
        &origin,
        &destination,
        "destination",
        &refund,
        "1000",
        SwapType::ExactOutput,
        100,
        deadline,
        false,
    )
    .unwrap();
    let response = json!({"quoteRequest":request,"quote":{"amountIn":"50000","minAmountIn":"49500","amountOut":"1000","minAmountOut":"1000","depositAddress":DEPOSIT,"deadline":request["deadline"]}});
    let quote = validate_quote_on(&chain, request, response, start).unwrap();
    let saved_id = id.clone();
    store
        .call(move |s| {
            s.accept_direct_send(
                &saved_id,
                Some(serde_json::to_value(quote)?),
                DirectSendAuthority {
                    max_debit_zatoshis: None,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let prepared = owner
        .prepare(PrepareRequest {
            managed_funding: None,
            operation_id: id.clone(),
            pool_id: None,
            recipient: DEPOSIT.into(),
            amount_zatoshis: 50_000,
            deadline: Some(deadline),
        })
        .await
        .unwrap();
    let height = u64::from(net.chain.read().await.tip());
    let saved_id = id.clone();
    store
        .call(move |s| {
            s.request_broadcast(&saved_id, start, height, false)?;
            s.save_direct_status(
                &saved_id,
                json!({"provider":{"status":"REFUNDED","swapDetails":{"refundedAmount":"20000"}}}),
            )
        })
        .await
        .unwrap();
    assert!(
        owner
            .direct_refund_receipt("other".into(), id.clone())
            .await
            .is_err()
    );

    for (address, amount, confirmed, status) in [
        (&unrelated, 20_000, 0, "unverified"),
        (&refund, 20_000, 20_000, "confirmed"),
    ] {
        let tx = net.funding_transaction(vec![(address, amount, None)]).await;
        {
            let mut chain = net.chain.write().await;
            chain.mine_block(vec![tx]);
            chain.mine_empty_blocks(1);
        }
        owner.sync_once(&stop).await.unwrap();
        let result = owner
            .direct_refund_receipt("owner".into(), id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.evidence["status"], status);
        assert_eq!(result.evidence["confirmed_zatoshis"], confirmed);
    }
    let saved_id = id.clone();
    store
        .call(move |s| {
            s.save_direct_status(
                &saved_id,
                json!({"provider":{"status":"REFUNDED","swapDetails":{"refundedAmount":"21000"}}}),
            )
        })
        .await
        .unwrap();
    let mismatched = owner
        .direct_refund_receipt("owner".into(), id.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mismatched.evidence["status"], "unverified");
    assert_eq!(mismatched.evidence["expected_zatoshis"], 21_000);
    store
        .call(|s| s.set_sync_phase(SyncPhase::Syncing))
        .await
        .unwrap();
    assert!(
        owner
            .direct_refund_receipt("owner".into(), id.clone())
            .await
            .is_err()
    );
    let saved_id = id.clone();
    store
        .call(move |s| {
            assert_eq!(s.operation(&saved_id)?.attempts, 1);
            assert_eq!(s.prepared_bytes(&saved_id)?.as_slice(), prepared.bytes());
            assert!(s.funding_jobs()?.is_empty());
            s.save_direct_status(
                &saved_id,
                json!({"provider":{"status":"REFUNDED","swapDetails":{"refundedAmount":"20000"}}}),
            )
        })
        .await
        .unwrap();
    assert!(net.chain.read().await.taddr_request_log().is_empty());
    owner.sync_once(&stop).await.unwrap();
    let (treasury, commands) = super::super::actor::channel();
    let sender = submission::GrpcSubmission::with_network(
        endpoint.clone(),
        endpoint,
        TreasuryNetwork::Synthetic,
    )
    .unwrap();
    let actor = tokio::spawn(owner.run_commands(commands, sender, stop.clone()));
    let service = Service::native(store.clone(), treasury, 1);
    let result = service
        .invoke(
            "owner",
            &Config::default(),
            "x402_treazury_swap_status",
            json!({"operation_id":id,"refresh_provider":true}),
        )
        .await
        .unwrap();
    assert_eq!(result["provider_refresh"], "unavailable");
    assert_eq!(result["zec_refund"]["status"], "confirmed");
    stop.cancel();
    drop((service, store));
    actor.await.unwrap().unwrap();
}
