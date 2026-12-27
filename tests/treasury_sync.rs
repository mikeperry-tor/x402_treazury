#[path = "support/capacity.rs"]
mod capacity_fixture;
#[path = "treasury_sync/indexer_identity.rs"]
mod indexer_identity;
#[path = "treasury_sync/recovery.rs"]
mod recovery;
#[path = "treasury_sync/retirement.rs"]
mod retirement;
#[path = "support/zcash_transaction.rs"]
mod zcash_transaction;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, Uri},
    response::IntoResponse,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio_util::sync::CancellationToken;
use x402_treazury::{
    rotation::store::SyncPhase,
    treasury::{SyncSettings, Treasury},
};
#[path = "support/socks.rs"]
mod socks;
const TIP: u64 = 2_000_000;
const SEED: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

fn sync_diagnostics(fixture: &'static str) -> impl Fn(&str) {
    let enabled = std::env::var_os("X402_TEST_SYNC_DIAGNOSTICS").is_some_and(|v| v == "1");
    if enabled {
        static SUBSCRIBER: std::sync::Once = std::sync::Once::new();
        SUBSCRIBER.call_once(|| {
            // The focused, unfunded experiment needs events from spawned SDK
            // runtimes. Keep other SDK, transport and application targets off.
            tracing_subscriber::fmt()
                .with_env_filter("off,x402_treazury::treasury=debug,pepper_sync::sync=info")
                .with_ansi(false)
                .with_writer(std::io::stderr)
                .try_init()
                .expect("install focused treasury diagnostic subscriber");
        });
    }
    let started = std::time::Instant::now();
    move |phase| {
        if enabled {
            eprintln!(
                "treasury-sync fixture {fixture}: {phase}; elapsed_ms={}",
                started.elapsed().as_millis()
            );
        }
    }
}

