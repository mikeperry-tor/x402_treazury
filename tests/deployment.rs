#[path = "deployment/assignment.rs"]
mod assignment;
#[path = "deployment/routing.rs"]
mod routing;
#[path = "deployment/startup_benchmark.rs"]
mod startup_benchmark;

#[path = "support/evm_address.rs"]
mod evm_address;
#[path = "support/ports.rs"]
mod ports;
#[path = "support/tls.rs"]
mod tls;
use axum::{
    Router,
    extract::{OriginalUri, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use x402_treazury::mcp_wire::McpResponse;
use x402_treazury::network;
use x402_treazury::{deployment::Deployment, payment::USDC};

#[derive(Clone)]
struct Vendor {
    name: &'static str,
    unsigned: Arc<AtomicUsize>,
    signed: Arc<AtomicUsize>,
    hold: Arc<AtomicBool>,
    arrived: Arc<Notify>,
    release: Arc<Notify>,
}
async fn endpoint(
    State(v): State<Vendor>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    if let Some(h) = headers.get("payment-signature") {
        let p: Value = serde_json::from_slice(&STANDARD.decode(h.as_bytes()).unwrap()).unwrap();
        v.signed.fetch_add(1, Ordering::SeqCst);
        if v.hold.swap(false, Ordering::SeqCst) {
            v.arrived.notify_one();
            v.release.notified().await;
        }
        return axum::Json(json!({"vendor":v.name,"query":uri.query(),"payer":p["payload"]["authorization"]["from"]})).into_response();
    }
    v.unsigned.fetch_add(1, Ordering::SeqCst);
    let amount = if uri.path().ends_with("expensive") {
        "50000"
    } else {
        "14000"
    };
    let challenge = json!({"x402Version":2,"resource":{"url":"https://localhost/pay","description":"paid","mimeType":"application/json"},
        "accepts":[{"scheme":"exact","network":"eip155:8453","asset":USDC,"amount":amount,
        "payTo":"0x0000000000000000000000000000000000000003","maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}}]});
    (
        StatusCode::PAYMENT_REQUIRED,
        [(
            "payment-required",
            STANDARD.encode(serde_json::to_vec(&challenge).unwrap()),
        )],
    )
        .into_response()
}
async fn vendor(name: &'static str, prefix: &str) -> (String, Vendor, tokio::task::JoinHandle<()>) {
    let state = Vendor {
        name,
        unsigned: Arc::default(),
        signed: Arc::default(),
        hold: Arc::default(),
        arrived: Arc::default(),
        release: Arc::default(),
    };
    tls::install_trust();
    let listener = tls::listener().await;
    let base = format!(
        "https://{}{prefix}",
        axum::serve::Listener::local_addr(&listener).unwrap()
    );
    let app = Router::new()
        .route(&format!("{prefix}/pay"), get(endpoint))
        .route(&format!("{prefix}/expensive"), get(endpoint))
        .with_state(state.clone());
    (
        base,
        state,
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }),
    )
}
fn spec(base: &str) -> Value {
    json!({"servers":[{"url":base}],"paths":{
        "/pay":{"get":{"parameters":[{"name":"q","in":"query","schema":{"type":"string"}}]}},
        "/hidden":{"get":{}},"/expensive":{"get":{}}}})
}
fn configuration() -> String {
    r#"
version = 1
[sources.alpha]
spec = "alpha.json"
[sources.beta]
spec = "beta.json"
[wallets.shared]
mode = "static"
private_key_env = "TEST_KEY"
max_api_payment_usdc = "0.02"
[servers.research]
listen = "127.0.0.1:0"
bearer_token_env = "RESEARCH_TOKEN"
wallet = "shared"
sources = ["alpha", "beta"]
include_tools = ["alpha_*", "beta_pay"]
exclude_tools = ["alpha_hidden"]
[servers.beta_only]
listen = "127.0.0.1:0"
bearer_token_env = "BETA_TOKEN"
wallet = "shared"
sources = ["beta"]
include_tools = ["beta_pay"]
"#
    .into()
}
#[tokio::test]
async fn empty_treasury_path_cannot_select_the_deployment_parent() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        &dir.path().canonicalize().unwrap(),
        &(configuration() + "\n[treasury]\nstate_dir=''\n"),
    );
    assert!(Deployment::show_config(&path).await.is_err());
    assert!(Deployment::load(&path).await.is_err());
    assert!(!dir.path().join("state.sqlite").exists());
}

fn write_config(dir: &std::path::Path, text: &str) -> std::path::PathBuf {
    let path = dir.join("servers.toml");
    std::fs::write(&path, text).unwrap();
    path
}
fn env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("TEST_KEY".into(), format!("{:064x}", 1)),
        ("RESEARCH_TOKEN".into(), "research-secret".into()),
        ("BETA_TOKEN".into(), "beta-secret".into()),
    ])
}
async fn rpc(
    http: &reqwest::Client,
    address: std::net::SocketAddr,
    token: &str,
    method: &str,
    params: Value,
) -> Value {
    let response = http
        .post(format!("http://{address}/mcp"))
        .bearer_auth(token)
        .header("accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.mcp_json().await.unwrap()
}
#[tokio::test]
async fn listeners_filter_authenticate_route_pay_and_drain_together() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    tls::install_trust();
    let (a, state, va) = vendor("alpha", "/api").await;
    let (b, beta, vb) = vendor("beta", "/gateway").await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("alpha.json"), spec(&a).to_string()).unwrap();
    std::fs::write(dir.path().join("beta.json"), spec(&b).to_string()).unwrap();
    let path = write_config(dir.path(), &configuration());
    let deployment = Deployment::load(&path).await.unwrap();
    let inventory = deployment.inventory();
    assert_eq!(inventory[0].tools.len(), 1);
    assert_eq!(inventory[1].tools.len(), 3);
    let running = deployment.bind(&env()).await.unwrap();
    let addresses: BTreeMap<_, _> = running.addresses().into_iter().collect();
    let research = addresses["research"];
    let limited = addresses["beta_only"];
    let stop = CancellationToken::new();
    let task = tokio::spawn(running.serve(stop.clone()));
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    for (address, wrong) in [
        (research, "beta-secret"),
        (limited, "research-secret"),
        (research, ""),
    ] {
        let r = http
            .post(format!("http://{address}/mcp"))
            .bearer_auth(wrong)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        assert_eq!(r.headers()["www-authenticate"], "Bearer");
    }
    let listed = rpc(&http, limited, "beta-secret", "tools/list", json!({})).await;
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 1);
    for name in ["alpha_pay", "beta_hidden"] {
        let r = rpc(
            &http,
            limited,
            "beta-secret",
            "tools/call",
            json!({"name":name,"arguments":{}}),
        )
        .await;
        assert_eq!(r["result"]["isError"], true);
    }
    let (first, second) = tokio::join!(
        rpc(
            &http,
            research,
            "research-secret",
            "tools/call",
            json!({"name":"alpha_pay","arguments":{"q":"one two"}})
        ),
        rpc(
            &http,
            limited,
            "beta-secret",
            "tools/call",
            json!({"name":"beta_pay","arguments":{"q":"other"}})
        )
    );
    let body = |r: &Value| {
        serde_json::from_str::<Value>(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    assert_eq!(body(&first)["vendor"], "alpha");
    assert_eq!(body(&first)["query"], "q=one+two");
    assert_eq!(body(&second)["vendor"], "beta");
    assert_eq!(body(&first)["payer"], body(&second)["payer"]);
    assert_eq!(
        body(&first)["payer"].as_str().unwrap().to_lowercase(),
        "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf"
    );
    let across = rpc(
        &http,
        research,
        "research-secret",
        "tools/call",
        json!({"name":"beta_pay","arguments":{}}),
    )
    .await;
    assert_eq!(body(&across)["vendor"], "beta");
    let rejected = rpc(
        &http,
        research,
        "research-secret",
        "tools/call",
        json!({"name":"alpha_expensive","arguments":{}}),
    )
    .await;
    assert_eq!(rejected["result"]["isError"], true);
    assert_eq!(state.signed.load(Ordering::SeqCst), 1);
    assert_eq!(beta.signed.load(Ordering::SeqCst), 2);
    // Identify connections while these listeners still own their addresses.
    // A new connection after shutdown could instead reach another port-0 fixture.
    let mut connections = Vec::new();
    for (address, token) in [(research, "research-secret"), (limited, "beta-secret")] {
        let connection = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream.write_all(format!(
                "HEAD / HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\n\r\n"
            ).as_bytes()).await.unwrap();
            let mut connection = BufReader::new(stream);
            let mut line = String::new();
            assert!(connection.read_line(&mut line).await.unwrap() > 0);
            assert!(line.starts_with("HTTP/1.1 404 "), "{line}");
            loop {
                line.clear();
                assert!(connection.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            assert!(connection.buffer().is_empty(), "HEAD has no response body");
            assert!(matches!(connection.get_ref().try_read(&mut [0]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
            connection
        })
        .await
        .unwrap();
        connections.push(connection);
    }
    // Shutdown must drain an already submitted payment instead of dropping its response.
    state.hold.store(true, Ordering::SeqCst);
    let call = tokio::spawn({
        let http = http.clone();
        async move {
            rpc(
                &http,
                research,
                "research-secret",
                "tools/call",
                json!({"name":"alpha_pay","arguments":{}}),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), state.arrived.notified())
        .await
        .unwrap();
    let healthy = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        rpc(
            &http,
            limited,
            "beta-secret",
            "tools/call",
            json!({"name":"beta_pay","arguments":{}}),
        ),
    )
    .await
    .expect("slow alpha must not block healthy beta");
    assert_eq!(body(&healthy)["vendor"], "beta");
    assert!(!call.is_finished());
    stop.cancel();
    assert!(!task.is_finished());
    state.release.notify_one();
    assert_eq!(body(&call.await.unwrap())["vendor"], "alpha");
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    for mut connection in connections {
        assert_eq!(connection.read(&mut [0]).await.unwrap(), 0);
    }
    va.abort();
    vb.abort();
}

#[tokio::test]
async fn validation_and_inventory_need_no_wallet_credentials() {
    tls::install_trust();
    let dir = tempfile::tempdir().unwrap();
    for name in ["alpha", "beta"] {
        std::fs::write(
            dir.path().join(format!("{name}.json")),
            spec("https://127.0.0.1:1").to_string(),
        )
        .unwrap();
    }
    let path = write_config(dir.path(), &configuration());
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .args(["catalog", "tools", "--config", path.to_str().unwrap()])
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let advisory = configuration().replace(
        "exclude_tools = [\"alpha_hidden\"]",
        "exclude_tools = [\"alpha_typo\"]",
    );
    let inventory = Deployment::load(&write_config(dir.path(), &advisory))
        .await
        .unwrap()
        .inventory();
    let tools: std::collections::BTreeSet<_> = inventory
        .iter()
        .find(|server| server.server == "research")
        .unwrap()
        .tools
        .iter()
        .map(|tool| tool.tool.name.as_str())
        .collect();
    assert_eq!(
        tools,
        std::collections::BTreeSet::from([
            "alpha_expensive",
            "alpha_hidden",
            "alpha_pay",
            "beta_pay"
        ])
    );
    let invalid = [
        (
            configuration().replace("version = 1", "version = 2"),
            "version",
        ),
        (
            configuration().replace("wallet = \"shared\"", "wallet = \"missing\""),
            "unknown wallet",
        ),
        (
            configuration().replace("sources = [\"beta\"]", "sources = [\"missing\"]"),
            "unknown source",
        ),
        (
            configuration().replace(
                "include_tools = [\"beta_pay\"]",
                "include_tools = [\"beta_typo\"]",
            ),
            "unknown tool selector",
        ),
        (
            configuration().replace(
                "include_tools = [\"beta_pay\"]",
                "include_tools = [\"missing_*\"]",
            ),
            "no tools selected",
        ),
        (
            configuration().replace("mode = \"static\"", "mode = \"zcash_rotation\""),
            "unknown field",
        ),
        (
            configuration().replace("127.0.0.1:0", "127.0.0.1:8173"),
            "duplicate listener",
        ),
        (
            configuration().replace(
                "max_api_payment_usdc = \"0.02\"",
                "max_api_payment_usdc = \"-1\"",
            ),
            "invalid max_api_payment_usdc",
        ),
        (
            format!("unknown = true\n{}", configuration()),
            "unknown field",
        ),
    ];
    for (text, message) in invalid {
        let error = match Deployment::load(&write_config(dir.path(), &text)).await {
            Err(e) => format!("{e:#}"),
            Ok(_) => panic!("accepted {message}"),
        };
        assert!(error.contains(message), "{error}");
    }
}

#[tokio::test]
async fn optional_auth_is_explicit_and_independent_per_listener() {
    tls::install_trust();
    let dir = tempfile::tempdir().unwrap();
    for name in ["alpha", "beta"] {
        std::fs::write(
            dir.path().join(format!("{name}.json")),
            spec("https://127.0.0.1:1").to_string(),
        )
        .unwrap();
    }
    let original = configuration();
    let missing = original.replace("bearer_token_env = \"RESEARCH_TOKEN\"", "");
    let path = write_config(dir.path(), &missing);
    assert!(Deployment::show_config(&path).await.is_err());
    let conflicting = original.replace(
        "bearer_token_env = \"RESEARCH_TOKEN\"",
        "auth = false\nbearer_token_env = \"RESEARCH_TOKEN\"",
    );
    write_config(dir.path(), &conflicting);
    assert!(Deployment::show_config(&path).await.is_err());
    for (replacement, configured_auth) in [
        ("auth = false", false),
        ("bearer_token_env = \"X402_TREAZURY_MCP_TOKEN\"", true),
    ] {
        let text = original.replace("bearer_token_env = \"RESEARCH_TOKEN\"", replacement);
        write_config(dir.path(), &text);
        let shown = Deployment::show_config(&path).await.unwrap();
        assert_eq!(shown["servers"]["research"]["auth"], configured_auth);
        assert_eq!(shown["servers"]["beta_only"]["auth"], true);
        let mut environment = env();
        environment.remove("RESEARCH_TOKEN");
        if configured_auth {
            assert!(
                Deployment::load(&path)
                    .await
                    .unwrap()
                    .bind(&environment)
                    .await
                    .is_err()
            );
            environment.insert("X402_TREAZURY_MCP_TOKEN".into(), "research-fixture".into());
        }
        let running = Deployment::load(&path)
            .await
            .unwrap()
            .bind(&environment)
            .await
            .unwrap();
        let addresses: BTreeMap<_, _> = running.addresses().into_iter().collect();
        let stop = CancellationToken::new();
        let task = tokio::spawn(running.serve(stop.clone()));
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        for (listener, token, expected) in [
            ("research", None, if configured_auth { 401 } else { 200 }),
            ("research", Some("research-fixture"), 200),
            ("beta_only", None, 401),
            ("beta_only", Some("research-fixture"), 401),
        ] {
            let mut request = http.post(format!("http://{}/mcp", addresses[listener]));
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let response = request
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}))
            .send().await.unwrap();
            assert_eq!(response.status().as_u16(), expected);
        }
        stop.cancel();
        task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn binding_is_atomic_and_missing_auth_opens_no_port() {
    tls::install_trust();
    let dir = tempfile::tempdir().unwrap();
    for name in ["alpha", "beta"] {
        std::fs::write(
            dir.path().join(format!("{name}.json")),
            spec("https://127.0.0.1:1").to_string(),
        )
        .unwrap();
    }
    let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied = reserved.local_addr().unwrap();
    let address = ports::non_ephemeral_address().await;
    // BTree order binds beta_only first, then fails research. Both must close.
    let text = configuration()
        .replacen("127.0.0.1:0", &occupied.to_string(), 1)
        .replacen("127.0.0.1:0", &address.to_string(), 1);
    let path = write_config(dir.path(), &text);
    assert!(
        Deployment::load(&path)
            .await
            .unwrap()
            .bind(&BTreeMap::new())
            .await
            .is_err()
    );
    assert!(
        Deployment::load(&path)
            .await
            .unwrap()
            .bind(&env())
            .await
            .is_err()
    );
    ports::assert_released(address).await;
}

#[tokio::test]
async fn extended_providers_keep_overrides_and_resolve_declaring_paths() {
    tls::install_trust();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("config")).unwrap();
    for name in ["alpha", "beta"] {
        std::fs::write(
            dir.path().join(format!("{name}.json")),
            spec("https://127.0.0.1:1").to_string(),
        )
        .unwrap();
    }
    std::fs::write(
        dir.path().join("vendor.toml"),
        r#"spec = "alpha.json"
prefix = "alpha"
instructions_text = "Use alpha_pay"
help_url = "https://127.0.0.1:1/llms.txt"
[overrides.alpha_pay]
description = "Authored instructions"
"#,
    )
    .unwrap();
    let text = configuration()
        .replacen("spec = \"alpha.json\"", "extends = \"../vendor.toml\"", 1)
        .replace("spec = \"beta.json\"", "spec = \"../beta.json\"");
    let path = write_config(&dir.path().join("config"), &text);
    let deployment = Deployment::load(&path).await.unwrap();
    let inventory = deployment.inventory();
    let pay = inventory[1]
        .tools
        .iter()
        .find(|t| t.tool.name == "alpha_pay")
        .unwrap();
    assert_eq!(pay.tool.description, "Authored instructions Cost: unknown.");
    assert!(
        inventory[1]
            .tools
            .iter()
            .any(|t| t.tool.name == "alpha_help")
    );
    std::fs::write(
        dir.path().join("vendor.toml"),
        "extends = \"other.toml\"\nspec = \"alpha.json\"\n",
    )
    .unwrap();
    assert!(Deployment::load(&path).await.is_err());
}

#[tokio::test]
async fn serving_and_inventory_do_not_send_unsolicited_endpoint_requests() {
    tls::install_trust();
    let (base, state, vendor) = vendor("shared", "/api").await;
    let dir = tempfile::tempdir().unwrap();
    for file in ["alpha.json", "beta.json"] {
        std::fs::write(dir.path().join(file), spec(&base).to_string()).unwrap();
    }
    let config = configuration().replace(
        "include_tools = [\"alpha_*\", \"beta_pay\"]",
        "include_tools = [\"alpha_pay\", \"beta_pay\"]",
    );
    let path = write_config(dir.path(), &config);
    let deployment = Deployment::load(&path).await.unwrap();
    let _ = deployment.inventory();
    assert_eq!(state.unsigned.load(Ordering::SeqCst), 0);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
        .env_clear()
        .envs(std::env::var("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .args(["catalog", "tools", "--config", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(state.unsigned.load(Ordering::SeqCst), 0);
    let running = deployment.bind(&env()).await.unwrap();
    assert_eq!(state.unsigned.load(Ordering::SeqCst), 0);
    let addresses = running.addresses();
    let stop = CancellationToken::new();
    let task = tokio::spawn(running.serve(stop.clone()));
    let http = reqwest::Client::new();
    for (name, address) in addresses {
        for _ in 0..3 {
            let result = rpc(
                &http,
                address,
                if name == "research" {
                    "research-secret"
                } else {
                    "beta-secret"
                },
                "tools/list",
                json!({}),
            )
            .await;
            for tool in result["result"]["tools"].as_array().unwrap() {
                assert!(
                    tool["description"]
                        .as_str()
                        .unwrap()
                        .contains("Cost: unknown.")
                );
            }
        }
    }
    assert_eq!(state.unsigned.load(Ordering::SeqCst), 0);
    assert_eq!(state.signed.load(Ordering::SeqCst), 0);
    stop.cancel();
    task.await.unwrap().unwrap();
    vendor.abort();
}

#[tokio::test]
async fn wallet_bindings_are_explicit_offline_and_provider_files_cannot_assign_them() {
    tls::install_trust();
    let dir = tempfile::tempdir().unwrap();
    let text = configuration().replace("[sources.beta]", "[sources.beta]\nwallet = 'specific'")
        + "\n[wallets.specific]\nmode='static'\nprivate_key_env='SOURCE_KEY'\n";
    let path = write_config(dir.path(), &text);
    // Specs intentionally absent: showing configuration must not load catalogs.
    let shown = Deployment::show_config(&path).await.unwrap();
    assert_eq!(shown["sources"]["beta"]["wallet"], "specific");
    assert!(shown["sources"]["beta"]["settings"].get("wallet").is_none());
    assert_eq!(
        shown["wallet_bindings"]["research"]["alpha"],
        json!({"wallet":"shared","origin":"servers.research.wallet"})
    );
    assert_eq!(
        shown["wallet_bindings"]["research"]["beta"],
        json!({"wallet":"specific","origin":"sources.beta.wallet"})
    );
    assert_eq!(
        shown["wallet_bindings"]["beta_only"]["beta"]["wallet"],
        "specific"
    );
    write_config(
        dir.path(),
        &text.replace("wallet = 'specific'", "wallet = 987654321"),
    );
    let error = Deployment::show_config(&path).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<x402_treazury::config_io::ParseError>(),
        Some(x402_treazury::config_io::ParseError::Toml(..))
    ));
    assert!(!format!("{error:?}").contains("987654321"));
    for (bad, expected) in [
        (
            text.replace("wallet = 'specific'", "wallet = 'missing'"),
            "unknown wallet",
        ),
        (
            text.replace("wallet = 'specific'", "wallet = ''"),
            "unknown wallet",
        ),
        (
            text.replace("wallet = \"shared\"\n", ""),
            "wallet required on source or server",
        ),
        (
            text.replace("wallet = \"shared\"", "wallet = 'missing'"),
            "unknown wallet",
        ),
    ] {
        write_config(dir.path(), &bad);
        let error = Deployment::show_config(&path).await.unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    }
    let source_only = text
        .replace("wallet = \"shared\"\n", "")
        .replace("[sources.alpha]", "[sources.alpha]\nwallet='shared'");
    write_config(dir.path(), &source_only);
    assert!(
        Deployment::show_config(&path).await.unwrap()["servers"]["research"]["wallet"].is_null()
    );
    for file in ["alpha.json", "beta.json"] {
        std::fs::write(
            dir.path().join(file),
            spec("https://example.invalid").to_string(),
        )
        .unwrap();
    }
    let deployment = Deployment::load(&path).await.unwrap();
    let inventory = deployment.inventory();
    assert!(inventory[1].default_wallet.is_none());
    assert_eq!(inventory[1].wallet_bindings["beta"].wallet, "specific");
    // Provider files cannot set identities, even when the source overrides them.
    std::fs::write(
        dir.path().join("provider.toml"),
        "spec='alpha.json'\nwallet='shared'\n",
    )
    .unwrap();
    write_config(
        dir.path(),
        &source_only.replace("spec = \"alpha.json\"", "extends='provider.toml'"),
    );
    assert!(Deployment::show_config(&path).await.is_err());
    assert!(
        x402_treazury::config::load(&dir.path().join("provider.toml"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn source_wallet_overrides_route_real_signatures_across_server_defaults() {
    tls::install_trust();
    let (base, _, vendor) = vendor("api", "/api").await;
    let dir = tempfile::tempdir().unwrap();
    for file in ["alpha.json", "beta.json"] {
        std::fs::write(dir.path().join(file), spec(&base).to_string()).unwrap();
    }
    let text = configuration()
        .replace("[sources.beta]", "[sources.beta]\nwallet='specific'")
        .replace("sources = [\"beta\"]", "sources = [\"alpha\", \"beta\"]")
        .replace(
            "include_tools = [\"beta_pay\"]",
            "include_tools = [\"alpha_pay\", \"beta_pay\"]",
        );
    let (research, beta) = text.split_once("[servers.beta_only]").unwrap();
    let text = format!(
        "{research}[servers.beta_only]{}",
        beta.replace("wallet = \"shared\"", "wallet='other'")
    ) + r#"
[wallets.specific]
mode='static'
private_key_env='SOURCE_KEY'
[wallets.other]
mode='static'
private_key_env='OTHER_KEY'
[wallets.unused]
mode='static'
private_key_env='DO_NOT_READ'
[servers.source_only]
listen='127.0.0.1:0'
bearer_token_env='BETA_TOKEN'
sources=['beta']
include_tools=['beta_pay']
[servers.overridden]
listen='127.0.0.1:0'
bearer_token_env='BETA_TOKEN'
wallet='unused'
sources=['beta']
include_tools=['beta_pay']
"#;
    let path = write_config(dir.path(), &text);
    let deployment = Deployment::load(&path).await.unwrap();
    let mut env = env();
    env.insert("SOURCE_KEY".into(), format!("{:064x}", 2));
    env.insert("OTHER_KEY".into(), format!("{:064x}", 3));
    // The overridden default has no environment secret and must not load a signer.
    let running = deployment.bind(&env).await.unwrap();
    let addresses: BTreeMap<_, _> = running.addresses().into_iter().collect();
    let stop = CancellationToken::new();
    let task = tokio::spawn(running.serve(stop.clone()));
    let http = reqwest::Client::new();
    for (server, tool, key) in [
        ("research", "alpha_pay", 1),
        ("research", "beta_pay", 2),
        ("beta_only", "alpha_pay", 3),
        ("beta_only", "beta_pay", 2),
        ("source_only", "beta_pay", 2),
        ("overridden", "beta_pay", 2),
    ] {
        let reply = rpc(
            &http,
            addresses[server],
            if server == "research" {
                "research-secret"
            } else {
                "beta-secret"
            },
            "tools/call",
            json!({"name":tool,"arguments":{}}),
        )
        .await;
        let body: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let signer = evm_address::address_for_key(&format!("{key:064x}"));
        assert_eq!(
            body["payer"].as_str().unwrap().to_lowercase(),
            signer.to_string().to_lowercase(),
            "{server}/{tool}"
        );
    }
    stop.cancel();
    task.await.unwrap().unwrap();
    vendor.abort();
}

#[tokio::test]
async fn remote_catalogs_progress_together_before_complete_inventory_publication() {
    tls::install_trust();
    use std::time::Duration;
    let gates = Arc::new([
        tokio::sync::Semaphore::new(0),
        tokio::sync::Semaphore::new(0),
    ]);
    let (arrived, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let vendor_gates = gates.clone();
    let app = Router::new().fallback(get(move |uri: OriginalUri, headers: HeaderMap| {
        let gates = vendor_gates.clone();
        let arrived = arrived.clone();
        async move {
            assert!(!headers.contains_key("payment-signature"));
            let id = if uri.path().starts_with("/alpha") {
                0
            } else {
                1
            };
            arrived.send(id).unwrap();
            gates[id].acquire().await.unwrap().forget();
            axum::Json(json!({"paths":{"/pay":{"get":{"summary":"Pay","pricing":{"amount":"0.001","currency":"USD"}}}}}))
        }
    }));
    let listener = tls::listener().await;
    let base = format!(
        "https://{}",
        axum::serve::Listener::local_addr(&listener).unwrap()
    );
    let vendor = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        &configuration()
            .replace("exclude_tools = [\"alpha_hidden\"]", "exclude_tools = []")
            .replace(
                "spec = \"alpha.json\"",
                &format!("spec='{base}/alpha'\nbase_url='{base}/alpha'\npricing={{source='catalog',format='payment-info',key='pricing'}}"),
            )
            .replace(
                "spec = \"beta.json\"",
                &format!("spec='{base}/beta'\nbase_url='{base}/beta'\npricing={{source='catalog',format='payment-info',key='pricing'}}"),
            ),
    );
    let pending =
        tokio::spawn(async move { Deployment::load(&path).await.unwrap().bind(&env()).await });
    let mut seen = Vec::new();
    for _ in 0..2 {
        seen.push(
            tokio::time::timeout(Duration::from_secs(5), arrivals.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    seen.sort();
    assert_eq!(
        seen,
        [0, 1],
        "both catalogs start downloading before either responds"
    );
    gates[1].add_permits(1);
    assert!(
        !pending.is_finished(),
        "startup must still await the other source"
    );
    gates[0].add_permits(1);
    let running = tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let addresses = running.addresses();
    let stop = CancellationToken::new();
    let server = tokio::spawn(running.serve(stop.clone()));
    let http = reqwest::Client::new();
    for (name, address) in addresses {
        let result = rpc(
            &http,
            address,
            if name == "research" {
                "research-secret"
            } else {
                "beta-secret"
            },
            "tools/list",
            json!({}),
        )
        .await;
        let tools = result["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            if name == "research" {
                vec!["alpha_pay", "beta_pay"]
            } else {
                vec!["beta_pay"]
            }
        );
        assert!(
            tools
                .iter()
                .all(|t| t["description"].as_str().unwrap().contains("$0.001"))
        );
    }
    stop.cancel();
    server.await.unwrap().unwrap();
    assert!(
        arrivals.try_recv().is_err(),
        "catalog publication must not acquire API endpoint prices"
    );
    vendor.abort();
}

#[tokio::test]
async fn repeated_inventory_reads_preserve_authored_guidance_without_endpoint_io() {
    tls::install_trust();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let listener = tls::listener().await;
    let base = format!(
        "https://{}",
        axum::serve::Listener::local_addr(&listener).unwrap()
    );
    let app = Router::new().route(
        "/read",
        get(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                "free response"
            }
        }),
    );
    let vendor = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("spec.json"), json!({"servers":[{"url":base}],"paths":{"/read":{"get":{"summary":"Vendor guidance","parameters":[{"name":"q","in":"query","schema":{"type":"string"}}]}}}}).to_string()).unwrap();
    let path = dir.path().join("deployment.toml");
    std::fs::write(
        &path,
        r#"version=1
[sources.alpha]
spec='spec.json'
[sources.alpha.overrides.alpha_read]
description='Authored guidance stays intact'
[wallets.unused]
mode='static'
private_key_env='UNUSED'
[servers.test]
listen='127.0.0.1:0'
bearer_token_env='UNUSED'
wallet='unused'
sources=['alpha']
"#,
    )
    .unwrap();
    let deployment = Deployment::load(&path).await.unwrap();
    let original = serde_json::to_value(deployment.inventory()).unwrap();
    for _ in 0..2 {
        assert_eq!(
            serde_json::to_value(deployment.inventory()).unwrap(),
            original
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
    vendor.abort();
}

#[tokio::test]
async fn host_policy_is_listener_local_and_visible_in_config() {
    tls::install_trust();
    let dir = tempfile::tempdir().unwrap();
    for name in ["alpha", "beta"] {
        std::fs::write(
            dir.path().join(format!("{name}.json")),
            spec("https://127.0.0.1:1").to_string(),
        )
        .unwrap();
    }
    let text = configuration()
        .replace(
            "[servers.research]",
            "[servers.research]\nallowed_hosts = ['research.example']",
        )
        .replace(
            "[servers.beta_only]",
            "[servers.beta_only]\ndisable_host_check = true",
        );
    let path = write_config(dir.path(), &text);
    let shown = Deployment::show_config(&path).await.unwrap();
    assert_eq!(
        shown["servers"]["research"]["allowed_hosts"],
        json!(["research.example"])
    );
    assert_eq!(shown["servers"]["beta_only"]["disable_host_check"], true);
    let running = Deployment::load(&path)
        .await
        .unwrap()
        .bind(&env())
        .await
        .unwrap();
    let addresses: BTreeMap<_, _> = running.addresses().into_iter().collect();
    let stop = CancellationToken::new();
    let task = tokio::spawn(running.serve(stop.clone()));
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    for (name, host, expected) in [
        ("research", "research.example", 200),
        ("research", "other.example", 403),
        ("beta_only", "other.example", 200),
    ] {
        let token_env = if name == "research" {
            "RESEARCH_TOKEN"
        } else {
            "BETA_TOKEN"
        };
        let response = http.post(format!("http://{}/mcp", addresses[name]))
            .bearer_auth(&env()[token_env]).header("host", host)
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}))
            .send().await.unwrap();
        assert_eq!(response.status().as_u16(), expected);
    }
    stop.cancel();
    task.await.unwrap().unwrap();
    write_config(
        dir.path(),
        &text.replace(
            "allowed_hosts = ['research.example']",
            "allowed_hosts = ['research.example']\ndisable_host_check = true",
        ),
    );
    assert!(Deployment::show_config(&path).await.is_err());
}

#[tokio::test]
async fn on_demand_listing_preserves_filters_caps_wallets_and_reference_scope() {
    tls::install_trust();
    let (base, state, vendor_task) = vendor("lazy", "/api").await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("alpha.json"), spec(&base).to_string()).unwrap();
    std::fs::write(dir.path().join("beta.json"), spec(&base).to_string()).unwrap();
    let text = configuration().replace(
        "[servers.research]",
        "[servers.research]\ndiscover_on_demand=true",
    );
    let path = write_config(dir.path(), &text);
    let deployment = Deployment::load(&path).await.unwrap();
    let inventory = deployment.inventory();
    let research = inventory.iter().find(|i| i.server == "research").unwrap();
    assert!(research.discover_on_demand);
    assert_eq!(research.management_tools.len(), 2);
    assert_eq!(research.tools.len(), 3);
    let running = deployment.bind(&env()).await.unwrap();
    let addresses: BTreeMap<_, _> = running.addresses().into_iter().collect();
    let stop = CancellationToken::new();
    let task = tokio::spawn(running.serve(stop.clone()));
    let http = reqwest::Client::new();
    let lazy = addresses["research"];
    let ordinary = addresses["beta_only"];
    let listed = rpc(&http, lazy, "research-secret", "tools/list", json!({})).await;
    let query_help =
        listed["result"]["tools"][0]["inputSchema"]["properties"]["query"]["description"]
            .as_str()
            .unwrap();
    assert!(query_help.contains("Describe the tool you need"));
    assert!(query_help.contains("Omit or pass blank text to list callable tools"));
    let names: Vec<_> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["x402_treazury_tools_search", "x402_treazury_tool_call"]
    );
    let ordinary_list = rpc(&http, ordinary, "beta-secret", "tools/list", json!({})).await;
    assert_eq!(ordinary_list["result"]["tools"][0]["name"], "beta_pay");
    let search = rpc(
        &http,
        lazy,
        "research-secret",
        "tools/call",
        json!({"name":"x402_treazury_tools_search","arguments":{"query":"alpha_","limit":1}}),
    )
    .await;
    let first = &search["result"]["structuredContent"];
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    let cursor = first["next_cursor"].clone();
    assert!(cursor.is_string());
    let second = rpc(&http,lazy,"research-secret","tools/call",json!({"name":"x402_treazury_tools_search","arguments":{"query":"alpha_","limit":1,"cursor":cursor}})).await;
    let items = [
        first["items"][0].clone(),
        second["result"]["structuredContent"]["items"][0].clone(),
    ];
    for item in &items {
        let expected = research
            .tools
            .iter()
            .find(|t| t.tool.name == item["tool_id"])
            .unwrap();
        assert_eq!(item["description"], expected.tool.description);
        assert_eq!(item["input_schema"], expected.tool.input_schema);
        assert_ne!(item["tool_id"], "alpha_hidden");
    }
    assert_eq!(state.unsigned.load(Ordering::SeqCst), 0);
    let pay = items.iter().find(|t| t["tool_id"] == "alpha_pay").unwrap();
    let bad = rpc(&http,lazy,"research-secret","tools/call",json!({"name":"x402_treazury_providers_add_remote","arguments":{"spec_url":"https://example.com/spec"}})).await;
    assert_eq!(bad["result"]["isError"], true);
    let cross = rpc(&http,ordinary,"beta-secret","tools/call",json!({"name":"x402_treazury_tool_call","arguments":{"tool_id":pay["tool_id"],"arguments":{}}})).await;
    assert_eq!(cross["result"]["isError"], true);
    let result = rpc(&http,lazy,"research-secret","tools/call",json!({"name":"x402_treazury_tool_call","arguments":{"tool_id":pay["tool_id"],"arguments":{"q":"kept"}}})).await;
    assert_ne!(result["result"]["isError"], true);
    let paid: Value =
        serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let key = evm_address::address_for_key(&format!("{:064x}", 1));
    assert_eq!(
        paid["payer"].as_str().unwrap().to_lowercase(),
        key.to_string().to_lowercase()
    );
    assert_eq!(paid["query"], "q=kept");
    let expensive = items
        .iter()
        .find(|t| t["tool_id"] == "alpha_expensive")
        .unwrap();
    let denied = rpc(&http,lazy,"research-secret","tools/call",json!({"name":"x402_treazury_tool_call","arguments":{"tool_id":expensive["tool_id"],"arguments":{}}})).await;
    assert_eq!(denied["result"]["isError"], true);
    assert_eq!(state.signed.load(Ordering::SeqCst), 1);
    stop.cancel();
    task.await.unwrap().unwrap();
    vendor_task.abort();
}

#[tokio::test]
async fn cover_compatibility_uses_selected_non_help_routes_and_complete_owner_key() {
    tls::install_trust();
    let cover: toml::Table = toml::from_str(include_str!("fixtures/cover_traffic.toml")).unwrap();
    let cover = serde_json::to_value(cover).unwrap();
    for case in [
        "same",
        "conflict",
        "wallet",
        "origin",
        "transport",
        "timeout",
        "help_only",
        "absolute",
        "selection_first",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ordinary = r#"{"operations":[{"method":"GET","path":"/read"}]}"#;
        std::fs::write(dir.path().join("a.json"), ordinary).unwrap();
        std::fs::write(
            dir.path().join("b.json"),
            if case == "absolute" {
                r#"{"operations":[{"method":"GET","path":"https://other.example.com/read"}]}"#
            } else {
                ordinary
            },
        )
        .unwrap();
        let config: toml::Value = toml::from_str(
            r#"
version=1
[network]
cover_traffic_enabled=true
[wallets.shared]
mode='static'
private_key_env='UNUSED'
[wallets.other]
mode='static'
private_key_env='ALSO_UNUSED'
[sources.a]
spec='a.json'
base_url='https://api.example.com'
[sources.b]
spec='b.json'
base_url='https://api.example.com'
[servers.one]
listen='127.0.0.1:0'
bearer_token_env='UNUSED_TOKEN'
wallet='shared'
sources=['a','b']
"#,
        )
        .unwrap();
        let mut config = serde_json::to_value(config).unwrap();
        config["sources"]["a"]["cover_traffic"] = cover.clone();
        config["sources"]["b"]["cover_traffic"] = cover.clone();
        if case != "same" && case != "absolute" {
            config["sources"]["b"]["cover_traffic"]["concurrency"] = 1.into();
        }
        match case {
            "wallet" => config["sources"]["b"]["wallet"] = "other".into(),
            "origin" => {
                config["sources"]["b"]["base_url"] = "https://other.example.com".into();
                config["sources"]["b"]["cover_traffic"]["url"] =
                    "https://other.example.com/cover".into();
            }
            "transport" => config["sources"]["b"]["allow_http1"] = true.into(),
            "timeout" => config["sources"]["b"]["read_timeout_seconds"] = 13.0.into(),
            "help_only" => {
                config["sources"]["b"]["help_url"] = "https://api.example.com/help".into();
                config["servers"]["one"]["exclude_tools"] = json!(["b_read"]);
            }
            "selection_first" => config["servers"]["one"]["include_tools"] = json!(["missing"]),
            _ => (),
        }
        let path = dir.path().join("deployment.toml");
        std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        // Each CLI process owns its network policy. Catalogs are local and
        // inspection neither loads signing keys nor starts cover requests.
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_x402_treazury"))
                .args(["catalog", "tools", "--config", path.to_str().unwrap()])
                .env_remove("RUST_LOG")
                .env("RUST_BACKTRACE", "0")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        let expected = match case {
            "conflict" => Some("conflicting cover settings for shared wallet/origin"),
            "absolute" => Some("origin"),
            "selection_first" => Some("unknown tool selector missing"),
            _ => None,
        };
        if let Some(expected) = expected {
            assert!(!output.status.success(), "{case} unexpectedly succeeded");
            assert!(error.contains(expected), "{case}: {error}");
        } else {
            assert!(output.status.success(), "{case}: {error}");
            let inventory = String::from_utf8(output.stdout).unwrap();
            assert!(inventory.contains("a_read"), "{case}: {inventory}");
            if case == "help_only" {
                assert!(inventory.contains("b_help"));
                assert!(!inventory.contains("b_read"));
            }
        }
    }
}

#[tokio::test]
async fn static_startup_ignores_unrelated_financial_reports_but_retains_identity_guards() {
    tls::install_trust();
    use x402_treazury::rotation::{
        config::TreasuryConfig,
        store::{Store, status},
    };
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let store = Store::create(&state, &dir.path().join("key"), 1, b"unfunded fixture").unwrap();
    let id = store.id().to_owned();
    drop(store);
    let db = rusqlite::Connection::open(state.join("state.sqlite")).unwrap();
    db.execute(
        "INSERT INTO pools(id,name) VALUES ('managed','independent')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO treasury_sync(singleton,observation) VALUES (1,'malformed')",
        [],
    )
    .unwrap();
    assert!(
        status(
            &state,
            x402_treazury::rotation::store::ExpectedIdentity::Unbound
        )
        .is_err()
    );
    let treasury: TreasuryConfig = toml::from_str(&format!("state_dir={:?}", state)).unwrap();
    assert_eq!(treasury.runtime_id().unwrap(), id);
    for name in ["alpha", "beta"] {
        std::fs::write(
            dir.path().join(format!("{name}.json")),
            spec("https://example.com").to_string(),
        )
        .unwrap();
    }
    let config = configuration() + &format!("\n[treasury]\nstate_dir={state:?}\n");
    let path = write_config(dir.path(), &config);
    let deployment = Deployment::load(&path).await.unwrap();
    let running = deployment.bind(&env()).await.unwrap();
    let address = running.addresses()[0].1;
    let stop = CancellationToken::new();
    let task = tokio::spawn(running.serve(stop.clone()));
    let listed = rpc(
        &reqwest::Client::new(),
        address,
        "beta-secret",
        "tools/list",
        json!({}),
    )
    .await;
    assert!(!listed["result"]["tools"].as_array().unwrap().is_empty());
    stop.cancel();
    task.await.unwrap().unwrap();
    // Neither successful discovery nor identity resolution repairs or discards
    // the malformed financial observation.
    assert!(
        status(
            &state,
            x402_treazury::rotation::store::ExpectedIdentity::Unbound
        )
        .is_err()
    );
    db.execute("UPDATE pools SET name='shared'", []).unwrap();
    let deployment = Deployment::load(&path).await.unwrap();
    let error = deployment.bind(&env()).await.err().unwrap();
    assert!(format!("{error:#}").contains("cannot become static"));
    db.execute("UPDATE pools SET name='independent'", [])
        .unwrap();
    let path = write_config(
        dir.path(),
        &(config.clone() + &format!("id={:?}\n", uuid::Uuid::new_v4().to_string())),
    );
    // Read-only direct-history discovery may reject structural mismatches while
    // loading, before binding reaches the same identity guard.
    let error = async { Deployment::load(&path).await?.bind(&env()).await }
        .await
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("state identity mismatch"));
    let path = write_config(dir.path(), &config);
    for version in [15, 17] {
        db.pragma_update(None, "user_version", version).unwrap();
        assert!(treasury.runtime_id().is_err());
        let error = async { Deployment::load(&path).await?.bind(&env()).await }
            .await
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("unsupported state schema"));
        let persisted: u32 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(persisted, version);
    }
}

#[tokio::test]
async fn endpoint_instruction_placement_preserves_defaults_and_tool_authority() {
    tls::install_trust();
    let (base, state, vendor_task) = vendor("guidance", "/api").await;
    let dir = tempfile::tempdir().unwrap();
    for name in ["alpha", "beta"] {
        std::fs::write(
            dir.path().join(format!("{name}.json")),
            spec(&base).to_string(),
        )
        .unwrap();
    }
    let http = reqwest::Client::new();
    for (on_demand, management) in [(false, false), (true, false), (false, true), (true, true)] {
        for authored in [None, Some(""), Some("Endpoint guidance")] {
            let mut text = configuration()
                .replace("[sources.alpha]", "[sources.alpha]\ninstructions_text='Alpha source guidance'")
                .replace("[sources.beta]", "[sources.beta]\ninstructions_text='Beta source guidance'")
                .replace("[servers.research]", &format!(
                    "[servers.research]\ndiscover_on_demand={on_demand}\nprovider_management_local={management}\nprovider_management_remote={management}\nremote_provider_directories=[\"coinbase\",\"x402-list\"]\nraw_url_calls={management}\ndiscovery_search_tool_instructions_text='Research tool guidance'\nproviders_search_remote_tool_instructions_text='Research directory guidance'"))
                .replace("[servers.beta_only]", "[servers.beta_only]\ndiscovery_search_tool_instructions_text='Other tool guidance'\nproviders_search_remote_tool_instructions_text='Other directory guidance'");
            if let Some(authored) = authored {
                text = text.replace(
                    "[servers.research]",
                    &format!("[servers.research]\ninstructions_text='{authored}'"),
                );
            }
            let path = write_config(dir.path(), &text);
            let deployment = Deployment::load(&path).await.unwrap();
            let inventory = deployment.inventory();
            let expected_tools = &inventory
                .iter()
                .find(|i| i.server == "research")
                .unwrap()
                .management_tools;
            assert_eq!(
                expected_tools.len(),
                if management {
                    8
                } else if on_demand {
                    2
                } else {
                    0
                }
            );
            let running = deployment.bind(&env()).await.unwrap();
            let addresses: BTreeMap<_, _> = running.addresses().into_iter().collect();
            let stop = CancellationToken::new();
            let task = tokio::spawn(running.serve(stop.clone()));
            let initialized = rpc(&http, addresses["research"], "research-secret", "initialize", json!({
                "protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}
            })).await;
            let instructions = initialized["result"]["instructions"].as_str().unwrap();
            assert_eq!(
                instructions.contains("Alpha source guidance"),
                authored.is_none()
            );
            assert_eq!(
                instructions.contains("Beta source guidance"),
                authored.is_none()
            );
            assert_eq!(
                instructions.contains("Endpoint guidance"),
                authored == Some("Endpoint guidance")
            );
            assert!(instructions.contains("Listed prices are estimates and may vary."));
            assert!(!instructions.contains("Research tool guidance"));
            assert!(!instructions.contains("Research directory guidance"));
            let listed = rpc(
                &http,
                addresses["research"],
                "research-secret",
                "tools/list",
                json!({}),
            )
            .await;
            let metadata_instructions =
                listed["result"]["_meta"]["x402_treazury/catalog"]["instructions"]
                    .as_str()
                    .unwrap_or_default();
            assert_eq!(
                metadata_instructions.contains("Alpha source guidance"),
                authored.is_none()
            );
            assert_eq!(
                metadata_instructions.contains("Endpoint guidance"),
                authored == Some("Endpoint guidance")
            );
            for expected in expected_tools {
                let actual = listed["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|t| t["name"] == expected.name.as_ref())
                    .unwrap();
                assert_eq!(*actual, serde_json::to_value(expected).unwrap());
                let description = actual["description"].as_str().unwrap();
                assert_eq!(
                    description.matches("Research tool guidance").count(),
                    usize::from(expected.name == "x402_treazury_tools_search")
                );
                assert_eq!(
                    description.matches("Research directory guidance").count(),
                    usize::from(expected.name == "x402_treazury_providers_search")
                );
            }
            assert!(!listed.to_string().contains("Other tool guidance"));
            let other = rpc(
                &http,
                addresses["beta_only"],
                "beta-secret",
                "tools/list",
                json!({}),
            )
            .await;
            assert!(!other.to_string().contains("Research tool guidance"));
            assert!(!other.to_string().contains("Other tool guidance"));
            assert!(
                other["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|t| !t["name"].as_str().unwrap().starts_with("x402_treazury_"))
            );
            stop.cancel();
            task.await.unwrap().unwrap();
        }
    }
    assert_eq!(state.unsigned.load(Ordering::SeqCst), 0);
    assert_eq!(state.signed.load(Ordering::SeqCst), 0);
    vendor_task.abort();
}
