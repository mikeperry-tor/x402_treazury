//! RPC-level coverage of balance acquisition and independent historical anchors.
#[path = "logging_tests.rs"]
mod logging;
use super::*;
use axum::{Json, Router, routing::post};
use std::sync::{Arc, Mutex};

type Requests = Arc<Mutex<Vec<Value>>>;

async fn fixture(reorg: bool) -> (BaseRpc, Requests, tokio::task::JoinHandle<()>, u64) {
    fixture_nonce(reorg, 1).await
}

async fn fixture_nonce(
    reorg: bool,
    nonce: u64,
) -> (BaseRpc, Requests, tokio::task::JoinHandle<()>, u64) {
    fixture_timestamp(reorg, nonce, now().unwrap()).await
}

async fn fixture_timestamp(
    reorg: bool,
    nonce: u64,
    stamp: u64,
) -> (BaseRpc, Requests, tokio::task::JoinHandle<()>, u64) {
    let requests = Requests::default();
    let head = Arc::new(std::sync::atomic::AtomicU64::new(100));
    let app = Router::new().route("/", post({
        let requests = requests.clone();
        move |Json(v): Json<Value>| {
            let (requests, head) = (requests.clone(), head.clone());
            async move {
                let mut requests = requests.lock().unwrap();
                requests.push(v.clone());
                let result = match v["method"].as_str().unwrap() {
                    "eth_chainId" => json!("0x2105"),
                    "eth_getBlockByNumber" => {
                        let tag = v["params"][0].as_str().unwrap();
                        let height = if tag == "latest" {
                            head.load(std::sync::atomic::Ordering::SeqCst)
                        } else if tag == "finalized" {
                            head.load(std::sync::atomic::Ordering::SeqCst) - 12
                        } else {
                            u64::from_str_radix(&tag[2..], 16).unwrap()
                        };
                        let repeated = requests.iter().filter(|r| r["method"] == "eth_getBlockByNumber" && r["params"][0] == "0x58").count() > 1;
                        let hash = if reorg && height == 88 && repeated { 999 } else { height };
                        let timestamp = if height <= 100 { stamp - 60 } else { stamp };
                        json!({"number":format!("0x{height:x}"), "hash":format!("0x{hash:064x}"), "timestamp":format!("0x{timestamp:x}")})
                    },
                    "eth_call" => {
                        assert_eq!(v["params"][1]["requireCanonical"], true);
                        if v["params"][0]["data"].as_str().unwrap().starts_with("0x70a08231") {
                            json!(format!("0x{:064x}", 10))
                        } else {
                            // Advance while scanning historical authorization state.
                            assert_eq!(v["params"][1]["blockHash"], format!("0x{:064x}", 88));
                            head.store(200, std::sync::atomic::Ordering::SeqCst);
                            json!(format!("0x{nonce:064x}"))
                        }
                    },
                    method => panic!("unexpected RPC {method}"),
                };
                Json(json!({"jsonrpc":"2.0", "id":v["id"], "result":result}))
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc = BaseRpc::new(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (rpc, requests, server, stamp)
}

fn query(history: bool) -> ChainQuery {
    let payer = format!("0x{:040x}", 1);
    ChainQuery {
        wallets: vec![("wallet".into(), payer.clone())],
        pending: if history {
            vec![PendingAuthorization {
                id: "attempt".into(),
                wallet: "wallet".into(),
                payer,
                nonce: format!("0x{:064x}", 1),
                valid_before: u64::MAX,
            }]
        } else {
            vec![]
        },
        captures: BTreeMap::from([("wallet".into(), capture("wallet", None))]),
    }
}

pub(super) fn capture(wallet: &str, checkpoint: Option<Anchor>) -> EvidenceCapture {
    EvidenceCapture {
        namespace: uuid::Uuid::new_v4(),
        wallet: wallet.into(),
        generation: 0,
        endpoint_generations: BTreeMap::new(),
        checkpoint,
        previous: None,
        previous_confirmed_covered: false,
    }
}

fn anchor(height: u64) -> Anchor {
    Anchor {
        height,
        hash: format!("0x{height:064x}"),
    }
}

fn header_reads(requests: &Requests, height: u64) -> usize {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| {
            request["method"] == "eth_getBlockByNumber"
                && request["params"][0] == format!("0x{height:x}")
        })
        .count()
}

#[tokio::test]
async fn captured_and_acquired_anchors_share_post_balance_checks_across_wallets() {
    let (rpc, requests, server, _stamp) = fixture(false).await;
    let mut query = query(false);
    query
        .wallets
        .push(("second".into(), format!("0x{:040x}", 2)));
    for wallet in ["wallet", "second"] {
        let captured = capture(wallet, Some(anchor(88)));
        query.captures.insert(wallet.into(), captured);
    }
    let view = rpc.view(query).await.unwrap();
    assert_eq!(view.balance_certificates.len(), 2);

    assert_eq!(
        header_reads(&requests, 88),
        2,
        "initial header and one post-state recheck"
    );
    assert_eq!(header_reads(&requests, 100), 1);
    assert_eq!(requests.lock().unwrap().len(), 10);
    server.abort();
}

#[tokio::test]
async fn shared_header_recheck_preserves_current_financial_checkpoint_conflict_scope() {
    let (rpc, _, server, _) = fixture(true).await;
    let mut query = query(false);
    query
        .captures
        .insert("wallet".into(), capture("wallet", Some(anchor(88))));
    let error = rpc.view(query).await.err().unwrap();
    let conflict = error.downcast_ref::<EvidenceConflict>().unwrap();
    assert_eq!(conflict.wallet, "wallet");
    assert_eq!(conflict.anchor, anchor(88));
    assert!(conflict.financial_checkpoint);
    assert!(!conflict.latest_only);
    server.abort();
}

#[tokio::test]
async fn shared_height_still_compares_each_captured_hash() {
    let (rpc, requests, server, _) = fixture(false).await;
    let mut query = query(false);
    let conflicting = Anchor {
        height: 88,
        hash: anchor(999).hash,
    };
    query.captures.insert(
        "wallet".into(),
        capture("wallet", Some(conflicting.clone())),
    );
    let error = rpc.view(query).await.err().unwrap();
    let conflict = error.downcast_ref::<EvidenceConflict>().unwrap();
    assert_eq!(conflict.anchor, conflicting);
    assert!(conflict.financial_checkpoint);
    assert_eq!(header_reads(&requests, 88), 2);
    server.abort();
}

#[tokio::test]
async fn historical_resolution_and_compatibility_share_identical_anchors() {
    let (rpc, requests, server, _) = fixture(false).await;
    let mut query = query(true);
    query.wallets.clear();
    let captured = capture("wallet", Some(anchor(88)));
    query.captures.insert("wallet".into(), captured.clone());
    let view = rpc.view(query).await.unwrap();
    assert_eq!(header_reads(&requests, 88), 2);
    assert!(view.balances.is_empty());
    assert!(view.diagnostic_reads().is_empty());
    assert!(view.balance_certificates.is_empty());
    assert_eq!(view.anchor, anchor(88));
    {
        let requests = requests.lock().unwrap();
        let methods: Vec<_> = requests
            .iter()
            .map(|r| r["method"].as_str().unwrap())
            .collect();
        assert_eq!(
            methods,
            [
                "eth_chainId",
                "eth_getBlockByNumber",
                "eth_getBlockByNumber",
                "eth_getBlockByNumber",
                "eth_call",
                "eth_getBlockByNumber"
            ]
        );
        assert_eq!(requests[1]["params"][0], "latest");
        assert_eq!(requests[2]["params"][0], "finalized");
        assert_eq!(requests[3]["params"][0], "0x58");
        // Resolution, finalized and captured anchors coincide and share one recheck.
        assert_eq!(requests[5]["params"][0], "0x58");
    }
    server.abort();
}

#[tokio::test]
async fn duplicate_wallet_reads_cannot_overwrite_certificates() {
    let (rpc, _, server, _) = fixture(false).await;
    let mut request = query(false);
    request.wallets.push(request.wallets[0].clone());
    assert!(rpc.view(request).await.is_err());
    let mut diagnostic = query(false);
    diagnostic.captures.clear();
    let view = rpc.view(diagnostic).await.unwrap();
    assert_eq!(view.balances.len(), 1);
    assert!(view.balance_certificates.is_empty());
    assert!(view.validate_balance_bindings().is_err());
    server.abort();
}

#[tokio::test]
async fn balance_only_reads_one_header_pair_and_rechecks_both_anchors() {
    let (rpc, requests, server, _stamp) = fixture(false).await;
    let view = rpc.view(query(false)).await.unwrap();
    let observation = view.balance_certificates["wallet"].observation();
    assert_eq!(observation.confirmed.anchor.height, 88);
    assert_eq!(observation.latest.anchor.height, 100);

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 8, "no redundant admission header fetches");
    let headers: Vec<_> = requests
        .iter()
        .filter(|r| r["method"] == "eth_getBlockByNumber")
        .map(|r| r["params"][0].as_str().unwrap())
        .collect();
    assert_eq!(headers, ["latest", "finalized", "0x58", "0x58", "0x64"]);
    let balances: Vec<_> = requests
        .iter()
        .filter(|r| r["method"] == "eth_call")
        .map(|r| r["params"][1]["blockHash"].as_str().unwrap())
        .collect();
    assert_eq!(
        balances,
        [
            observation.confirmed.anchor.hash.as_str(),
            observation.latest.anchor.hash.as_str()
        ]
    );
    server.abort();
}

#[tokio::test]
async fn combined_history_acquires_new_admission_headers_without_relabeling_resolution() {
    let (rpc, requests, server, stamp) = fixture(false).await;
    let view = rpc.view(query(true)).await.unwrap();
    let observation = view.balance_certificates["wallet"].observation();
    assert_eq!(
        view.resolutions["attempt"].anchor.as_ref().unwrap().height,
        88
    );
    assert_eq!(view.resolutions["attempt"].block_time, stamp - 60);
    assert_eq!(observation.confirmed.anchor.height, 188);
    assert_eq!(observation.latest.anchor.height, 200);

    let requests = requests.lock().unwrap();
    let headers: Vec<_> = requests
        .iter()
        .filter(|r| r["method"] == "eth_getBlockByNumber")
        .map(|r| r["params"][0].as_str().unwrap())
        .collect();
    assert_eq!(
        headers,
        [
            "latest",
            "finalized",
            "0x58",
            "latest",
            "finalized",
            "0xbc",
            "0x58",
            "0xbc",
            "0xc8"
        ]
    );
    let balances: Vec<_> = requests
        .iter()
        .filter(|r| {
            r["method"] == "eth_call"
                && r["params"][0]["data"]
                    .as_str()
                    .unwrap()
                    .starts_with("0x70a08231")
        })
        .map(|r| r["params"][1]["blockHash"].as_str().unwrap())
        .collect();
    assert_eq!(
        balances,
        [
            observation.confirmed.anchor.hash.as_str(),
            observation.latest.anchor.hash.as_str()
        ]
    );
    server.abort();
}

#[tokio::test]
async fn balance_only_rejects_anchor_replacement_after_balance_reads() {
    let (rpc, _, server, _) = fixture(true).await;
    let error = rpc.view(query(false)).await.err().unwrap();
    assert!(
        error
            .to_string()
            .contains("Base view changed during reconciliation")
    );
    server.abort();
}

#[tokio::test]
async fn unused_authorization_requires_strictly_later_confirmed_time_for_release() {
    for offset in [-1i64, 0, 1] {
        let (rpc, requests, server, stamp) = fixture_nonce(false, 0).await;
        let confirmed_time = stamp - 60;
        let mut query = query(true);
        query.wallets.clear();
        query.pending[0].valid_before = confirmed_time.checked_add_signed(offset).unwrap();
        query
            .captures
            .insert("wallet".into(), capture("wallet", Some(anchor(88))));
        let view = rpc.view(query).await.unwrap();
        assert!(
            view.balances.is_empty()
                && view.diagnostic_reads().is_empty()
                && view.balance_certificates.is_empty()
        );
        if offset < 0 {
            assert_eq!(view.released, ["attempt"]);
            let resolution = &view.resolutions["attempt"];
            assert_eq!(resolution.outcome, AuthorizationOutcome::ExpiredUnused);
            assert_eq!(resolution.anchor.as_ref(), Some(&anchor(88)));
            assert_eq!(resolution.block_time, confirmed_time);
            let certificate = &view.resolution_certificates["attempt"];
            assert_eq!(certificate.outcome(), &AuthorizationOutcome::ExpiredUnused);
            assert_eq!(certificate.anchor(), &anchor(88));
            assert_eq!(certificate.block_time(), confirmed_time);
        } else {
            assert!(
                view.released.is_empty()
                    && view.resolutions.is_empty()
                    && view.resolution_certificates.is_empty(),
                "equal/future expiry must preserve authorization liability"
            );
        }
        let reads = requests.lock().unwrap();
        assert_eq!(
            reads.len(),
            6,
            "historical proof shares one resolution/finalized recheck without balances"
        );
        assert_eq!(reads[4]["params"][1]["blockHash"], anchor(88).hash);
        assert_eq!(reads[5]["params"][0], "0x58");
        drop(reads);
        server.abort();
    }
}

#[tokio::test]
async fn invalid_authorization_boolean_fails_before_admission_balance_reads() {
    let (rpc, requests, server, _) = fixture_nonce(false, 2).await;
    let error = rpc
        .view(query(true))
        .await
        .err()
        .expect("non-boolean nonce result must fail");
    assert!(
        error.downcast_ref::<RpcFailure>().is_some(),
        "malformed RPC evidence must retain its typed failure"
    );
    let reads = requests.lock().unwrap();
    assert_eq!(
        reads.len(),
        5,
        "invalid historical evidence must stop before fresh admission headers or balances"
    );
    assert_eq!(reads[0]["method"], "eth_chainId");
    assert_eq!(reads[1]["params"][0], "latest");
    assert_eq!(reads[2]["params"][0], "finalized");
    assert_eq!(reads[3]["params"][0], "0x58");
    assert_eq!(reads[4]["method"], "eth_call");
    assert!(
        !reads[4]["params"][0]["data"]
            .as_str()
            .unwrap()
            .starts_with("0x70a08231")
    );
    drop(reads);
    server.abort();
}

#[tokio::test]
async fn old_and_host_future_blocks_do_not_veto_chain_observation() {
    for stamp in [61, now().unwrap() + 3600] {
        let (rpc, _, server, _) = fixture_timestamp(false, 1, stamp).await;
        let view = rpc.view(query(false)).await.unwrap();
        assert_eq!(
            view.balance_certificates["wallet"]
                .observation()
                .confirmed
                .anchor
                .height,
            88
        );
        assert_eq!(
            view.balance_certificates["wallet"]
                .observation()
                .latest
                .anchor
                .height,
            100
        );
        server.abort();
    }
}
