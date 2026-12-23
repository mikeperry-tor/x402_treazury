//! Server-held credentials must not become diagnostic content. Vendor bodies are distinct.
#[path = "support/ports.rs"]
mod ports;
#[path = "support/tls.rs"]
mod tls;
use x402_treazury::network;
#[path = "support/capacity.rs"]
mod capacity_fixture;
use axum::{Router, http::StatusCode, routing::any};
use serde_json::json;
use x402_treazury::{
    catalog::{Config, RoutedRequest, build_tools, load_json},
    payment::{PaidClient, Payer, SpendPolicy},
    rotation::base::{BaseRpc, ChainQuery},
    server::{Server, http_app},
};
const SECRET: &str = "DUMMY_URL_CREDENTIAL_8675309";
fn clean(text: &str) {
    for secret in [SECRET, "DUMMY_PRIVATE_KEY", "DUMMY_BEARER", "DUMMY_SESSION"] {
        assert!(!text.contains(secret), "credential in diagnostic: {text}");
    }
}
fn payer() -> PaidClient {
    PaidClient::new(Payer::new(&format!("{:064x}", 1), SpendPolicy::dollars("1").unwrap()).unwrap())
}
#[tokio::test]
async fn fetch_help_payment_and_rpc_errors_exclude_url_credentials() {
    tls::install_trust();
    tls::install_trust();
    let http = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_merge([reqwest::Certificate::from_pem(tls::CA).unwrap()])
        .build()
        .unwrap();
    // Fetches use GET and JSON-RPC uses POST; both see the intended failure.
    let (address, task) =
        tls::serve(Router::new().route("/", any(|| async { StatusCode::BAD_GATEWAY }))).await;
    let origin = format!("https://{address}");
    let url = format!("{origin}/?api_key={SECRET}");
    // Positive control: reqwest's unfiltered status error really contains this sentinel.
    let raw = http
        .get(&url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap_err();
    assert!(raw.to_string().contains(SECRET));
    clean(&format!("{:#}", load_json(&url, &http).await.unwrap_err()));
    let rpc = BaseRpc::new(&url).unwrap();
    let err = rpc
        .view(ChainQuery {
            captures: Default::default(),
            wallets: vec![],
            pending: vec![],
        })
        .await
        .err()
        .unwrap();
    clean(&format!("{err:#}"));
    let diagnostic = err.to_string();
    assert!(
        diagnostic.contains("Base RPC eth_chainId") && diagnostic.contains("HTTP 502"),
        "{diagnostic}"
    );
    // The same adapter error may be retained by funding reconciliation for inspection.
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("state");
    let key = state.path().join("key");
    let mut store =
        x402_treazury::rotation::store::Store::create(&db, &key, 1, b"fixture").unwrap();
    let id = store.id().to_owned();
    crate::capacity_fixture::declare_and_allocate!(
        store,
        "fixture",
        crate::capacity_fixture::two_reserves("5"),
        Some(alloy_primitives::U256::from(1_000_000u64)),
        0
    )
    .unwrap();
    let job = store.funding_jobs().unwrap().remove(0);
    store
        .record_funding_observation_health(
            &job.id,
            &job.operation_id,
            100,
            1,
            Some(&err.to_string()),
        )
        .unwrap();
    drop(store);
    let store = x402_treazury::rotation::store::Store::open(&db, &key, &id).unwrap();
    let jobs = store.funding_jobs().unwrap();
    clean(&serde_json::to_string(&jobs).unwrap());
    assert_eq!(jobs[0].last_error.as_deref(), Some(diagnostic.as_str()));

    let config = Config {
        prefix: Some("safe".into()),
        help_url: Some(url.clone()),
        ..Default::default()
    };
    let tools = build_tools(
        &config,
        &json!({"openapi":"3.0.0","paths":{"/x":{"get":{"responses":{}}}}}),
        "safe",
    )
    .unwrap();
    let app = http_app(
        Server::new(tools, payer(), origin, None),
        "DUMMY_BEARER".into(),
    )
    .unwrap();
    let mcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", mcp.local_addr().unwrap());
    let mcp_task = tokio::spawn(async move { axum::serve(mcp, app).await.unwrap() });
    let result = http.post(endpoint).bearer_auth("DUMMY_BEARER")
        .header("accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"safe_help","arguments":{}}}))
        .send().await.unwrap();
    let content_type = result.headers()[reqwest::header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_owned();
    let result = result.text().await.unwrap();
    let decoded = x402_treazury::mcp_wire::response_json(result.as_bytes(), &content_type).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&decoded).unwrap()["result"]["isError"],
        true
    );
    clean(&result);
    mcp_task.abort();
    task.abort();
    // Connect failure exercises the initial payment request and spec fetch paths.
    let closed = ports::non_ephemeral_address().await;
    let url = format!("https://{closed}/?token={SECRET}");
    let route = RoutedRequest {
        json_media_type: None,
        headers: Default::default(),
        method: "GET".into(),
        url: url.clone(),
        query: Default::default(),
        body: None,
    };
    clean(&format!("{:#}", payer().execute(route).await.unwrap_err()));
    clean(&format!("{:#}", load_json(&url, &http).await.unwrap_err()));
}

#[tokio::test]
async fn executable_startup_and_inspection_do_not_print_environment_secrets() {
    tls::install_trust();
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("spec.json"),
        r#"{"openapi":"3.0.0","paths":{"/x":{"get":{"responses":{}}}}}"#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("config.toml"),
        "spec = 'spec.json'\nbase_url = 'https://example.com'\n",
    )
    .unwrap();
    for inspect in [true, false] {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"));
        cmd.current_dir(tmp.path())
            .env_clear()
            .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
            .env("EVM_PRIVATE_KEY", "DUMMY_PRIVATE_KEY")
            .env("X402_MCP_BEARER_TOKEN", "DUMMY_BEARER")
            .env("NEAR_USER_SESSION", "DUMMY_SESSION")
            .args(if inspect {
                vec!["config", "show"]
            } else {
                vec!["serve"]
            })
            .args(["--provider", "config.toml"])
            .kill_on_drop(true);
        let out = tokio::time::timeout(std::time::Duration::from_secs(20), cmd.output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.status.success(), inspect);
        clean(&String::from_utf8_lossy(&out.stdout));
        clean(&String::from_utf8_lossy(&out.stderr));
        if !inspect {
            assert!(String::from_utf8_lossy(&out.stderr).contains("invalid EVM private key"));
        }
    }
}