// Minimal protobuf/gRPC fixture for an empty synthetic mainnet chain. No external
// endpoints, proving parameters, transactions or submission methods are involved.
fn varint(mut n: u64) -> Vec<u8> {
    let mut out = vec![];
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
    out
}
fn number(tag: u8, n: u64) -> Vec<u8> {
    [varint(u64::from(tag) << 3), varint(n)].concat()
}
fn bytes(tag: u8, b: &[u8]) -> Vec<u8> {
    [
        varint((u64::from(tag) << 3) | 2),
        varint(b.len() as u64),
        b.to_vec(),
    ]
    .concat()
}
fn take_varint(input: &mut &[u8]) -> u64 {
    let mut n = 0;
    let mut shift = 0;
    loop {
        let b = input[0];
        *input = &input[1..];
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return n;
        }
        shift += 7;
    }
}
fn fields(mut input: &[u8]) -> Vec<(u64, Vec<u8>)> {
    let mut out = vec![];
    while !input.is_empty() {
        let key = take_varint(&mut input);
        let value = if key & 7 == 2 {
            let len = take_varint(&mut input) as usize;
            let v = input[..len].to_vec();
            input = &input[len..];
            v
        } else {
            varint(take_varint(&mut input))
        };
        out.push((key >> 3, value));
    }
    out
}
fn height(input: &[u8]) -> u64 {
    fields(input)
        .into_iter()
        .find(|(tag, _)| *tag == 1)
        .map(|(_, v)| take_varint(&mut v.as_slice()))
        .unwrap_or(TIP)
}
fn hash(height: u64) -> Vec<u8> {
    [height.to_le_bytes().as_slice(), &[0; 24]].concat()
}
fn block(height: u64) -> Vec<u8> {
    [
        number(2, height),
        bytes(3, &hash(height)),
        bytes(4, &hash(height - 1)),
        bytes(8, &[]),
    ]
    .concat()
}
fn framed(message: Vec<u8>) -> Vec<u8> {
    [
        vec![0],
        (message.len() as u32).to_be_bytes().to_vec(),
        message,
    ]
    .concat()
}
#[derive(Clone)]
struct Mock {
    diagnostic_label: Option<&'static str>,
    chain: &'static str,
    tip: u64,
    final_tip: Option<u64>,
    ironwood: &'static [u8],
    calls: Arc<Mutex<Vec<String>>>,
    stall_blocks: Arc<AtomicBool>,
    delay_first: Arc<AtomicBool>,
    reuse_probe: Option<Arc<ReuseProbe>>,
    checkpoint_lock: Option<Arc<CheckpointLock>>,
    block_identity: Option<Arc<indexer_identity::Blocks>>,
}
// A real Pepper pool-recovery request made while holding the wallet write lock.
#[derive(Default)]
struct CheckpointLock {
    mismatched_range_served: AtomicBool,
    faithful: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[derive(Default)]
struct ReuseProbe {
    tip: std::sync::atomic::AtomicU64,
    hash: Mutex<Vec<u8>>,
    fail: AtomicBool,
    stall: AtomicBool,
    delay_once: AtomicBool,
}
async fn rpc(State(mock): State<Mock>, uri: Uri, body: Bytes) -> impl IntoResponse {
    let method = uri.path().rsplit('/').next().unwrap().to_owned();
    mock.calls.lock().unwrap().push(method.clone());
    let diagnostic = |phase: &str| {
        if let Some(label) = mock.diagnostic_label
            && std::env::var_os("X402_TEST_SYNC_DIAGNOSTICS").is_some_and(|v| v == "1")
        {
            let method = match method.as_str() {
                "GetLightdInfo" | "GetLatestBlock" | "GetBlock" | "GetBlockRange"
                | "GetTreeState" | "GetSubtreeRoots" | "GetMempoolStream" => method.as_str(),
                _ => "unsupported method",
            };
            eprintln!("treasury-sync fixture {label}: RPC {method}: {phase}");
        }
    };
    diagnostic("entered");
    if let Some(probe) = &mock.reuse_probe
        && method == "GetLightdInfo"
    {
        if probe.delay_once.swap(false, Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        }
        if probe.stall.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if probe.fail.load(Ordering::SeqCst) {
            let mut headers = HeaderMap::new();
            headers.insert("content-type", "application/grpc".parse().unwrap());
            headers.insert("grpc-status", "14".parse().unwrap());
            diagnostic("unavailable response prepared");
            return (headers, vec![]);
        }
    }
    let request = if body.len() >= 5 { &body[5..] } else { &[] };
    let messages = match method.as_str() {
        "GetLightdInfo" => vec![
            [
                bytes(4, mock.chain.as_bytes()),
                // The v7 sync engine requires the transparent/Ironwood-capable
                // lightwallet protocol; keep this fixture faithful to that contract.
                bytes(18, b"0.5.0"),
                number(5, 419_200),
                number(
                    7,
                    if let Some(blocks) = &mock.block_identity {
                        blocks.tip.load(Ordering::SeqCst)
                    } else if let Some(probe) = &mock.reuse_probe {
                        probe.tip.load(Ordering::SeqCst)
                    } else if mock
                        .calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|m| *m == "GetLightdInfo")
                        .count()
                        > 1
                    {
                        mock.final_tip.unwrap_or(mock.tip)
                    } else {
                        mock.tip
                    },
                ),
            ]
            .concat(),
        ],
        "GetLatestBlock" => {
            let (tip, hash) = if let Some(blocks) = &mock.block_identity {
                let tip = blocks.tip.load(Ordering::SeqCst);
                (tip, blocks.hash(tip))
            } else {
                mock.reuse_probe.as_ref().map_or_else(
                    || (mock.tip, hash(mock.tip)),
                    |p| (p.tip.load(Ordering::SeqCst), p.hash.lock().unwrap().clone()),
                )
            };
            vec![[number(1, tip), bytes(2, &hash)].concat()]
        }
        "GetBlock" => {
            let h = height(request);
            if let Some(probe) = &mock.checkpoint_lock
                && !probe.faithful.load(Ordering::SeqCst)
                && probe.mismatched_range_served.load(Ordering::SeqCst)
                && h == TIP - 3
            {
                probe.entered.notify_one();
                probe.release.notified().await;
            }
            vec![
                mock.block_identity
                    .as_ref()
                    .map_or_else(|| block(h), |blocks| blocks.block(h, true)),
            ]
        }
        "GetBlockRange" => {
            if mock.delay_first.swap(false, Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_secs(6)).await;
            }
            if mock.stall_blocks.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            let ids = fields(request);
            let start = height(&ids[0].1);
            let end = height(&ids[1].1);
            assert!(
                end >= start && end - start < 1000,
                "unexpected scan range {start}..{end}"
            );
            let mismatch = mock
                .checkpoint_lock
                .as_ref()
                .is_some_and(|probe| !probe.faithful.load(Ordering::SeqCst));
            if mismatch {
                mock.checkpoint_lock
                    .as_ref()
                    .unwrap()
                    .mismatched_range_served
                    .store(true, Ordering::SeqCst);
            }
            (start..=end)
                .map(|h| {
                    if mismatch && h == end {
                        // Keep the first block truthful: Pepper seeds its initial
                        // tree sizes from that block's metadata. Only the last
                        // empty block reports a spurious commitment, entering
                        // actual IncorrectTreeSize recovery under the wallet lock.
                        [
                            mock.block_identity
                                .as_ref()
                                .map_or_else(|| block(h), |blocks| blocks.block(h, false)),
                            bytes(8, &number(2, 1)),
                        ]
                        .concat()
                    } else {
                        mock.block_identity
                            .as_ref()
                            .map_or_else(|| block(h), |blocks| blocks.block(h, false))
                    }
                })
                .collect()
        }
        "GetTreeState" => {
            let h = height(request);
            let hash: String = mock
                .block_identity
                .as_ref()
                .map_or_else(|| hash(h), |blocks| blocks.hash(h))
                .iter()
                .rev()
                .map(|b| format!("{b:02x}"))
                .collect();
            vec![
                [
                    bytes(1, b"main"),
                    number(
                        2,
                        if mock.ironwood == b"wrong-height" {
                            h + 1
                        } else {
                            h
                        },
                    ),
                    bytes(3, hash.as_bytes()),
                    bytes(5, b"000000"),
                    bytes(6, b"000000"),
                    bytes(7, mock.ironwood),
                ]
                .concat(),
            ]
        }
        "GetSubtreeRoots" => vec![],
        "GetMempoolStream" => {
            diagnostic("intentionally pending before response headers");
            std::future::pending::<()>().await;
            vec![]
        }
        _ => {
            let mut headers = HeaderMap::new();
            headers.insert("content-type", "application/grpc".parse().unwrap());
            headers.insert("grpc-status", "12".parse().unwrap());
            diagnostic("unsupported response prepared");
            return (headers, vec![]);
        }
    };
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/grpc".parse().unwrap());
    headers.insert("grpc-status", "0".parse().unwrap());
    diagnostic("response prepared");
    (
        headers,
        messages.into_iter().flat_map(framed).collect::<Vec<u8>>(),
    )
}
async fn mock(
    chain: &'static str,
) -> (
    String,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
    Arc<AtomicBool>,
) {
    mock_with_tree(chain, TIP, b"000000").await
}
async fn mock_with_tree(
    chain: &'static str,
    tip: u64,
    ironwood: &'static [u8],
) -> (
    String,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
    Arc<AtomicBool>,
) {
    mock_with_tip_change(chain, tip, ironwood, None).await
}
async fn mock_with_tip_change(
    chain: &'static str,
    tip: u64,
    ironwood: &'static [u8],
    final_tip: Option<u64>,
) -> (
    String,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
    Arc<AtomicBool>,
) {
    mock_with_delay(chain, tip, ironwood, final_tip, false, None).await
}
async fn mock_with_delay(
    chain: &'static str,
    tip: u64,
    ironwood: &'static [u8],
    final_tip: Option<u64>,
    delay: bool,
    diagnostic_label: Option<&'static str>,
) -> (
    String,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
    Arc<AtomicBool>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(Mutex::new(vec![]));
    let stall_blocks = Arc::new(AtomicBool::new(false));
    let app = axum::Router::new().fallback(rpc).with_state(Mock {
        diagnostic_label,
        chain,
        tip,
        final_tip,
        ironwood,
        calls: calls.clone(),
        stall_blocks: stall_blocks.clone(),
        delay_first: Arc::new(AtomicBool::new(delay)),
        reuse_probe: None,
        checkpoint_lock: None,
        block_identity: None,
    });
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (endpoint, calls, task, stall_blocks)
}
async fn wallet(dir: &std::path::Path) -> Treasury {
    Treasury::create(
        dir.join("state"),
        dir.join("key"),
        TIP as u32,
        Some(zeroize::Zeroizing::new(SEED.into())),
    )
    .await
    .unwrap()
}
#[tokio::test]
async fn wrong_network_and_cancellation_persist_failure_without_sending() {
    let dir = tempfile::tempdir().unwrap();
    let mut treasury = wallet(dir.path()).await;
    let (endpoint, calls, server, _) = mock("test").await;
    treasury.configure_sync(SyncSettings::new(endpoint, 7).unwrap());
    let error = treasury
        .sync_once(&CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("mainnet"), "{error}");
    let status = treasury.status().await.unwrap();
    assert_eq!(status.sync.unwrap().phase, SyncPhase::Failed);
    assert_eq!(*calls.lock().unwrap(), vec!["GetLightdInfo"]);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(treasury.sync_once(&cancel).await.is_err());
    assert_eq!(
        treasury.status().await.unwrap().sync.unwrap().phase,
        SyncPhase::Offline
    );
    treasury.close().await.unwrap();
    server.abort();
}
#[tokio::test]
async fn sync_empty_chain_persists_and_resumes_without_broadcast() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, calls, server, _) = mock("main").await;
    let mut treasury = wallet(dir.path()).await;
    let settings = SyncSettings::new(endpoint.clone(), 7).unwrap();
    treasury.configure_sync(settings.clone());
    let stop = CancellationToken::new();
    let timeout = stop.clone();
    let deadline = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        timeout.cancel();
    });
    let result = treasury.sync_once(&stop).await;
    deadline.abort();
    assert!(
        result.is_ok(),
        "{result:?}; calls: {:?}",
        calls.lock().unwrap()
    );
    let status = treasury.status().await.unwrap();
    let id = status.treasury_id;
    let observation = status.sync.unwrap();
    assert_eq!(observation.phase, SyncPhase::Ready);
    assert_eq!(observation.height, Some(TIP));
    assert_eq!(observation.confirmations, 7);
    assert_eq!(observation.spendable_shielded_zatoshis, 0);
    let pools = observation
        .confirmed_pool_balances_zatoshis
        .as_ref()
        .unwrap();
    assert_eq!(pools.ironwood, Some(0));
    assert_eq!(
        serde_json::to_value(pools).unwrap(),
        serde_json::json!({"ironwood":0})
    );
    let mut legacy = serde_json::to_value(&observation).unwrap();
    legacy["confirmed_pool_balances_zatoshis"] =
        serde_json::json!({"ironwood":0, "orchard":null, "sapling":null});
    let previous: x402_treazury::rotation::store::SyncObservation =
        serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(
        previous.confirmed_pool_balances_zatoshis.unwrap().ironwood,
        Some(0)
    );
    legacy
        .as_object_mut()
        .unwrap()
        .remove("confirmed_pool_balances_zatoshis");
    legacy
        .as_object_mut()
        .unwrap()
        .remove("observed_tip_height");
    let legacy: x402_treazury::rotation::store::SyncObservation =
        serde_json::from_value(legacy).unwrap();
    assert!(legacy.confirmed_pool_balances_zatoshis.is_none());
    assert!(legacy.observed_tip_height.is_none());
    let recipient = treasury.addresses().await.unwrap()[0]["encoded_address"]
        .as_str()
        .unwrap()
        .to_owned();
    treasury.close().await.unwrap();
    // Bind authority while the already-required reopen has released ownership.
    let operation = {
        use x402_treazury::rotation::store::{DirectSendAuthority, Store};
        let mut store =
            Store::open(&dir.path().join("state"), &dir.path().join("key"), &id).unwrap();
        let operation = store
            .reserve_native(
                "owner",
                "send",
                "empty-proposal",
                serde_json::json!({"asset_id":"nep141:zec.omft.near", "chain":"zec",
                "amount":"50000", "recipient":recipient.clone()}),
            )
            .unwrap()
            .0;
        store
            .accept_direct_send(
                &operation.id,
                None,
                DirectSendAuthority {
                    max_debit_zatoshis: Some(70_000),
                },
            )
            .unwrap()
            .id
    };
    let mut restored = Treasury::open(dir.path().join("state"), dir.path().join("key"), id.clone())
        .await
        .unwrap();
    assert_eq!(
        restored.status().await.unwrap().sync.unwrap().phase,
        SyncPhase::Offline
    );
    restored.configure_sync(settings);
    restored.sync_once(&CancellationToken::new()).await.unwrap();
    {
        use x402_treazury::rotation::transaction::PrepareRequest;
        let before = calls.lock().unwrap().len();
        let before_revision = restored.status().await.unwrap().snapshot_revision;
        let error = restored
            .prepare(PrepareRequest {
                managed_funding: None,

                operation_id: operation,
                pool_id: None,

                deadline: None,
                recipient,
                amount_zatoshis: 50_000,
            })
            .await
            .err()
            .expect("empty wallet prepared a native payment");
        assert!(
            error.is::<x402_treazury::rotation::transaction::PreparationDeferred>(),
            "{error:#}"
        );
        assert!(
            error
                .chain()
                .any(|cause| cause.to_string() == "treasury proposal failed"),
            "{error:#}"
        );
        {
            let observed = calls.lock().unwrap();
            assert_eq!(
                observed.len(),
                before,
                "an empty SDK proposal must not probe the indexer"
            );
        }
        let after = restored.status().await.unwrap();
        assert_eq!(after.snapshot_revision, before_revision);
        assert!(after.treasury_operations.is_empty() && !after.outgoing_pending);
    }
    assert!(restored.status().await.unwrap().snapshot_revision > observation.snapshot_revision);
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    restored.close().await.unwrap();
    // The operator command uses treasury settings without fetching provider specs
    // or requiring the deliberately absent submission endpoint environment value.
    let proxy = socks::Socks::start(
        std::collections::BTreeMap::from([("loopback".into(), "127.0.0.1:1".parse().unwrap())]),
        socks::Fault::None,
    )
    .await;
    let proxy_address = proxy.address;
    let config = dir.path().join("sync.toml");
    std::fs::write(
        &config,
        format!(
            r#"version=1
servers={{}}
[treasury]
id="{id}"
state_dir="state"
key_file="key"
indexer_url_env="INDEXER"
submission_url_env="MISSING_SUBMISSION"
[network]
mode="tor"
socks_endpoint="{proxy_address}"
[sources.unloaded]
spec="nonexistent.json"
"#
        ),
    )
    .unwrap();
    let output = tokio::task::spawn_blocking(move || {
        let run = |json: bool| {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"));
            command
                .env_clear()
                .envs(std::env::var("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
                .env("INDEXER", &endpoint)
                .env("NO_COLOR", "1")
                .args(["wallet", "sync", "--config"])
                .arg(&config);
            if json {
                command.arg("--json");
            }
            command.output().unwrap()
        };
        (run(false), run(true))
    })
    .await
    .unwrap();
    let (human, output) = output;
    assert!(
        human.status.success(),
        "{}",
        String::from_utf8_lossy(&human.stderr)
    );
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(human.contains(
        "Wallet synchronization: ZEC completed; managed USDC inapplicable (0 attempted, 0 completed, 0 failed)."
    ));
    assert!(human.contains("height 2,000,000"));
    assert!(
        human.contains(
            "0.00000000 ZEC spendable | 0.00000000 ZEC confirmed | 0.00000000 ZEC pending"
        )
    );
    assert!(!human.contains("transparent balance"));
    assert!(human.contains("Ironwood shielded"));
    assert!(human.contains("Primary ZEC address:"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let logs = String::from_utf8_lossy(&output.stderr);
    assert!(!logs.contains("DEBUG"), "{logs}");
    let synchronized = logs
        .lines()
        .find(|line| line.contains("height=2000000") && line.contains("reason=\"requested_sync\""))
        .unwrap_or_else(|| panic!("missing completed sync diagnostic: {logs}"));
    assert!(
        !synchronized.contains("wallets="),
        "explicit sync should not list wallet pools: {synchronized}"
    );
    assert!(!logs.contains(SEED));
    let output: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output["state"]["sync"]["phase"], "ready");
    assert_eq!(output["state"]["sync_complete"], true);
    assert_eq!(
        output["observations"]["zec"],
        serde_json::json!({"status":"completed", "attempted":1, "completed":1, "failed":0})
    );
    assert_eq!(
        output["observations"]["usdc"],
        serde_json::json!({"status":"inapplicable", "attempted":0, "completed":0, "failed":0})
    );
    let context =
        x402_treazury::network::NetworkContext::new(x402_treazury::network::NetworkPolicy {
            mode: x402_treazury::network::Mode::Tor,
            socks_endpoint: Some(proxy_address.into()),
            ..Default::default()
        })
        .unwrap();
    let credentials = context.credentials(&x402_treazury::network::IsolationId::treasury(&id));
    assert!(!proxy.records.lock().unwrap().is_empty());
    assert!(
        proxy
            .records
            .lock()
            .unwrap()
            .iter()
            .all(|r| (r.user.clone(), r.password.clone()) == credentials)
    );
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    assert!(
        !calls.lock().unwrap().iter().any(
            |method| method.starts_with("GetTaddress") || method.starts_with("GetAddressUtxos")
        ),
        "synchronization must not disclose transparent addresses"
    );
    server.abort();
}

#[tokio::test]
async fn interrupted_sync_checkpoints_can_resume_and_stop_network_tasks() {
    use x402_treazury::rotation::store::status;
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, calls, server, stalled) = mock("main").await;
    stalled.store(true, Ordering::SeqCst);
    let mut treasury = wallet(dir.path()).await;
    let id = treasury.status().await.unwrap().treasury_id;
    let settings = SyncSettings::new(endpoint, 3).unwrap();
    treasury.configure_sync(settings.clone());
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    let work = tokio::spawn(async move {
        let result = treasury.sync_once(&cancel).await;
        (treasury, result)
    });
    let observed = tokio::time::timeout(std::time::Duration::from_secs(40), async {
        loop {
            let observation = status(
                &dir.path().join("state"),
                x402_treazury::rotation::store::ExpectedIdentity::Unbound,
            )
            .unwrap()
            .sync;
            if let Some(observation) = observation
                && observation.snapshot_revision >= 3
            {
                break observation;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await;
    stop.cancel();
    let (treasury, result) = tokio::time::timeout(std::time::Duration::from_secs(5), work)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err());
    let observation = observed.expect("periodic encrypted checkpoint not observed");
    assert_eq!(observation.phase, SyncPhase::Syncing);
    assert_eq!(observation.target_height, Some(TIP));
    assert!(observation.checkpoint_at > 0);
    let count = calls.lock().unwrap().len();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        count,
        "sync tasks remained connected"
    );
    treasury.close().await.unwrap();
    stalled.store(false, Ordering::SeqCst);
    let mut restored = Treasury::open(dir.path().join("state"), dir.path().join("key"), id)
        .await
        .unwrap();
    restored.configure_sync(settings);
    restored.sync_once(&CancellationToken::new()).await.unwrap();
    assert_eq!(
        restored.status().await.unwrap().sync.unwrap().phase,
        SyncPhase::Ready
    );
    restored.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn checkpoint_waiting_for_pepper_wallet_lock_does_not_stop_engine_progress() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(vec![]));
    let probe = Arc::new(CheckpointLock::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(rpc).with_state(Mock {
        diagnostic_label: None,
        chain: "main",
        tip: TIP,
        final_tip: None,
        ironwood: b"000000",
        calls: calls.clone(),
        stall_blocks: Arc::new(AtomicBool::new(false)),
        delay_first: Arc::new(AtomicBool::new(false)),
        reuse_probe: None,
        checkpoint_lock: Some(probe.clone()),
        block_identity: None,
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut treasury = Treasury::create(
        dir.path().join("state"),
        dir.path().join("key"),
        (TIP - 2) as u32,
        Some(zeroize::Zeroizing::new(SEED.into())),
    )
    .await
    .unwrap();
    let initial = treasury.status().await.unwrap();
    let settings = SyncSettings::new(endpoint.clone(), 3).unwrap();
    treasury.configure_sync(settings.clone());
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    let mut work = tokio::spawn(async move {
        let result = treasury.sync_once(&cancel).await;
        (treasury, result)
    });
    if tokio::time::timeout(Duration::from_secs(10), probe.entered.notified())
        .await
        .is_err()
    {
        stop.cancel();
        probe.release.notify_one();
        let drained = tokio::time::timeout(Duration::from_secs(5), &mut work).await;
        server.abort();
        assert!(
            drained.is_ok(),
            "sync owner did not drain after fixture failure"
        );
        let outcome = drained.unwrap().map(|(_, result)| result);
        panic!(
            "Pepper did not reach pool-recovery GetBlock under the wallet lock; outcome={outcome:#?}; RPCs={:?}",
            calls.lock().unwrap()
        );
    }
    // The production checkpoint cadence is 30 seconds. Hold the response past
    // that tick, within ordinary 60-second inactivity, then let real recovery
    // release the wallet lock. An inline engine is no longer polled once the
    // checkpoint awaits this lock, so it cannot make progress after release.
    tokio::time::sleep(Duration::from_secs(31)).await;
    probe.release.notify_one();
    let finished = tokio::time::timeout(Duration::from_secs(10), &mut work).await;
    let joined = match finished {
        Ok(joined) => joined,
        Err(_) => {
            stop.cancel();
            probe.release.notify_one();
            let drained = tokio::time::timeout(Duration::from_secs(5), &mut work).await;
            server.abort();
            assert!(
                drained.is_ok(),
                "sync owner did not drain after checkpoint stall"
            );
            panic!("checkpoint blocked the Pepper engine holding its wallet lock");
        }
    };
    let (treasury, result) = joined.unwrap();
    let error = result.unwrap_err();
    let status = treasury.status().await.unwrap();
    let observation = status.sync.unwrap();
    assert_eq!(observation.phase, SyncPhase::Failed);
    // Initial pre-scan checkpoint, periodic checkpoint, then final checkpoint.
    assert_eq!(status.snapshot_revision, initial.snapshot_revision + 3);
    assert_eq!(observation.snapshot_revision, status.snapshot_revision);
    assert!(observation.checkpoint_at > 0);
    assert!(format!("{error:#}").contains("pool_history_reopened"));
    assert!(
        observation
            .last_error
            .as_deref()
            .is_some_and(|e| !e.contains(&endpoint))
    );
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    let count = calls.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        count,
        "sync I/O survived runtime teardown"
    );
    treasury.close().await.unwrap();
    probe.faithful.store(true, Ordering::SeqCst);
    let mut restored = Treasury::open(
        dir.path().join("state"),
        dir.path().join("key"),
        initial.treasury_id,
    )
    .await
    .unwrap();
    restored.configure_sync(settings);
    restored.sync_once(&CancellationToken::new()).await.unwrap();
    assert_eq!(
        restored.status().await.unwrap().sync.unwrap().phase,
        SyncPhase::Ready
    );
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    restored.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn treasury_command_owner_serializes_and_releases_exclusive_lock() {
    use x402_treazury::treasury::{actor, submission::GrpcSubmission};
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, calls, server, _) = mock("main").await;
    let mut treasury = wallet(dir.path()).await;
    let id = treasury.status().await.unwrap().treasury_id;
    treasury.configure_sync(SyncSettings::new(endpoint.clone(), 3).unwrap());
    let submission = GrpcSubmission::new(endpoint.clone(), endpoint).unwrap();
    let (handle, commands) = actor::channel();
    let stop = CancellationToken::new();
    let task = tokio::spawn(treasury.run_commands(commands, submission, stop.clone()));
    let (a, b) = tokio::join!(handle.sync(), handle.sync());
    a.unwrap();
    b.unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();
    assert!(handle.sync().await.is_err());
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    Treasury::open(dir.path().join("state"), dir.path().join("key"), id)
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn refund_address_and_derivation_range_survive_encrypted_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let treasury = wallet(dir.path()).await;
    crate::capacity_fixture::treasury_pair(
        &treasury,
        "refunds",
        "5",
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0,
    )
    .await
    .unwrap();
    let id = treasury.status().await.unwrap().treasury_id;
    treasury.close().await.unwrap();
    // Read the atomically allocated journals without network or a funding worker.
    let store = x402_treazury::rotation::store::Store::open(
        &dir.path().join("state"),
        &dir.path().join("key"),
        &id,
    )
    .unwrap();
    let jobs = store.funding_jobs().unwrap();
    drop(store);
    let mut treasury = Treasury::open(dir.path().join("state"), dir.path().join("key"), id.clone())
        .await
        .unwrap();
    let first = treasury.refund_address(jobs[0].id.clone()).await.unwrap();
    let zcash_keys::address::Address::Unified(receivers) = zcash_keys::address::Address::decode(
        &zcash_protocol::consensus::Network::MainNetwork,
        &first,
    )
    .unwrap() else {
        panic!("new refund must be a unified address");
    };
    assert!(receivers.orchard().is_some() && receivers.sapling().is_none());
    assert!(receivers.transparent().is_none());

    assert_eq!(
        first,
        treasury.refund_address(jobs[0].id.clone()).await.unwrap()
    );
    treasury.close().await.unwrap();
    let mut treasury = Treasury::open(dir.path().join("state"), dir.path().join("key"), id)
        .await
        .unwrap();
    assert_eq!(
        first,
        treasury.refund_address(jobs[0].id.clone()).await.unwrap()
    );
    let second = treasury.refund_address(jobs[1].id.clone()).await.unwrap();
    assert_ne!(first, second);
    let zcash_keys::address::Address::Unified(second_receivers) =
        zcash_keys::address::Address::decode(
            &zcash_protocol::consensus::Network::MainNetwork,
            &second,
        )
        .unwrap()
    else {
        panic!("new refund must be a unified address");
    };
    assert_ne!(receivers.orchard(), second_receivers.orchard());
    assert!(receivers.sapling().is_none() && second_receivers.sapling().is_none());
    assert!(second_receivers.transparent().is_none());
    let (endpoint, calls, server, _) = mock("main").await;
    treasury.configure_sync(SyncSettings::new(endpoint.clone(), 3).unwrap());
    let before = treasury.status().await.unwrap();
    let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
    let rows = || {
        db.query_row(
        "SELECT (SELECT COUNT(*) FROM operation_network),(SELECT COUNT(*) FROM outgoing),(SELECT COUNT(*) FROM treasury_operations)",
        [], |row| Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?)),
    ).unwrap()
    };
    let before_rows = rows();
    treasury.close().await.unwrap();
    let config = dir.path().join("refunds.toml");
    std::fs::write(&config, format!("version=1\nservers={{}}\n[treasury]\nstate_dir='state'\nkey_file='key'\nindexer_url='{endpoint}'\n")).unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .env("RUST_LOG", "info")
        .args(["wallet", "shield-refunds", "--config"])
        .arg(&config)
        .args(["--job-id", &jobs[0].id])
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("shield-refunds"), "{stderr}");
    assert!(
        calls.lock().unwrap().is_empty(),
        "unsupported CLI operation must not contact the indexer"
    );
    assert_eq!(rows(), before_rows);
    let reopened = Treasury::open(
        dir.path().join("state"),
        dir.path().join("key"),
        before.treasury_id,
    )
    .await
    .unwrap();
    let status = reopened.status().await.unwrap();
    assert_eq!(status.snapshot_revision, before.snapshot_revision);
    assert_eq!(
        status.treasury_operations.len(),
        before.treasury_operations.len()
    );
    assert!(!status.outgoing_pending);
    assert_eq!(status.funding_jobs.len(), before.funding_jobs.len());
    reopened.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn init_discovers_new_birthday_but_never_guesses_for_imports() {
    let (endpoint, calls, server, _) = mock("main").await;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let key = dir.path().join("key");
    let run = |extra: Vec<&str>| {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"));
        command
            .env_clear()
            .envs(std::env::var("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
            .env("ZCASH_INDEXER_URL", &endpoint)
            .args(["wallet", "init", "--state-dir"])
            .arg(&state)
            .arg("--key-file")
            .arg(&key)
            .args(extra);
        command
    };
    let rejected = run(vec!["--mnemonic-file", "missing-seed.txt"])
        .output()
        .await
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--birthday"));
    assert!(calls.lock().unwrap().is_empty());
    assert!(!state.exists() && !key.exists());
    let output = run(vec![]).output().await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = serde_json::to_value(
        x402_treazury::rotation::store::status(
            &state,
            x402_treazury::rotation::store::ExpectedIdentity::Unbound,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(value["birthday"], TIP - 100);
    assert_eq!(calls.lock().unwrap().len(), 2);
    let rejected = run(vec![]).output().await.unwrap();
    assert!(!rejected.status.success());
    assert_eq!(calls.lock().unwrap().len(), 2);
    server.abort();
}

#[tokio::test]
async fn config_driven_initialization_uses_tor_and_no_endpoint_environment() {
    for external in [false, true] {
        let (endpoint, calls, server, _) = mock("main").await;
        let dir = tempfile::tempdir().unwrap();
        let proxy = socks::Socks::start(
            std::collections::BTreeMap::from([("loopback".into(), "127.0.0.1:1".parse().unwrap())]),
            socks::Fault::None,
        )
        .await;
        let config = dir.path().join("deployment.toml");
        std::fs::write(
            &config,
            format!(
                r#"version=1
servers={{}}
[treasury]
state_dir="wallet"
indexer_url="{endpoint}"
[network]
mode="tor"
socks_endpoint="{}"
[sources.unloaded]
spec="nonexistent.json"
"#,
                if external {
                    "127.0.0.1:1".parse().unwrap()
                } else {
                    proxy.address
                }
            ),
        )
        .unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"));
        command
            .env_clear()
            .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
            .args(["wallet", "init", "--config"])
            .arg(&config);
        if external {
            let policy = dir.path().join("network.toml");
            std::fs::write(&policy, format!("[network]\nmode='tor'\nsocks_endpoint='{}'\nisolation_namespace='override-init'\n", proxy.address)).unwrap();
            command.arg("--network-config").arg(policy);
        }
        let output = command.output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value = serde_json::to_value(
            x402_treazury::rotation::store::status(
                &dir.path().join("wallet"),
                x402_treazury::rotation::store::ExpectedIdentity::Unbound,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(value["birthday"], TIP - 100);
        assert!(dir.path().join("wallet/wallet.key").is_file());
        assert_eq!(calls.lock().unwrap().len(), 2);
        let records = proxy.records.lock().unwrap();
        assert!(!records.is_empty());
        assert!(
            records.iter().all(|r| r.user == "<torS0X>0"
                && !r.password.is_empty()
                && r.upstream_peer.is_some())
        );
        if external {
            assert!(
                records
                    .iter()
                    .all(|record| record.password.starts_with("override-init:v1:"))
            );
        }
        server.abort();
    }
}

#[tokio::test]
async fn birthday_discovery_rejects_wrong_network_without_creating_state() {
    let (endpoint, _, server, _) = mock("test").await;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let key = dir.path().join("key");
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .env("TEST_INDEXER", endpoint)
        .args([
            "wallet",
            "init",
            "--indexer-url-env",
            "TEST_INDEXER",
            "--state-dir",
        ])
        .arg(&state)
        .arg("--key-file")
        .arg(&key)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("mainnet"));
    assert!(!state.exists() && !key.exists());
    server.abort();
}

#[tokio::test]
#[ignore = "read-only public mainnet endpoint qualification; requires network"]
async fn public_birthday_lookup() {
    let height = x402_treazury::treasury::birthday::discover(
        x402_treazury::treasury::birthday::DEFAULT_INDEXER,
    )
    .await
    .unwrap();
    println!("Discovered new-wallet birthday: {height}");
}

#[tokio::test]
async fn post_activation_indexer_must_supply_ironwood_before_sync_or_init() {
    const POST_ACTIVATION: u64 = 3_500_000;
    for tree in [b"".as_slice(), b"000000".as_slice()] {
        let (endpoint, calls, server, _) = mock_with_tree("main", POST_ACTIVATION, tree).await;
        let result = x402_treazury::treasury::birthday::discover(&endpoint).await;
        if tree.is_empty() {
            assert!(result.unwrap_err().to_string().contains("missing Ironwood"));
            let dir = tempfile::tempdir().unwrap();
            let mut treasury = wallet(dir.path()).await;
            treasury.configure_sync(SyncSettings::new(endpoint, 7).unwrap());
            let error = treasury
                .sync_once(&CancellationToken::new())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("missing Ironwood"), "{error}");
            let status = treasury.status().await.unwrap();
            assert_eq!(status.sync.unwrap().phase, SyncPhase::Failed);
            assert!(!status.sync_complete);
            assert!(!calls.lock().unwrap().iter().any(|m| m == "GetBlockRange"));
            treasury.close().await.unwrap();
        } else {
            assert_eq!(result.unwrap(), POST_ACTIVATION as u32 - 100);
        }
        assert!(calls.lock().unwrap().iter().any(|m| m == "GetTreeState"));
        server.abort();
    }
}

#[tokio::test]
async fn ironwood_capability_rejects_tree_from_a_different_height() {
    let (endpoint, _, server, _) = mock_with_tree("main", 3_500_000, b"wrong-height").await;
    let error = x402_treazury::treasury::birthday::discover(&endpoint)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("wrong Ironwood tree height"));
    server.abort();
}

#[tokio::test]
async fn actor_dispatches_prepare_submit_and_reconcile_without_funding_empty_wallet() {
    use x402_treazury::{
        rotation::transaction::PrepareRequest,
        treasury::{actor, submission::GrpcSubmission},
    };
    let phase = sync_diagnostics("actor-dispatch");
    phase("fixture setup");
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, calls, server, _) =
        mock_with_delay("main", TIP, b"000000", None, false, Some("actor-dispatch")).await;
    phase("create wallet");
    let mut treasury = wallet(dir.path()).await;
    let id = treasury.status().await.unwrap().treasury_id;
    treasury.configure_sync(SyncSettings::new(endpoint.clone(), 3).unwrap());
    let (handle, commands) = actor::channel();
    let stop = CancellationToken::new();
    phase("start owner");
    let owner = tokio::spawn(treasury.run_commands(
        commands,
        GrpcSubmission::new(endpoint.clone(), endpoint).unwrap(),
        stop.clone(),
    ));
    phase("prepare command");
    let error = handle
        .prepare(PrepareRequest {
            managed_funding: None,

            operation_id: uuid::Uuid::new_v4().to_string(),
            pool_id: None,

            deadline: Some(x402_treazury::rotation::base::now().unwrap() + 1000),
            recipient: "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F".into(),
            amount_zatoshis: 50_000,
        })
        .await
        .err()
        .unwrap();
    phase("prepare command returned");
    // This indexer mock cannot supply real proposal input/witness coverage.
    // Typed SDK insufficient-funds selection is covered by the proving fixture.
    assert!(
        error.is::<x402_treazury::rotation::transaction::PreparationDeferred>(),
        "{error:#}"
    );
    phase("submit command");
    assert!(
        handle
            .submit(uuid::Uuid::new_v4().to_string(), false)
            .await
            .is_err()
    );
    phase("submit command returned; reconcile command");
    assert!(
        handle
            .reconcile(uuid::Uuid::new_v4().to_string())
            .await
            .is_err()
    );
    phase("reconcile command returned; explicit sync command");
    handle.sync().await.unwrap(); // Failed commands did not kill the healthy owner.
    phase("explicit sync returned; cancel owner");
    stop.cancel();
    phase("join owner");
    owner.await.unwrap().unwrap();
    phase("owner joined; reopen wallet");
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    let reopened = Treasury::open(dir.path().join("state"), dir.path().join("key"), id)
        .await
        .unwrap();
    assert!(
        reopened
            .status()
            .await
            .unwrap()
            .treasury_operations
            .is_empty()
    );
    phase("final wallet close");
    reopened.close().await.unwrap();
    server.abort();
    phase("complete");
}

#[cfg(unix)]
#[tokio::test]
async fn supervised_sync_eof_checkpoints_and_releases_wallet() {
    use std::{process::Stdio, time::Duration};
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, calls, server, stalled) = mock("main").await;
    stalled.store(true, Ordering::SeqCst);
    let treasury = wallet(dir.path()).await;
    let id = treasury.status().await.unwrap().treasury_id;
    treasury.close().await.unwrap();
    let config = dir.path().join("sync.toml");
    std::fs::write(
        &config,
        format!(
            r#"version=1
servers={{}}
[treasury]
id="{id}"
state_dir="state"
key_file="key"
indexer_url_env="INDEXER"
submission_url_env="MISSING_SUBMISSION"
[sources.unloaded]
spec="nonexistent.json"
"#
        ),
    )
    .unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .env("INDEXER", &endpoint)
        .args(["wallet", "sync", "--qualification-parent-stdin", "--config"])
        .arg(&config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Cold macOS executable validation can dominate startup; this is separate
    // from the strict ten-second cancellation deadline below.
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                use tokio::io::AsyncReadExt;
                let mut error = String::new();
                child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut error)
                    .await
                    .unwrap();
                panic!("sync exited before indexer: {status}: {error}");
            }
            if calls.lock().unwrap().iter().any(|m| m == "GetBlockRange") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("sync did not reach stalled indexer");
    drop(child.stdin.take());
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("supervised sync failed to drain")
        .unwrap();
    assert!(!output.status.success());
    assert!(
        output.status.code().is_some(),
        "sync must exit without a kill signal"
    );
    assert!(
        output.stdout.is_empty(),
        "cancelled sync must not publish readiness"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("deliberately cancelling and checkpointing"),
        "{stderr}"
    );
    assert!(
        stderr.contains("treasury sync cancelled by supervisor"),
        "{stderr}"
    );
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    let mut reopened = Treasury::open(dir.path().join("state"), dir.path().join("key"), id)
        .await
        .unwrap();
    assert_eq!(
        reopened.status().await.unwrap().sync.unwrap().phase,
        SyncPhase::Offline
    );
    stalled.store(false, Ordering::SeqCst);
    reopened.configure_sync(SyncSettings::new(endpoint, 3).unwrap());
    reopened.sync_once(&CancellationToken::new()).await.unwrap();
    assert_eq!(
        reopened.status().await.unwrap().sync.unwrap().phase,
        SyncPhase::Ready
    );
    reopened.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn moving_tip_accepts_progress_beyond_old_lag_and_rejects_regression() {
    for (delta, accepted) in [(1i64, true), (3, true), (4, true), (-1, false)] {
        let dir = tempfile::tempdir().unwrap();
        let tip = TIP.checked_add_signed(delta).unwrap();
        let (endpoint, calls, server, _) =
            mock_with_tip_change("main", TIP, b"000000", Some(tip)).await;
        let mut treasury = wallet(dir.path()).await;
        treasury.configure_sync(SyncSettings::new(endpoint, 7).unwrap());
        let before = x402_treazury::rotation::base::now().unwrap();
        let result = treasury.sync_once(&CancellationToken::new()).await;
        assert_eq!(result.is_ok(), accepted, "delta={delta}: {result:?}");
        let status = treasury.status().await.unwrap();
        assert_eq!(status.sync_complete, accepted);
        let observation = status.sync.unwrap();
        assert_eq!(observation.observed_tip_height, Some(tip));
        assert_eq!(observation.target_height, Some(TIP));
        if accepted {
            assert_eq!(observation.height, Some(TIP));
            assert_eq!(observation.confirmations, 7);
            assert!(observation.checked_at.unwrap() >= before);
            assert_eq!(observation.snapshot_revision, status.snapshot_revision);
        } else {
            assert_eq!(observation.phase, SyncPhase::Failed);
            assert!(observation.last_error.is_some());
        }
        assert!(!calls.lock().unwrap().iter().any(|m| m == "SendTransaction"));
        treasury.close().await.unwrap();
        server.abort();
    }
}

#[tokio::test]
async fn birthday_uses_older_observation_when_tip_moves_between_reads() {
    for (info_height, tip_height) in [(TIP, TIP + 4), (TIP + 4, TIP)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(move |uri: Uri| async move {
            let message = if uri.path().ends_with("GetLightdInfo") {
                [bytes(4, b"main"), number(7, info_height)].concat()
            } else {
                assert!(uri.path().ends_with("GetLatestBlock"));
                number(1, tip_height)
            };
            (
                [("content-type", "application/grpc"), ("grpc-status", "0")],
                framed(message),
            )
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(
            x402_treazury::treasury::birthday::discover(&endpoint)
                .await
                .unwrap(),
            TIP as u32 - x402_treazury::treasury::birthday::BIRTHDAY_REWIND
        );
        server.abort();
    }
}

#[tokio::test]
async fn slow_initial_scan_finishes_without_an_age_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, calls, server, _) =
        mock_with_delay("main", TIP, b"000000", None, true, None).await;
    let mut treasury = wallet(dir.path()).await;
    treasury.configure_sync(SyncSettings::new(endpoint, 7).unwrap());
    let before = x402_treazury::rotation::base::now().unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        treasury.sync_once(&CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let status = treasury.status().await.unwrap();
    assert!(status.sync_complete);
    let observation = status.sync.unwrap();
    assert_eq!(observation.height, Some(TIP));
    assert!(
        observation.checked_at.unwrap() <= before + 1,
        "slow work retains its original observation"
    );
    let requests = calls.lock().unwrap().clone();
    // Application starting/final observations plus the SDK protocol check.
    assert_eq!(requests.iter().filter(|m| *m == "GetLightdInfo").count(), 3);
    assert!(!requests.iter().any(|m| m == "SendTransaction"));
    treasury.close().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn sync_cli_reports_failed_stage_without_claiming_completion() {
    let (endpoint, calls, server, _) = mock("test").await;
    let dir = tempfile::tempdir().unwrap();
    wallet(dir.path()).await.close().await.unwrap();
    let config = dir.path().join("sync.toml");
    std::fs::write(&config, format!("version=1\nservers={{}}\n[treasury]\nstate_dir='state'\nkey_file='key'\nindexer_url='{endpoint}'\n")).unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .args(["wallet", "sync", "--json", "--config"])
        .arg(config)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let reported: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(reported["state"].is_object());
    assert!(reported["receive_addresses"].is_array());
    assert_eq!(reported["observations"]["zec"]["status"], "failed");
    assert_eq!(
        reported["observations"]["zec"]["error"],
        "indexer_network_mismatch"
    );
    assert_eq!(reported["observations"]["usdc"]["status"], "inapplicable");
    let logs = String::from_utf8_lossy(&output.stderr);
    assert!(!logs.contains("DEBUG"), "{logs}");
    assert!(logs.contains("indexer_network_mismatch"), "{logs}");
    assert!(!logs.contains("height="), "{logs}");
    assert!(!logs.contains(SEED));
    assert!(!logs.contains(&endpoint));
    let saved = x402_treazury::rotation::store::status(
        &dir.path().join("state"),
        x402_treazury::rotation::store::ExpectedIdentity::Unbound,
    )
    .unwrap()
    .sync
    .unwrap();
    assert_eq!(saved.phase, SyncPhase::Offline);
    assert!(saved.height.is_none());
    assert_eq!(
        saved.last_error.as_deref(),
        Some("indexer is not on mainnet")
    );
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    server.abort();
}

#[tokio::test]
async fn command_sync_reuse_preserves_observation_and_rescans_after_mutation_restart_or_chain_change()
 {
    use x402_treazury::treasury::submission::GrpcSubmission;
    let phase = sync_diagnostics("command-reuse");
    phase("fixture setup");
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(vec![]));
    let probe = Arc::new(ReuseProbe::default());
    probe.tip.store(TIP, Ordering::SeqCst);
    *probe.hash.lock().unwrap() = hash(TIP);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(rpc).with_state(Mock {
        diagnostic_label: None,
        chain: "main",
        tip: TIP,
        final_tip: None,
        ironwood: b"000000",
        calls: calls.clone(),
        stall_blocks: Arc::new(AtomicBool::new(false)),
        delay_first: Arc::new(AtomicBool::new(false)),
        reuse_probe: Some(probe.clone()),
        checkpoint_lock: None,
        block_identity: None,
    });
    let peers = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let observed_peers = peers.clone();
    let app = app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let peer = request
                .extensions()
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .unwrap()
                .0;
            observed_peers.lock().unwrap().insert(peer);
            next.run(request)
        },
    ));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    phase("create wallet");
    let mut treasury = wallet(dir.path()).await;
    let id = treasury.status().await.unwrap().treasury_id;
    let settings = SyncSettings::new(endpoint.clone(), 3).unwrap();
    treasury.configure_sync(settings.clone());
    let stop = CancellationToken::new();
    phase("initial scan");
    treasury.sync_once(&stop).await.unwrap();
    phase("initial scan complete");
    let mut sender = GrpcSubmission::new(endpoint.clone(), endpoint.clone()).unwrap();
    // A nonexistent operation stops after synchronization, before lookup/submission.
    let before = treasury.status().await.unwrap();
    let count = calls.lock().unwrap().len();
    peers.lock().unwrap().clear();
    for attempt in 0..3 {
        phase(&format!("unchanged observation probe {attempt}"));
        assert!(
            treasury
                .reconcile_prepared("absent".into(), &mut sender, &stop)
                .await
                .is_err()
        );
    }
    assert_eq!(
        peers.lock().unwrap().len(),
        1,
        "repeated reuse probes must share the owner runtime's pooled connection"
    );
    let after = treasury.status().await.unwrap();
    assert_eq!(before.snapshot_revision, after.snapshot_revision);
    assert_eq!(
        before.sync.unwrap().checked_at,
        after.sync.unwrap().checked_at
    );
    assert_eq!(
        &calls.lock().unwrap()[count..],
        &["GetLightdInfo", "GetLatestBlock"].repeat(3)
    );
    for change in ["mutation", "restart", "tip", "hash", "missing_hash"] {
        phase(&format!("apply {change}"));
        match change {
            "mutation" => {
                treasury.derive_address().await.unwrap();
            }
            "restart" => {
                phase("close before restart");
                treasury.close().await.unwrap();
                phase("reopen after restart");
                treasury =
                    Treasury::open(dir.path().join("state"), dir.path().join("key"), id.clone())
                        .await
                        .unwrap();
                treasury.configure_sync(settings.clone());
            }
            "tip" => {
                probe.tip.store(TIP + 1, Ordering::SeqCst);
                *probe.hash.lock().unwrap() = hash(TIP + 1);
            }
            "hash" => {
                *probe.hash.lock().unwrap() = vec![7; 32];
            }
            "missing_hash" => {
                probe.hash.lock().unwrap().clear();
            }
            _ => unreachable!(),
        }
        let before = treasury.status().await.unwrap().snapshot_revision;
        phase(&format!("scan after {change}"));
        assert!(
            treasury
                .reconcile_prepared("absent".into(), &mut sender, &stop)
                .await
                .is_err()
        );
        assert!(
            treasury.status().await.unwrap().snapshot_revision > before,
            "{change} must scan"
        );
        assert_eq!(
            treasury.status().await.unwrap().sync.unwrap().phase,
            SyncPhase::Ready,
            "{change}"
        );
        phase(&format!("scan after {change} complete"));
    }
    // A slow, progressing tip read cannot renew the starting observation.
    *probe.hash.lock().unwrap() = hash(TIP + 1);
    treasury.configure_sync(SyncSettings::new(endpoint.clone(), 3).unwrap());
    phase("scan before delayed tip probe");
    treasury.sync_once(&stop).await.unwrap();
    let before = treasury.status().await.unwrap();
    probe.delay_once.store(true, Ordering::SeqCst);
    phase("delayed tip probe");
    assert!(
        treasury
            .reconcile_prepared("absent".into(), &mut sender, &stop)
            .await
            .is_err()
    );
    let after = treasury.status().await.unwrap();
    assert_eq!(after.snapshot_revision, before.snapshot_revision);
    assert_eq!(
        after.sync.unwrap().checked_at,
        before.sync.unwrap().checked_at
    );
    treasury.configure_sync(settings);
    phase("scan after delayed tip probe");
    treasury.sync_once(&stop).await.unwrap();
    // A failed unsigned preflight must not publish a new observation or start a send.
    let before = treasury.status().await.unwrap().snapshot_revision;
    probe.fail.store(true, Ordering::SeqCst);
    phase("failed unsigned probe");
    let error = treasury
        .reconcile_prepared("absent".into(), &mut sender, &stop)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("grpc_code=14"));
    assert_eq!(treasury.status().await.unwrap().snapshot_revision, before);
    probe.fail.store(false, Ordering::SeqCst);
    probe.stall.store(true, Ordering::SeqCst);
    let count = calls.lock().unwrap().len();
    let cancel = stop.clone();
    let observed = calls.clone();
    tokio::spawn(async move {
        while observed.lock().unwrap().len() == count {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
    });
    phase("cancel stalled unsigned probe");
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        treasury.reconcile_prepared("absent".into(), &mut sender, &stop),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(error.to_string().contains("cancelled"));
    assert_eq!(treasury.status().await.unwrap().snapshot_revision, before);
    // Cancelling an unsigned probe must leave the owner/channel usable. A new
    // caller still verifies the chain without renewing the saved observation.
    probe.stall.store(false, Ordering::SeqCst);
    phase("probe after cancellation");
    let count = calls.lock().unwrap().len();
    assert!(
        treasury
            .reconcile_prepared("absent".into(), &mut sender, &CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(treasury.status().await.unwrap().snapshot_revision, before);
    assert_eq!(
        &calls.lock().unwrap()[count..],
        &["GetLightdInfo", "GetLatestBlock"]
    );
    assert!(
        treasury
            .status()
            .await
            .unwrap()
            .treasury_operations
            .is_empty()
    );
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    phase("final wallet close");
    treasury.close().await.unwrap();
    server.abort();
    phase("complete");
}

#[tokio::test]
async fn command_scan_defers_the_immediate_background_tick_without_extra_network_work() {
    use x402_treazury::treasury::{actor, submission::GrpcSubmission};
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, calls, server, _) = mock("main").await;
    let mut treasury = wallet(dir.path()).await;
    treasury.configure_sync(SyncSettings::new(endpoint.clone(), 3).unwrap());
    let submission = GrpcSubmission::new(endpoint.clone(), endpoint).unwrap();
    let (handle, commands) = actor::channel();
    let stop = CancellationToken::new();
    // Queue the command before starting the owner: it must take priority over
    // the initial immediate maintenance tick, and replace that tick on success.
    let requested = handle.clone();
    let first = tokio::spawn(async move { requested.sync().await });
    tokio::task::yield_now().await;
    let owner = tokio::spawn(treasury.run_commands(commands, submission, stop.clone()));
    first.await.unwrap().unwrap();
    let count = calls.lock().unwrap().len();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        count,
        "a just-completed scan must not be immediately repeated"
    );
    stop.cancel();
    owner.await.unwrap().unwrap();
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    server.abort();
}

#[tokio::test]
async fn actor_startup_is_finite_and_source_commands_share_its_success_or_failure() {
    use x402_treazury::{
        rotation::{store, transaction::PrepareRequest},
        treasury::{actor, submission::GrpcSubmission},
    };
    for chain in ["main", "test"] {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, calls, server, _) = mock(chain).await;
        let mut treasury = wallet(dir.path()).await;
        treasury.configure_sync(SyncSettings::new(endpoint.clone(), 3).unwrap());
        let (handle, commands) = actor::channel();
        let stop = CancellationToken::new();
        let owner = tokio::spawn(treasury.run_commands(
            commands,
            GrpcSubmission::new(endpoint.clone(), endpoint).unwrap(),
            stop.clone(),
        ));
        let expected = if chain == "main" {
            SyncPhase::Ready
        } else {
            SyncPhase::Failed
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if store::status(
                    &dir.path().join("state"),
                    x402_treazury::rotation::store::ExpectedIdentity::Unbound,
                )
                .unwrap()
                .sync
                .is_some_and(|sync| sync.phase == expected)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let before = store::status(
            &dir.path().join("state"),
            x402_treazury::rotation::store::ExpectedIdentity::Unbound,
        )
        .unwrap();
        let count = calls.lock().unwrap().len();
        assert!(count > 0, "fresh startup must attempt discovery");
        for _ in 0..3 {
            assert!(handle.reconcile("absent".into()).await.is_err());
            let error = handle
                .prepare(PrepareRequest {
                    managed_funding: None,
                    operation_id: uuid::Uuid::new_v4().to_string(),
                    pool_id: None,
                    deadline: Some(x402_treazury::rotation::base::now().unwrap() + 1000),
                    recipient: "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F".into(),
                    amount_zatoshis: 50_000,
                })
                .await
                .err()
                .unwrap();
            assert!(
                error.is::<x402_treazury::rotation::transaction::PreparationDeferred>(),
                "{error:#}"
            );
        }
        assert_eq!(
            calls.lock().unwrap().len(),
            count,
            "commands must share startup observation or its failure cooldown"
        );
        let after = store::status(
            &dir.path().join("state"),
            x402_treazury::rotation::store::ExpectedIdentity::Unbound,
        )
        .unwrap();
        assert_eq!(before.snapshot_revision, after.snapshot_revision);
        assert_eq!(
            before.sync.unwrap().checked_at,
            after.sync.unwrap().checked_at
        );
        assert!(after.treasury_operations.is_empty());
        // No claims or accepted transactions need another scan. Neither a
        // successful nor failed one-pass startup installs an idle watcher.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(600)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(
            handle
                .recover_funding("absent".into(), false)
                .await
                .is_err()
        );
        assert_eq!(
            calls.lock().unwrap().len(),
            count,
            "idle startup must remain finite"
        );
        stop.cancel();
        owner.await.unwrap().unwrap();
        assert!(
            !calls
                .lock()
                .unwrap()
                .iter()
                .any(|method| method.contains("Send"))
        );
        server.abort();
        tokio::time::resume();
    }
}

