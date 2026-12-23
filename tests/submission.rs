use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, Uri},
    response::IntoResponse,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};
use x402_treazury::{
    rotation::{
        base::now,
        store::Store,
        transaction::{
            BroadcastTransaction, PreparedTransaction, SubmissionOutcome, TransactionFacts,
            TransactionPresence, TransactionSubmission,
        },
    },
    treasury::submission::GrpcSubmission,
};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;
fn varint(mut n: u64) -> Vec<u8> {
    let mut v = vec![];
    while n >= 128 {
        v.push(n as u8 | 128);
        n >>= 7;
    }
    v.push(n as u8);
    v
}
fn bytes(tag: u8, v: &[u8]) -> Vec<u8> {
    [vec![tag << 3 | 2], varint(v.len() as u64), v.to_vec()].concat()
}
fn number(tag: u8, n: u64) -> Vec<u8> {
    [vec![tag << 3], varint(n)].concat()
}
fn frame(v: Vec<u8>) -> Vec<u8> {
    [vec![0], (v.len() as u32).to_be_bytes().to_vec(), v].concat()
}
#[path = "support/zcash_transaction.rs"]
mod zcash_transaction;
#[derive(Clone)]
struct Mock {
    tip_unavailable: Arc<AtomicBool>,
    tips: Arc<AtomicUsize>,
    mode: Arc<AtomicU8>,
    blocks: Arc<AtomicUsize>,
    sends: Arc<Mutex<Vec<Vec<u8>>>>,
    raw: Vec<u8>,
    txid: String,
    hash: Vec<u8>,
}
async fn rpc(State(s): State<Mock>, uri: Uri, body: Bytes) -> impl IntoResponse {
    let mode = s.mode.load(Ordering::SeqCst);
    let mut status = "0";
    let response = match uri.path().rsplit('/').next().unwrap() {
        "GetLightdInfo" => bytes(4, if mode == 4 { b"test" } else { b"main" }),
        "GetLatestBlock" => {
            s.tips.fetch_add(1, Ordering::SeqCst);
            if s.tip_unavailable.load(Ordering::SeqCst) {
                status = "14";
            }
            number(1, if mode == 5 { 500 } else { 499 })
        }
        "SendTransaction" => {
            s.sends.lock().unwrap().push(body.to_vec());
            if mode == 3 {
                std::future::pending::<()>().await;
            }
            if mode == 2 {
                status = "14";
                vec![]
            } else {
                bytes(
                    2,
                    if mode == 1 {
                        b"DUMMY_SUBMISSION_SECRET"
                    } else {
                        s.txid.as_bytes()
                    },
                )
            }
        }
        "GetTransaction" => {
            if mode == 6 || mode == 15 {
                status = if mode == 6 { "5" } else { "14" };
                vec![]
            } else {
                [
                    bytes(1, if mode == 7 { b"conflicting" } else { &s.raw }),
                    number(
                        2,
                        if mode == 14 {
                            u64::MAX
                        } else if mode >= 8 {
                            490
                        } else {
                            0
                        },
                    ),
                ]
                .concat()
            }
        }
        "GetBlock" => {
            let call = s.blocks.fetch_add(1, Ordering::SeqCst);
            // Fork during lookup, absent tx, wrong height, malformed hash,
            // and a failed canonical recheck must all remain unresolved.
            if mode == 16 || (mode == 13 && call > 0) {
                status = "14";
            }
            [
                number(2, if mode == 11 { 489 } else { 490 }),
                bytes(
                    3,
                    if mode == 12 {
                        &[1; 31]
                    } else if mode == 9 && call > 0 {
                        &[2; 32]
                    } else {
                        &[1; 32]
                    },
                ),
                bytes(7, &bytes(2, if mode == 10 { &[0; 32] } else { &s.hash })),
            ]
            .concat()
        }
        _ => {
            status = "12";
            vec![]
        }
    };
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/grpc".parse().unwrap());
    headers.insert("grpc-status", status.parse().unwrap());
    if status != "0" {
        headers.insert("grpc-message", "DUMMY_SUBMISSION_SECRET".parse().unwrap());
    }
    (
        headers,
        if status == "0" {
            frame(response)
        } else {
            vec![]
        },
    )
}
#[tokio::test]
async fn explicit_sender_checks_identity_network_expiry_and_lookup_without_retries() {
    let raw = zcash_transaction::raw(500);
    let tx = Transaction::read(raw.as_slice(), BranchId::Nu5).unwrap();
    let state = Mock {
        tip_unavailable: Arc::new(AtomicBool::new(false)),
        tips: Arc::new(AtomicUsize::new(0)),
        mode: Arc::new(AtomicU8::new(0)),
        blocks: Arc::new(AtomicUsize::new(0)),
        sends: Arc::new(Mutex::new(vec![])),
        raw: raw.clone(),
        txid: zcash_transaction::txid(500),
        hash: tx.txid().as_ref().to_vec(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(rpc).with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"test-wallet",
    )
    .unwrap();
    store
        .bind_operation_recipient("op", "0x0000000000000000000000000000000000000001")
        .unwrap();
    store.accept_preparation("op", None, 60, None).unwrap();
    let facts = TransactionFacts {
        txid: zcash_transaction::txid(500),
        expiry_height: 500,
        amount_zatoshis: 50,
        fee_zatoshis: 10,
        deadline: Some(now().unwrap() + 600),
    };
    store
        .prepare_with_facts("op", 1, b"calculated", &raw, Some(facts))
        .unwrap();
    let prepared = PreparedTransaction::load(&store, "op").unwrap();
    // Different endpoints: lookup must work even if the submission endpoint fails.
    let mut sender = GrpcSubmission::new(endpoint.clone(), endpoint.clone()).unwrap();
    for mode in [4, 5] {
        state.mode.store(mode, Ordering::SeqCst);
        assert!(sender.preflight(&prepared, false).await.is_err());
        assert_eq!(store.operation("op").unwrap().attempts, 0);
        assert_eq!(
            store.prepared_bytes("op").unwrap().as_slice(),
            raw.as_slice()
        );
        assert!(state.sends.lock().unwrap().is_empty());
    }
    let mut unavailable =
        GrpcSubmission::new("http://127.0.0.1:1".into(), endpoint.clone()).unwrap();
    assert!(unavailable.preflight(&prepared, false).await.is_err());
    assert_eq!(store.operation("op").unwrap().attempts, 0);
    state.mode.store(0, Ordering::SeqCst);
    state.tip_unavailable.store(true, Ordering::SeqCst);
    assert!(sender.preflight(&prepared, false).await.is_err());
    assert_eq!(store.operation("op").unwrap().attempts, 0);
    assert!(state.sends.lock().unwrap().is_empty());
    state.tip_unavailable.store(false, Ordering::SeqCst);
    sender.preflight(&prepared, false).await.unwrap();
    let tips = state.tips.load(Ordering::SeqCst);
    // An unsigned tip outage after successful preflight cannot strand the first
    // send after intent: no further readiness read belongs on that path.
    state.tip_unavailable.store(true, Ordering::SeqCst);
    assert_eq!(
        sender
            .submit(
                BroadcastTransaction::request(&mut store, "op", now().unwrap(), 499, true).unwrap()
            )
            .await
            .unwrap(),
        SubmissionOutcome::Accepted
    );
    assert_eq!(state.sends.lock().unwrap()[0], frame(bytes(1, &raw)));
    assert_eq!(state.tips.load(Ordering::SeqCst), tips);
    state.tip_unavailable.store(false, Ordering::SeqCst);
    // A consumed preflight cannot be reused even with a healthy endpoint.
    let intent =
        BroadcastTransaction::request(&mut store, "op", now().unwrap(), 499, true).unwrap();
    assert_eq!(
        sender.submit(intent).await.unwrap(),
        SubmissionOutcome::Unknown
    );
    assert_eq!(state.sends.lock().unwrap().len(), 1);
    assert_eq!(state.tips.load(Ordering::SeqCst), tips);
    // Preflight for a different operation cannot authorize this send and is consumed.
    let mut other_store = Store::create(
        &dir.path().join("other-state"),
        &dir.path().join("other-key"),
        1,
        b"other-wallet",
    )
    .unwrap();
    other_store
        .bind_operation_recipient("other", "0x0000000000000000000000000000000000000001")
        .unwrap();
    other_store
        .accept_preparation("other", None, 60, None)
        .unwrap();
    other_store
        .prepare_with_facts(
            "other",
            1,
            b"calculated-other",
            &raw,
            Some(TransactionFacts {
                txid: zcash_transaction::txid(500),
                expiry_height: 500,
                amount_zatoshis: 50,
                fee_zatoshis: 10,
                deadline: Some(now().unwrap() + 600),
            }),
        )
        .unwrap();
    let other = PreparedTransaction::load(&other_store, "other").unwrap();
    sender.preflight(&other, false).await.unwrap();
    let mismatched_tips = state.tips.load(Ordering::SeqCst);
    let intent =
        BroadcastTransaction::request(&mut store, "op", now().unwrap(), 499, true).unwrap();
    assert_eq!(
        sender.submit(intent).await.unwrap(),
        SubmissionOutcome::Unknown
    );
    assert_eq!(state.sends.lock().unwrap().len(), 1);
    assert_eq!(state.tips.load(Ordering::SeqCst), mismatched_tips);
    let other_intent =
        BroadcastTransaction::request(&mut other_store, "other", now().unwrap(), 499, true)
            .unwrap();
    assert_eq!(
        sender.submit(other_intent).await.unwrap(),
        SubmissionOutcome::Unknown
    );
    assert_eq!(state.sends.lock().unwrap().len(), 1);
    assert_eq!(state.tips.load(Ordering::SeqCst), mismatched_tips);
    for mode in [1, 2] {
        state.mode.store(mode, Ordering::SeqCst);
        sender.preflight(&prepared, true).await.unwrap();
        assert_eq!(
            sender
                .submit(
                    BroadcastTransaction::request(&mut store, "op", now().unwrap(), 499, true)
                        .unwrap()
                )
                .await
                .unwrap(),
            SubmissionOutcome::Unknown
        );
    }
    assert_eq!(state.sends.lock().unwrap().len(), 3); // never implicit retries
    let attempts = store.operation("op").unwrap().attempts;
    for (mode, want) in [
        (0, TransactionPresence::Mempool),
        (6, TransactionPresence::Absent),
        (8, TransactionPresence::Confirmed { height: 490 }),
    ] {
        state.mode.store(mode, Ordering::SeqCst);
        state.blocks.store(0, Ordering::SeqCst);
        assert_eq!(sender.lookup(&prepared).await.unwrap(), want);
        assert!(
            store.operation_pending("op").unwrap(),
            "lookup alone never settles accounting"
        );
    }
    for mode in [4, 7, 9, 10, 11, 12, 13, 14, 15, 16] {
        state.mode.store(mode, Ordering::SeqCst);
        state.blocks.store(0, Ordering::SeqCst);
        let error = sender.lookup(&prepared).await.unwrap_err();
        assert!(!format!("{error:#}").contains("DUMMY_SUBMISSION_SECRET"));
        if mode == 15 {
            assert!(
                error
                    .to_string()
                    .contains("lookup unavailable (Unavailable)")
            );
        }
        assert!(store.operation_pending("op").unwrap());
        assert_eq!(store.operation("op").unwrap().attempts, attempts);
        assert_eq!(store.prepared_bytes("op").unwrap().as_slice(), raw);
        assert_eq!(state.sends.lock().unwrap().len(), 3);
    }
    state.mode.store(3, Ordering::SeqCst);
    sender.preflight(&prepared, true).await.unwrap();
    let intent =
        BroadcastTransaction::request(&mut store, "op", now().unwrap(), 499, true).unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), sender.submit(intent))
            .await
            .is_err()
    );
    assert_eq!(state.sends.lock().unwrap().len(), 4);
    assert_eq!(
        store.operation("op").unwrap().submission,
        "BROADCAST_REQUESTED"
    );
    assert!(store.operation_pending("op").unwrap());
    let mut split = GrpcSubmission::new("http://127.0.0.1:1".into(), endpoint).unwrap();
    state.mode.store(0, Ordering::SeqCst);
    assert_eq!(
        split.lookup(&prepared).await.unwrap(),
        TransactionPresence::Mempool
    );
    server.abort();
}