#[tokio::test]
async fn actor_observes_jobless_original_bytes_with_disabled_funding_and_drains_lookup() {
    use x402_treazury::rotation::{
        store::Store,
        transaction::{
            BroadcastTransaction, PreparedTransaction, SubmissionOutcome, TransactionFacts,
            TransactionPresence, TransactionSubmission,
        },
    };
    use x402_treazury::treasury::actor;
    struct Observer {
        seen: tokio::sync::oneshot::Sender<()>,
        finish: tokio::sync::oneshot::Receiver<()>,
        original: Vec<u8>,
    }
    impl TransactionSubmission for Observer {
        async fn submit(&mut self, _: BroadcastTransaction) -> anyhow::Result<SubmissionOutcome> {
            panic!("observation must never submit");
        }
        async fn lookup(
            &mut self,
            prepared: &PreparedTransaction,
        ) -> anyhow::Result<TransactionPresence> {
            assert_eq!(prepared.operation_id(), "jobless");
            assert_eq!(prepared.bytes(), self.original);
            let (unused, _) = tokio::sync::oneshot::channel();
            let _ = std::mem::replace(&mut self.seen, unused).send(());
            let _ = (&mut self.finish).await;
            Ok(TransactionPresence::Unknown)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, calls, server, _) = mock("main").await;
    let treasury = wallet(dir.path()).await;
    crate::capacity_fixture::treasury_pair(
        &treasury,
        "disabled",
        "5",
        Some(alloy_primitives::U256::from(1)),
        0,
    )
    .await
    .unwrap();
    let id = treasury.status().await.unwrap().treasury_id;
    treasury.close().await.unwrap();
    let state = dir.path().join("state");
    let key = dir.path().join("key");
    // Syntactically valid V6 Ironwood transaction, used only for immutable journal
    // identity and observation; no consensus-valid payment or submission occurs.
    let expiry = TIP as u32 + 100;
    let raw = zcash_transaction::ironwood_raw(expiry);
    let mut store = Store::open(&state, &key, &id).unwrap();
    let (revision, snapshot) = store.snapshot().unwrap();
    store
        .accept_preparation("jobless", None, 100, None)
        .unwrap();
    store
        .prepare_with_facts(
            "jobless",
            revision,
            &snapshot,
            &raw,
            Some(TransactionFacts {
                txid: zcash_transaction::ironwood_txid(expiry),
                expiry_height: expiry,
                amount_zatoshis: 80,
                fee_zatoshis: 20,
                deadline: Some(u64::MAX),
            }),
        )
        .unwrap();
    store.disable_pool("disabled").unwrap();
    drop(store);
    let mut treasury = Treasury::open(state.clone(), key.clone(), id.clone())
        .await
        .unwrap();
    treasury.configure_sync(SyncSettings::new(endpoint, 3).unwrap());
    let (seen, observed) = tokio::sync::oneshot::channel();
    let (finish, drained) = tokio::sync::oneshot::channel();
    let (handle, commands) = actor::channel();
    let stop = CancellationToken::new();
    let owner = tokio::spawn(treasury.run_commands(
        commands,
        Observer {
            seen,
            finish: drained,
            original: raw.clone(),
        },
        stop.clone(),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(10), observed)
        .await
        .unwrap()
        .unwrap();
    // A disconnected waiter does not repeat or erase the original operation.
    drop(handle);
    finish.send(()).unwrap();
    stop.cancel();
    owner.await.unwrap().unwrap();
    assert!(!calls.lock().unwrap().iter().any(|m| m.contains("Send")));
    let store = Store::open(&state, &key, &id).unwrap();
    assert_eq!(
        store.prepared_bytes("jobless").unwrap().as_slice(),
        raw.as_slice()
    );
    assert!(store.operation_pending("jobless").unwrap());
    assert_eq!(store.operation("jobless").unwrap().attempts, 0);
    assert_eq!(store.status().unwrap().treasury_operations.len(), 1);
    server.abort();
}

#[tokio::test]
async fn sync_cli_reports_independent_assets_without_provider_or_near_credentials() {
    use std::sync::atomic::AtomicUsize;
    for (indexer_mode, base_available) in [
        ("missing", true),
        ("invalid", true),
        ("conflicting", true),
        ("valid", false),
        ("unrelated", true),
        ("snapshot", true),
    ] {
        let zec_available = matches!(indexer_mode, "valid" | "unrelated");
        let dir = tempfile::tempdir().unwrap();
        let treasury = wallet(dir.path()).await;
        capacity_fixture::treasury_pair(
            &treasury,
            "configured",
            "2",
            Some(alloy_primitives::U256::from(1_000_000)),
            0,
        )
        .await
        .unwrap();
        let treasury_id = treasury.status().await.unwrap().treasury_id;
        treasury.close().await.unwrap();
        if indexer_mode == "snapshot" {
            let mut store = x402_treazury::rotation::store::Store::open(
                &dir.path().join("state"),
                &dir.path().join("key"),
                &treasury_id,
            )
            .unwrap();
            let (revision, _) = store.snapshot().unwrap();
            store
                .save_snapshot(revision, b"authenticated but incompatible SDK snapshot")
                .unwrap();
        }
        let (indexer, indexer_calls, indexer_server, _) = mock("main").await;
        let base_calls = Arc::new(AtomicUsize::new(0));
        let seen = base_calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_endpoint = format!("http://{}/rpc", listener.local_addr().unwrap());
        let app = axum::Router::new().route("/rpc", axum::routing::post(move |axum::Json(request):axum::Json<serde_json::Value>| {
            seen.fetch_add(1,Ordering::SeqCst);
            async move {
                assert_eq!(request["method"],"eth_call");
                assert_eq!(request["params"][1],"latest");
                axum::Json(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":format!("0x{:064x}",17)}))
            }
        }));
        let base_server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let indexer_setting = match indexer_mode {
            "missing" => "indexer_url_env='MISSING_ZEC_ENDPOINT'".into(),
            "invalid" => "indexer_url='http://off-machine.invalid'".into(),
            "conflicting" => format!("indexer_url='{indexer}'\nindexer_url_env='SYNC_INDEXER'"),
            "unrelated" => format!(
                "indexer_url='{indexer}'\nsubmission_url='http://off-machine.invalid'\nsubmission_url_env='MISSING_SUBMISSION'\n"
            ),
            _ => format!("indexer_url='{indexer}'"),
        };
        let config = dir.path().join("sync.toml");
        std::fs::write(&config, format!("version=1\nservers={{}}\n[treasury]\nstate_dir='state'\nkey_file='key'\n{indexer_setting}\n[funding]\nbase_rpc_url_env='SYNC_BASE_RPC'\nbase_rpc_fallback_url_envs=[]\nnear_api_key_env='MISSING_NEAR_KEY'\nnear_user_session_env='MISSING_NEAR_SESSION'\n[sources.unused]\nspec='http://127.0.0.1:1/never-fetch'\napi_key_env='MISSING_PROVIDER_KEY'\n[wallets.configured]\nmode='zcash_rotation'\nmax_api_payment_usdc='1'\n[wallets.configured.reserves.small]\nfunding_amount_usdc='2'\n[wallets.configured.reserves.large]\nfunding_amount_usdc='2'\n")).unwrap();
        if indexer_mode == "unrelated" {
            let mut text =
                std::fs::read_to_string(&config)
                    .unwrap()
                    .replacen("servers={}\n", "", 1);
            text.push_str(
                "[wallet_templates.unused]\nmode='zcash_rotation'\nmax_api_payment_usdc='invalid'\n[wallet_templates.unused.reserves.small]\nfunding_amount_usdc='invalid'\n[servers.unrelated]\nlisten='127.0.0.1:8080'\nsources=['unused','missing']\nwallet='missing-wallet'\n",
            );
            std::fs::write(&config, text).unwrap();
        }
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"));
        command
            .env_clear()
            .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
            .args(["wallet", "sync", "--json", "--config"])
            .arg(&config);
        if base_available {
            command.env("SYNC_BASE_RPC", &base_endpoint);
        }
        if indexer_mode == "conflicting" {
            command.env("SYNC_INDEXER", &indexer);
        }
        if indexer_mode == "snapshot" {
            let owner = x402_treazury::rotation::store::Store::open(
                &dir.path().join("state"),
                &dir.path().join("key"),
                &treasury_id,
            )
            .unwrap();
            let rejected = command.output().await.unwrap();
            assert!(!rejected.status.success());
            assert!(rejected.stdout.is_empty());
            assert_eq!(base_calls.load(Ordering::SeqCst), 0);
            assert!(indexer_calls.lock().unwrap().is_empty());
            drop(owner);
        }
        let output = command.output().await.unwrap();
        assert_eq!(
            output.status.success(),
            zec_available && base_available,
            "{indexer_mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let reported: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)));
        if indexer_mode == "unrelated" {
            let before = indexer_calls.lock().unwrap().clone();
            for action in ["addresses", "recover"] {
                let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
                    .env_clear()
                    .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
                    .args(["wallet", action, "--config"])
                    .arg(&config)
                    .output()
                    .await
                    .unwrap();
                if action == "addresses" {
                    assert!(output.status.success());
                    let local: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                    assert!(
                        local["receive_addresses"]
                            .as_array()
                            .is_some_and(|a| !a.is_empty())
                    );
                    assert_eq!(local["receive_addresses"], reported["receive_addresses"]);
                } else {
                    assert!(!output.status.success());
                    assert!(output.stdout.is_empty());
                    assert!(!output.stderr.is_empty());
                }
                assert_eq!(*indexer_calls.lock().unwrap(), before);
            }
        }
        let zec = &reported["observations"]["zec"];
        let usdc = &reported["observations"]["usdc"];
        if zec_available {
            assert_eq!(zec["status"], "completed");
        } else {
            assert_eq!(zec["status"], "failed");
            assert_eq!(zec["attempted"], 0);
            assert!(indexer_calls.lock().unwrap().is_empty());
        }
        if indexer_mode == "snapshot" {
            assert_eq!(zec["error"], "zec_snapshot_unavailable");
            assert_eq!(reported["receive_addresses"], serde_json::json!([]));
            let store = x402_treazury::rotation::store::Store::open(
                &dir.path().join("state"),
                &dir.path().join("key"),
                &treasury_id,
            )
            .unwrap();
            assert_eq!(
                store.snapshot().unwrap().1.as_slice(),
                b"authenticated but incompatible SDK snapshot"
            );
            assert_eq!(store.funding_jobs().unwrap().len(), 2);
            let db = rusqlite::Connection::open(dir.path().join("state/state.sqlite")).unwrap();
            for table in ["outgoing", "operation_network", "payment_attempts"] {
                let count: i64 = db
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(count, 0, "snapshot failure must not create {table}");
            }
        }
        if base_available {
            assert_eq!(usdc["status"], "completed");
            assert_eq!(usdc["completed"], 2);
            assert_eq!(base_calls.load(Ordering::SeqCst), 2);
            assert!(
                reported["state"]["pools"][0]["addresses"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|wallet| wallet["balance_estimate_atomic"] == "17")
            );
        } else {
            assert_eq!(usdc["status"], "failed");
            assert_eq!(usdc["attempted"], 0);
            assert_eq!(usdc["error"], "usdc_configuration_unavailable");
            assert_eq!(base_calls.load(Ordering::SeqCst), 0);
        }
        assert!(
            reported["state"]["treasury_operations"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            !indexer_calls
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "SendTransaction")
        );
        base_server.abort();
        indexer_server.abort();
    }
}

#[tokio::test]
async fn sync_cli_keeps_exclusive_treasury_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let treasury = wallet(dir.path()).await;
    let config = dir.path().join("sync.toml");
    std::fs::write(&config,"version=1\nservers={}\n[treasury]\nstate_dir='state'\nkey_file='key'\nindexer_url_env='MISSING_INDEXER'\n").unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .args(["wallet", "sync", "--json", "--config"])
        .arg(config)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!treasury.status().await.unwrap().outgoing_pending);
    treasury.close().await.unwrap();
}

#[tokio::test]
async fn nu8_v7_mempool_and_confirmed_transactions_sync_cleanly() {
    use std::sync::atomic::AtomicUsize;
    use zcash_protocol::consensus::{BlockHeight, MAIN_NETWORK};
    use zingolib::{
        config::{ChainType, WalletConfig},
        wallet::{LightWallet, WalletSettings},
    };

    const NU8_BIRTHDAY: u64 = 3_685_001;
    const NU8_TIP: u64 = 3_685_005;
    const V7_PQ_FUND_HEX: &str =
        include_str!("../vendor/pepper-sync/src/client/test_data/v7_pq_fund.hex");
    const V7_UNKNOWN_BUNDLE_HEX: &str =
        include_str!("../vendor/pepper-sync/src/client/test_data/v7_unknown_bundle.hex");

    fn decode_hex(s: &str) -> Vec<u8> {
        let s = s.trim();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    let v7_pq_fund = decode_hex(V7_PQ_FUND_HEX);
    let v7_unknown_bundle = decode_hex(V7_UNKNOWN_BUNDLE_HEX);
    let mut v7_truncated = v7_pq_fund.clone();
    v7_truncated.pop();
    let v7_txid = zcash_primitives::transaction::Transaction::read(
        v7_pq_fund.as_slice(),
        zcash_protocol::consensus::BranchId::Nu8,
    )
    .unwrap()
    .txid();

    #[derive(Clone)]
    struct V7Server {
        tip: Arc<std::sync::atomic::AtomicU64>,
        mempool_payloads: Arc<Mutex<Vec<Vec<u8>>>>,
        mempool_calls: Arc<AtomicUsize>,
        mempool_drained: Arc<tokio::sync::Notify>,
        tx_payload: Arc<Mutex<Vec<u8>>>,
        tx_calls: Arc<AtomicUsize>,
    }

    async fn v7_rpc(State(state): State<V7Server>, uri: Uri, body: Bytes) -> impl IntoResponse {
        let method = uri.path().rsplit('/').next().unwrap();
        let request = if body.len() >= 5 { &body[5..] } else { &[] };
        let tip = state.tip.load(Ordering::SeqCst);
        let messages = match method {
            "GetLightdInfo" => vec![
                [
                    bytes(4, b"main"),
                    bytes(18, b"0.5.0"),
                    number(5, 419_200),
                    number(7, tip),
                ]
                .concat(),
            ],
            "GetLatestBlock" => vec![[number(1, tip), bytes(2, &hash(tip))].concat()],
            "GetBlock" => vec![block(height(request))],
            "GetBlockRange" => {
                // Wait until mempool_monitor has drained the first mempool batch and
                // re-entered GetMempoolStream so sync_with_client processes the V7 frames.
                if !state.mempool_payloads.lock().unwrap().is_empty() {
                    let notified = state.mempool_drained.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if state.mempool_calls.load(Ordering::SeqCst) < 2 {
                        let _ =
                            tokio::time::timeout(std::time::Duration::from_secs(5), notified).await;
                    }
                }
                let ids = fields(request);
                let start = height(&ids[0].1);
                let end = height(&ids[1].1);
                (start..=end).map(block).collect()
            }
            "GetTreeState" => {
                let h = height(request);
                let h_hex: String = hash(h).iter().rev().map(|b| format!("{b:02x}")).collect();
                vec![
                    [
                        bytes(1, b"main"),
                        number(2, h),
                        bytes(3, h_hex.as_bytes()),
                        bytes(5, b"000000"),
                        bytes(6, b"000000"),
                        bytes(7, b"000000"),
                    ]
                    .concat(),
                ]
            }
            "GetSubtreeRoots" => vec![],
            "GetMempoolStream" => {
                let call = state.mempool_calls.fetch_add(1, Ordering::SeqCst);
                let payloads = state.mempool_payloads.lock().unwrap().clone();
                if call == 0 && !payloads.is_empty() {
                    payloads
                        .into_iter()
                        .map(|raw| [bytes(1, &raw), number(2, 0)].concat())
                        .collect()
                } else {
                    if call >= 1 {
                        state.mempool_drained.notify_waiters();
                    }
                    std::future::pending::<()>().await;
                    vec![]
                }
            }
            "GetTransaction" => {
                state.tx_calls.fetch_add(1, Ordering::SeqCst);
                let raw = state.tx_payload.lock().unwrap().clone();
                vec![[bytes(1, &raw), number(2, NU8_BIRTHDAY + 1)].concat()]
            }
            _ => {
                let mut headers = HeaderMap::new();
                headers.insert("content-type", "application/grpc".parse().unwrap());
                headers.insert("grpc-status", "12".parse().unwrap());
                return (headers, vec![]);
            }
        };
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/grpc".parse().unwrap());
        headers.insert("grpc-status", "0".parse().unwrap());
        (
            headers,
            messages.into_iter().flat_map(framed).collect::<Vec<u8>>(),
        )
    }

    let state = V7Server {
        tip: Arc::new(std::sync::atomic::AtomicU64::new(NU8_TIP)),
        mempool_payloads: Arc::new(Mutex::new(vec![
            v7_pq_fund.clone(),
            v7_unknown_bundle.clone(),
        ])),
        mempool_calls: Arc::new(AtomicUsize::new(0)),
        mempool_drained: Arc::new(tokio::sync::Notify::new()),
        tx_payload: Arc::new(Mutex::new(v7_pq_fund.clone())),
        tx_calls: Arc::new(AtomicUsize::new(0)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = axum::Router::new().fallback(v7_rpc).with_state(state);
        axum::serve(listener, app).await.unwrap();
    });

    // Part 1: Real Treasury::sync_once on Mainnet NU8 processes recognized V7 and skips
    // unrecognized ZIP-248 mempool bundles cleanly.
    let dir = tempfile::tempdir().unwrap();
    let mut treasury = Treasury::create(
        dir.path().join("state"),
        dir.path().join("key"),
        NU8_BIRTHDAY as u32,
        Some(zeroize::Zeroizing::new(SEED.into())),
    )
    .await
    .unwrap();
    treasury.configure_sync(SyncSettings::new(endpoint.clone(), 2).unwrap());
    treasury.sync_once(&CancellationToken::new()).await.unwrap();
    let sync = treasury.status().await.unwrap().sync.unwrap();
    assert_eq!(sync.phase, SyncPhase::Ready);
    assert_eq!(sync.height, Some(NU8_TIP));
    treasury.close().await.unwrap();

    // Part 2: Negative control -- a truncated V7 mempool transaction fails sync as invalid,
    // confirming Treasury::sync_once decoded the mempool stream rather than skipping it.
    let neg_state = V7Server {
        tip: Arc::new(std::sync::atomic::AtomicU64::new(NU8_TIP)),
        mempool_payloads: Arc::new(Mutex::new(vec![v7_truncated])),
        mempool_calls: Arc::new(AtomicUsize::new(0)),
        mempool_drained: Arc::new(tokio::sync::Notify::new()),
        tx_payload: Arc::new(Mutex::new(Vec::new())),
        tx_calls: Arc::new(AtomicUsize::new(0)),
    };
    let neg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let neg_endpoint = format!("http://{}", neg_listener.local_addr().unwrap());
    let neg_server = tokio::spawn(async move {
        let app = axum::Router::new().fallback(v7_rpc).with_state(neg_state);
        axum::serve(neg_listener, app).await.unwrap();
    });
    let neg_dir = tempfile::tempdir().unwrap();
    let mut neg_treasury = Treasury::create(
        neg_dir.path().join("state"),
        neg_dir.path().join("key"),
        NU8_BIRTHDAY as u32,
        Some(zeroize::Zeroizing::new(SEED.into())),
    )
    .await
    .unwrap();
    neg_treasury.configure_sync(SyncSettings::new(neg_endpoint, 2).unwrap());
    let err = neg_treasury
        .sync_once(&CancellationToken::new())
        .await
        .expect_err("truncated V7 mempool transaction must fail sync");
    assert!(
        format!("{err:#}").contains("indexer_invalid_transaction"),
        "{err:#}"
    );
    neg_treasury.close().await.unwrap();
    neg_server.abort();

    // Part 3: Confirmed V7 transaction processing over the application GrpcIndexer and
    // pepper_sync::sync_with_client on Mainnet NU8 -- recognized V7 succeeds, while an
    // unrecognized confirmed ZIP-248 bundle aborts with UnrecognizedBundles.
    let tx_payload = Arc::new(Mutex::new(v7_pq_fund));
    let tx_calls = Arc::new(AtomicUsize::new(0));
    let confirmed_state = V7Server {
        tip: Arc::new(std::sync::atomic::AtomicU64::new(NU8_TIP)),
        mempool_payloads: Arc::new(Mutex::new(Vec::new())),
        mempool_calls: Arc::new(AtomicUsize::new(0)),
        mempool_drained: Arc::new(tokio::sync::Notify::new()),
        tx_payload: tx_payload.clone(),
        tx_calls: tx_calls.clone(),
    };
    let confirmed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let confirmed_endpoint = format!("http://{}", confirmed_listener.local_addr().unwrap());
    let confirmed_server = tokio::spawn(async move {
        let app = axum::Router::new()
            .fallback(v7_rpc)
            .with_state(confirmed_state);
        axum::serve(confirmed_listener, app).await.unwrap();
    });

    let ctx = Arc::new(x402_treazury::network::NetworkContext::new(Default::default()).unwrap());
    #[allow(deprecated)]
    let shielded_ufvk =
        zcash_keys::keys::UnifiedFullViewingKey::from_sapling_extended_full_viewing_key(
            sapling_crypto::zip32::ExtendedSpendingKey::master(&[1; 32])
                .unwrap()
                .to_extended_full_viewing_key(),
        )
        .unwrap()
        .encode(&MAIN_NETWORK)
        .unwrap();
    let run_confirmed = |payload: Vec<u8>| {
        let ctx = ctx.clone();
        let confirmed_endpoint = confirmed_endpoint.clone();
        let tx_payload = tx_payload.clone();
        let shielded_ufvk = shielded_ufvk.clone();
        async move {
            *tx_payload.lock().unwrap() = payload;
            let mut wallet = LightWallet::new(
                ChainType::Mainnet,
                WalletConfig::Ufvk {
                    ufvk: shielded_ufvk,
                    birthday: NU8_BIRTHDAY as u32,
                    wallet_settings: WalletSettings::default(),
                },
            )
            .unwrap();
            pepper_sync::add_scan_targets(
                &mut wallet.sync_state,
                &[pepper_sync::wallet::ScanTarget::new(
                    BlockHeight::from_u32((NU8_BIRTHDAY + 1) as u32),
                    Some(v7_txid),
                )],
            );
            let wallet = Arc::new(tokio::sync::RwLock::new(wallet));
            let client = ctx
                .grpc(
                    &x402_treazury::network::IsolationId::treasury("nu8-v7-confirmed"),
                    &confirmed_endpoint,
                )
                .await
                .unwrap();
            let mode = Arc::new(std::sync::atomic::AtomicU8::new(
                pepper_sync::wallet::SyncMode::NotRunning as u8,
            ));
            let (progress, _progress_rx) = tokio::sync::watch::channel(None);
            let config = pepper_sync::config::SyncConfig {
                transparent_address_discovery: pepper_sync::config::TransparentAddressDiscovery {
                    scopes: pepper_sync::config::TransparentAddressDiscoveryScopes {
                        external: false,
                        internal: true,
                        refund: false,
                    },
                    gap_limit: 0,
                },
                performance_level: pepper_sync::config::PerformanceLevel::High,
                shutdown_on_completion: true,
            };
            pepper_sync::sync::sync_with_client(
                client,
                &MAIN_NETWORK,
                wallet,
                mode,
                progress,
                config,
            )
            .await
        }
    };

    run_confirmed(decode_hex(V7_PQ_FUND_HEX))
        .await
        .expect("confirmed NU8 V7 transaction must sync cleanly");
    assert_eq!(tx_calls.load(Ordering::SeqCst), 1);

    let confirmed_err = run_confirmed(v7_unknown_bundle)
        .await
        .expect_err("confirmed V7 transaction with unknown bundle must abort");
    assert!(
        matches!(
            confirmed_err,
            pepper_sync::error::SyncError::ScanError(pepper_sync::error::ScanError::ServerError(
                pepper_sync::error::ServerError::UnrecognizedBundles { .. }
            ))
        ),
        "{confirmed_err:?}"
    );
    assert_eq!(tx_calls.load(Ordering::SeqCst), 2);

    confirmed_server.abort();
    server.abort();
}
