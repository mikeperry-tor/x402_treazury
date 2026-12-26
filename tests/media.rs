#[path = "support/capacity.rs"]
mod capacity_fixture;
#[path = "media/confidential_errors.rs"]
mod confidential_errors;
#[path = "media/foreground_capacity.rs"]
mod foreground_capacity;
#[path = "support/log_capture.rs"]
mod log_capture;

#[path = "support/tls.rs"]
mod tls;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use x402_treazury::mcp_wire::McpResponse;
use x402_treazury::network;
use x402_treazury::output::{HttpOutput, ImageLimits, ObservedPrice, ResponseMapping, ToolOutput};
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aP8sAAAAASUVORK5CYII=";
fn response(bytes: Vec<u8>, mime: &str, paid: bool) -> HttpOutput {
    HttpOutput {
        observed_price: None,
        advisories: vec![],
        bytes,
        mime_type: Some(mime.into()),
        paid_submission: paid,
        relay_payment_may_have_occurred: false,
    }
}
fn mapping(fields: Value) -> ResponseMapping {
    serde_json::from_value(json!({"images":fields})).unwrap()
}

#[test]
fn observed_pricing_is_a_separate_block_after_images_before_advisories() {
    let mapping: ResponseMapping = serde_json::from_value(json!({
        "images":[{"pointer":"/payload/image","mime_type":"image/png"}],
        "omit":["/payload"]
    }))
    .unwrap();
    let mut response = response(
        serde_json::to_vec(&json!({"payload":{"image":PNG},"id":"retained"})).unwrap(),
        "application/json",
        true,
    );
    let price = ObservedPrice {
        amount: alloy_primitives::U256::from(5_000),
    };
    response.observed_price = Some(price);
    response.advisories.push("existing request advisory".into());
    let output = response
        .render(Some(&mapping), &Default::default())
        .unwrap();
    assert_eq!(output.observed_price, Some(price));
    assert!(output.payment_may_have_occurred);
    let content = serde_json::to_value(output.into_content()).unwrap();
    assert_eq!(content.as_array().unwrap().len(), 5);
    assert!(content[0]["text"].as_str().unwrap().contains("retained"));
    assert!(
        !content[0]["text"]
            .as_str()
            .unwrap()
            .contains("x402_pricing")
    );
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["data"], PNG);
    assert_eq!(content[1]["mimeType"], "image/png");
    assert_eq!(
        serde_json::from_str::<Value>(content[2]["text"].as_str().unwrap()).unwrap(),
        json!({
            "x402_pricing":{"amount":"0.005","currency":"USDC","basis":"observed_offer"}
        })
    );
    assert!(
        content[3]["text"]
            .as_str()
            .unwrap()
            .contains("omitted 1 field")
    );
    assert_eq!(content[4]["text"], "existing request advisory");
}

#[test]
fn observed_pricing_preserves_original_text_and_body_only_consumers() {
    let body = " {\"value\":18}\n";
    for amount in [None, Some(0), Some(1), Some(1_000_000)] {
        let price = amount.map(|amount| ObservedPrice {
            amount: alloy_primitives::U256::from(amount),
        });
        let mut response = response(body.as_bytes().to_vec(), "application/json", false);
        response.observed_price = price;
        let output = response.render(None, &Default::default()).unwrap();
        assert_eq!(output.observed_price, price);
        assert_eq!(output.into_text().unwrap(), body);
        let mut output = ToolOutput::text(body.into());
        output.observed_price = price;
        let content = serde_json::to_value(output.into_content()).unwrap();
        assert_eq!(content[0]["text"], body);
        assert_eq!(
            content.as_array().unwrap().len(),
            if price.is_some() { 2 } else { 1 }
        );
        if let Some(price) = price {
            let block: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
            assert_eq!(block["x402_pricing"]["amount"], price.to_string());
        }
    }
    let mut output = ToolOutput::text(body.into());
    output.observed_price = Some(ObservedPrice {
        amount: alloy_primitives::U256::from(1),
    });
    output.advisories.push("existing advisory".into());
    assert_eq!(
        output.into_text().unwrap(),
        format!("{body}\nexisting advisory")
    );
}
#[test]
fn image_envelopes_preserve_metadata_and_text_remains_unchanged() {
    let fields = mapping(json!([
        {"pointer":"/data/0/b64_json","mime_pointer":"/data/0/media_type"},
        {"pointer":"/escaped~1key/~0image","encoding":"data_uri"}
    ]));
    let doc = json!({"data":[{"b64_json":PNG,"media_type":"image/png"}],"escaped/key":{"~image":format!("data:image/png;base64,{PNG}")},"usage":{"cost":0.05},"truncated":true});
    let result = response(serde_json::to_vec(&doc).unwrap(), "application/json", false)
        .render(Some(&fields), &Default::default())
        .unwrap();
    assert_eq!(result.images.len(), 2);
    assert!(
        result
            .images
            .iter()
            .all(|image| image.data == PNG && image.mime_type == "image/png")
    );
    assert!(!result.text.contains(PNG));
    let metadata: Value = serde_json::from_str(result.text.split_once('\n').unwrap().1).unwrap();
    assert_eq!(metadata["usage"], doc["usage"]);
    assert_eq!(metadata["truncated"], true);
    assert_eq!(metadata["escaped/key"]["~image"]["treazury_attachment"], 2);
    for mime in [
        "text/plain",
        "application/json",
        "application/problem+json",
        "application/xml",
        "application/atom+xml",
        "",
    ] {
        assert_eq!(
            response(b"{\"hello\":1}".to_vec(), mime, false)
                .render(None, &Default::default())
                .unwrap()
                .into_text()
                .unwrap(),
            "{\"hello\":1}"
        );
    }
    let raw = response(STANDARD.decode(PNG).unwrap(), "image/png", false)
        .render(Some(&fields), &Default::default())
        .unwrap();
    assert_eq!(raw.images[0].data, PNG); // Binary alternative bypasses JSON mapping.
}
#[test]
fn images_are_extracted_before_projection_removes_their_envelope() {
    let mapping: ResponseMapping = serde_json::from_value(json!({
        "images":[{"pointer":"/payload/image","mime_type":"image/png"}],
        "omit":["/payload"]
    }))
    .unwrap();
    let output = response(
        serde_json::to_vec(&json!({
            "payload":{"image":PNG,"private_metadata":"omitted with envelope"},
            "usage":{"cost":0.05},
            "id":"retained"
        }))
        .unwrap(),
        "application/json",
        false,
    )
    .render(Some(&mapping), &Default::default())
    .unwrap();
    assert_eq!(output.images.len(), 1);
    assert_eq!(output.images[0].data, PNG);
    assert_eq!(output.images[0].mime_type, "image/png");
    let (_, metadata) = output.text.split_once('\n').unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(metadata).unwrap(),
        json!({"usage":{"cost":0.05},"id":"retained"})
    );
    assert_eq!(output.advisories.len(), 1);
    assert!(output.advisories[0].contains("omitted 1 field"));
    assert!(output.advisories[0].contains("/payload"));
}

#[test]
fn malformed_and_unsupported_media_fail_without_leaking_payloads() {
    let fields = mapping(json!([{"pointer":"/image","mime_type":"image/png"}]));
    for body in [
        json!({}),
        json!({"image":null}),
        json!({"image":"private-not-base64"}),
        json!({"image":STANDARD.encode(b"not png")}),
    ] {
        let err = response(serde_json::to_vec(&body).unwrap(), "application/json", true)
            .render(Some(&fields), &Default::default())
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("payment may already have settled"));
        assert!(!message.contains("private-not-base64"));
    }
    for (bytes, mime) in [
        (vec![255], "text/plain"),
        (b"%PDF-1".to_vec(), "application/pdf"),
        (STANDARD.decode(PNG).unwrap(), "image/jpeg"),
    ] {
        assert!(
            response(bytes, mime, false)
                .render(None, &Default::default())
                .is_err()
        );
    }
    for fields in [
        json!([]),
        json!([{"pointer":"","mime_type":"image/png"}]),
        json!([{"pointer":"/x~bad","mime_type":"image/png"}]),
        json!([{"pointer":"/x"}]),
        json!([{"pointer":"/x","mime_type":"image/png","mime_pointer":"/m"}]),
        json!([{"pointer":"/x","mime_type":"image/png"},{"pointer":"/x/y","mime_type":"image/png"}]),
    ] {
        assert!(mapping(fields).validate(&Default::default()).is_err());
    }
    let data_uri =
        mapping(json!([{"pointer":"/image","encoding":"data_uri","mime_type":"image/jpeg"}]));
    assert!(
        response(
            serde_json::to_vec(&json!({"image":format!("data:image/png;base64,{PNG}")})).unwrap(),
            "application/json",
            false
        )
        .render(Some(&data_uri), &Default::default())
        .is_err()
    );
}

#[derive(Clone)]
struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
#[test]
fn image_limits_reject_whole_results_and_log_each_cutoff() {
    if log_capture::run_in_child("image_limits_reject_whole_results_and_log_each_cutoff") {
        return;
    }
    let capture = Capture(Default::default());
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let bytes = STANDARD.decode(PNG).unwrap();
    let fields = mapping(
        json!([{"pointer":"/a","mime_type":"image/png"},{"pointer":"/b","mime_type":"image/png"}]),
    );
    let doc = serde_json::to_vec(&json!({"a":PNG,"b":PNG})).unwrap();
    for (limits, setting) in [
        (
            ImageLimits {
                max_image_bytes: bytes.len() - 1,
                ..Default::default()
            },
            "image_limits.max_image_bytes",
        ),
        (
            ImageLimits {
                max_total_bytes: bytes.len() * 2 - 1,
                ..Default::default()
            },
            "image_limits.max_total_bytes",
        ),
        (
            ImageLimits {
                max_images: 1,
                ..Default::default()
            },
            "image_limits.max_images",
        ),
    ] {
        let error = response(doc.clone(), "application/json", true)
            .render(Some(&fields), &limits)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(setting));
        assert!(message.contains("no partial content"));
        assert!(
            String::from_utf8(capture.0.lock().unwrap().clone())
                .unwrap()
                .contains(setting)
        );
    }
    let exact = ImageLimits {
        max_image_bytes: bytes.len(),
        max_total_bytes: bytes.len() * 2,
        max_images: 2,
    };
    assert_eq!(
        response(doc, "application/json", false)
            .render(Some(&fields), &exact)
            .unwrap()
            .images
            .len(),
        2
    );
}

async fn serve_provider(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    tls::install_trust();
    let (address, task) = tls::serve(app).await;
    (format!("https://{address}"), task)
}
async fn serve(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    (
        url,
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() }),
    )
}
#[tokio::test]
async fn authenticated_mcp_returns_real_image_blocks_and_never_retries_conversion_errors() {
    tls::install_trust();
    use axum::{Router, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use x402_treazury::{
        catalog::{Config, build_tools},
        payment::{PaidClient, Payer, SpendPolicy},
        server::{Server, http_app},
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let (vendor, vendor_task) = serve_provider(
        Router::new()
            .route(
                "/raw",
                get(|| async {
                    (
                        [("content-type", "image/png; ignored=parameter")],
                        STANDARD.decode(PNG).unwrap(),
                    )
                }),
            )
            .route(
                "/json",
                get(|| async { axum::Json(json!({"image":PNG,"model":"fixture"})) }),
            )
            .route(
                "/bad",
                get(move || {
                    let c = count.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        ([("content-type", "image/png")], "not an image")
                    }
                }),
            ),
    )
    .await;
    let cfg = Config {
        response_mappings: std::collections::BTreeMap::from([(
            "GET /json".into(),
            mapping(json!([{"pointer":"/image","mime_type":"image/png"}])),
        )]),
        ..Default::default()
    };
    let tools = build_tools(
        &cfg,
        &json!({"paths":{"/raw":{"get":{}},"/json":{"get":{}},"/bad":{"get":{}}}}),
        "media",
    )
    .unwrap();
    let client = PaidClient::new(
        Payer::new(&format!("{:064x}", 1), SpendPolicy::dollars("1").unwrap()).unwrap(),
    );
    let server = Server::new(tools, client, vendor, None);
    let (base, task) = serve(http_app(server, "fixture".into()).unwrap()).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    for name in ["media_raw", "media_json", "media_bad", "media_unknown"] {
        let result:Value=http.post(format!("{base}/mcp")).bearer_auth("fixture").header("accept","application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":{}}}))
            .send().await.unwrap().mcp_json().await.unwrap();
        if name == "media_bad" || name == "media_unknown" {
            assert_eq!(result["result"]["isError"], true);
            if name == "media_bad" {
                assert_eq!(
                    result["result"]["content"][0]["text"],
                    "Provider API HTTP 200 OK: response unavailable."
                );
            }
            continue;
        }
        assert_eq!(result["result"]["content"][1]["type"], "image");
        assert_eq!(result["result"]["content"][1]["data"], PNG);
        assert_eq!(result["result"]["content"][1]["mimeType"], "image/png");
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        assert!(result["result"].get("structuredContent").is_none());
        if name == "media_json" {
            let (guidance, metadata) = text.split_once('\n').unwrap();
            assert_eq!(
                guidance,
                "Image payloads extracted into numbered MCP image attachments; metadata follows:"
            );
            let metadata: Value = serde_json::from_str(metadata).unwrap();
            assert_eq!(metadata["model"], "fixture");
            assert_eq!(metadata["image"]["treazury_attachment"], 1);
            assert_eq!(metadata["image"]["mime_type"], "image/png");
        } else {
            assert!(text.starts_with("Inline image attachment 1: image/png,"));
            assert!(text.ends_with(" bytes."));
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    task.abort();
    vendor_task.abort();
}

#[tokio::test]
async fn json_projection_reaches_direct_and_discovered_mcp_calls_without_changing_raw_calls() {
    tls::install_trust();
    use axum::{Router, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use x402_treazury::{
        catalog::{Config, RoutedRequest, build_tools},
        payment::PaidClient,
        server::{Server, http_app},
    };
    let original = json!({
        "results":[
            {"id":"A","title":"First","figures":[{"thumbnail":"large figure inventory"}]},
            {"id":"B","title":"Second","figures":[]},
            {"id":"C","title":"Third"}
        ],
        "pagination":{"next":"page-2"},
        "total":3
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let body = original.clone();
    let (vendor, vendor_task) = serve_provider(Router::new().route(
        "/search",
        get(move || {
            count.fetch_add(1, Ordering::SeqCst);
            let body = body.clone();
            async move { axum::Json(body) }
        }),
    ))
    .await;
    let cfg = Config {
        response_mappings: std::collections::BTreeMap::from([(
            "GET /search".into(),
            serde_json::from_value(json!({"omit":["/results/*/figures"]})).unwrap(),
        )]),
        ..Default::default()
    };
    let tools = build_tools(&cfg, &json!({"paths":{"/search":{"get":{}}}}), "fixture").unwrap();
    let server = Server::new(tools, PaidClient::unsigned(), vendor.clone(), None);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    for discovered in [false, true] {
        let mut server = server.clone();
        server.discover_on_demand = discovered;
        let (base, task) = serve(http_app(server, "fixture".into()).unwrap()).await;
        let params = if discovered {
            json!({"name":"x402_treazury_tool_call","arguments":{"tool_id":"fixture_search","arguments":{}}})
        } else {
            json!({"name":"fixture_search","arguments":{}})
        };
        let result: Value = http
            .post(format!("{base}/mcp"))
            .bearer_auth("fixture")
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":params}))
            .send()
            .await
            .unwrap()
            .mcp_json()
            .await
            .unwrap();
        assert_ne!(result["result"]["isError"], true, "{result}");
        let content = result["result"]["content"].as_array().unwrap();
        let projected: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        let mut expected = original.clone();
        for record in expected["results"].as_array_mut().unwrap() {
            record.as_object_mut().unwrap().remove("figures");
        }
        assert_eq!(projected, expected);
        assert!(result["result"].get("structuredContent").is_none());
        assert_eq!(content.len(), 2, "{result}");
        let notice = content[1]["text"].as_str().unwrap();
        assert!(notice.contains("omitt"), "{notice}");
        assert!(notice.contains("/results/*/figures"), "{notice}");
        task.abort();
    }
    let raw = PaidClient::unsigned()
        .execute_response(RoutedRequest {
            json_media_type: None,
            headers: Default::default(),
            method: "GET".into(),
            url: format!("{vendor}/search"),
            query: Default::default(),
            body: None,
        })
        .await
        .unwrap()
        .render(None, &Default::default())
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&raw.text).unwrap(), original);
    assert!(raw.advisories.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    vendor_task.abort();
}

#[test]
fn projection_notice_preserves_transport_advisories_and_payment_evidence() {
    let mapping: ResponseMapping =
        serde_json::from_value(json!({"omit":["/results/*/figures"]})).unwrap();
    let mut input = response(
        serde_json::to_vec(&json!({"results":[{"id":"A","figures":[]}]})).unwrap(),
        "application/json",
        false,
    );
    input
        .advisories
        .push("Relay payment may have occurred.".into());
    input.relay_payment_may_have_occurred = true;
    let output = input.render(Some(&mapping), &Default::default()).unwrap();
    assert!(output.payment_may_have_occurred);
    assert_eq!(output.advisories.len(), 2);
    assert!(
        output
            .advisories
            .iter()
            .any(|notice| notice == "Relay payment may have occurred.")
    );
    assert!(
        output
            .advisories
            .iter()
            .any(|notice| notice.contains("/results/*/figures"))
    );
    assert_eq!(
        serde_json::from_str::<Value>(&output.text).unwrap(),
        json!({"results":[{"id":"A"}]})
    );
}

#[tokio::test]
async fn paid_output_decode_failures_are_explicit_and_never_replay() {
    tls::install_trust();
    use axum::{
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::get,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use x402_treazury::{
        catalog::RoutedRequest,
        payment::{PaidClient, Payer, SpendPolicy, USDC},
    };
    for (mime, body, mapping) in [
        ("image/png", "bad image after settlement", None),
        (
            "application/json",
            "private malformed JSON after settlement",
            Some(serde_json::from_value(json!({"omit":["/results/*/figures"]})).unwrap()),
        ),
    ] {
        let signed = Arc::new(AtomicUsize::new(0));
        let unsigned = Arc::new(AtomicUsize::new(0));
        let (s, u) = (signed.clone(), unsigned.clone());
        let (base,task)=serve_provider(axum::Router::new().route("/image",get(move|headers:HeaderMap| {
        let(s,u)=(s.clone(),u.clone());async move {
            if headers.contains_key("payment-signature") {
                s.fetch_add(1,Ordering::SeqCst);
                return ([("content-type",mime)],body).into_response();
            }
            u.fetch_add(1,Ordering::SeqCst);
            let challenge=json!({"x402Version":2,"resource":{"url":"https://vendor.example/image","mimeType":mime},"accepts":[{"scheme":"exact","network":"eip155:8453","asset":USDC,"amount":"1000","payTo":"0x0000000000000000000000000000000000000003","maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}}]});
            (StatusCode::PAYMENT_REQUIRED,[("payment-required",STANDARD.encode(serde_json::to_vec(&challenge).unwrap()))]).into_response()
        }
    }))).await;
        let client = PaidClient::new(
            Payer::new(&format!("{:064x}", 1), SpendPolicy::dollars("1").unwrap()).unwrap(),
        );
        let output = client
            .execute_response(RoutedRequest {
                json_media_type: None,
                headers: Default::default(),
                method: "GET".into(),
                url: format!("{base}/image"),
                query: Default::default(),
                body: None,
            })
            .await
            .unwrap();
        let error = output
            .render(mapping.as_ref(), &Default::default())
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("payment may already have settled"));
        assert!(message.contains("do not automatically repeat"));
        assert!(!message.contains("private malformed JSON"));
        assert_eq!(signed.load(Ordering::SeqCst), 1);
        assert_eq!(unsigned.load(Ordering::SeqCst), 1);
        task.abort();
    }
}

#[tokio::test]
async fn toml_response_mappings_compose_and_invalid_unused_mappings_fail() {
    tls::install_trust();
    use x402_treazury::config;
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("provider.toml");
    std::fs::write(
        &provider,
        r#"
spec="spec.json"
[image_limits]
max_image_bytes=512
max_total_bytes=1024
max_images=2
[response_mappings."POST /images"]
images=[{pointer="/data/0/image",mime_type="image/png"}]
[response_mappings."GET /search"]
omit=["/results/*/figures"]
"#,
    )
    .unwrap();
    let file = dir.path().join("source.toml");
    let resolved = config::resolve(toml::from_str("extends='provider.toml'").unwrap(), &file)
        .await
        .unwrap();
    assert_eq!(resolved.settings.image_limits.max_image_bytes, 512);
    assert!(
        resolved
            .settings
            .response_mappings
            .contains_key("POST /images")
    );
    assert_eq!(
        resolved.settings.response_mappings["GET /search"].omit,
        ["/results/*/figures"]
    );
    assert!(resolved.origins["response_mappings"].ends_with("provider.toml"));
    let cleared = config::resolve(
        toml::from_str("extends='provider.toml'\nresponse_mappings={}").unwrap(),
        &file,
    )
    .await
    .unwrap();
    assert!(cleared.settings.response_mappings.is_empty());
    for invalid in [
        "spec='x'\n[response_mappings.'GET /unused']\nomit=['results/*/figures']",
        "spec='x'\n[response_mappings.'GET /unused']\nomit=['/results/~bad']",
        "spec='x'\n[image_limits]\nmax_images=0",
        "spec='x'\n[response_mappings.'GET /unused']\nimages=[{pointer='/x',mime_type='image/svg+xml'}]",
        "spec='x'\n[response_mappings.'bad']\nimages=[{pointer='/x',mime_type='image/png'}]",
    ] {
        assert!(
            config::resolve(toml::from_str(invalid).unwrap(), &file)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn reviewed_provider_envelopes_render_without_guessing_fields() {
    tls::install_trust();
    let cfg = x402_treazury::config::load(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("providers/agent402.toml"),
    )
    .await
    .unwrap()
    .settings;
    for (operation, mapping) in &cfg.response_mappings {
        let body = if operation.ends_with("image-crop") {
            json!({"dataUri":format!("data:image/png;base64,{PNG}"),"width":1,"height":1})
        } else if operation.contains("/v1/images/") {
            json!({"data":[{"b64_json":PNG,"media_type":"image/png"}],"usage":{"prompt_tokens":14}})
        } else {
            json!({"image":PNG,"model":"fixture","revised_prompt":"retained"})
        };
        let output = response(
            serde_json::to_vec(&body).unwrap(),
            "application/json",
            false,
        )
        .render(Some(mapping), &cfg.image_limits)
        .unwrap();
        assert_eq!(output.images.len(), 1, "{operation}");
        assert_eq!(output.images[0].data, PNG, "{operation}");
        assert!(!output.text.contains(PNG), "{operation}");
    }
    assert_eq!(cfg.response_mappings.len(), 7);
    // Format identification only: Treazury does not decode raster pixels.
    for (mime, bytes) in [
        ("image/jpeg", b"\xff\xd8\xff\xe0".as_slice()),
        ("image/webp", b"RIFF\0\0\0\0WEBP".as_slice()),
    ] {
        let output = response(bytes.to_vec(), mime, false)
            .render(None, &Default::default())
            .unwrap();
        assert_eq!(output.images[0].mime_type, mime);
        assert_eq!(STANDARD.decode(&output.images[0].data).unwrap(), bytes);
    }
}

#[test]
fn text_only_conversion_keeps_target_and_relay_fee_evidence_after_image_rendering() {
    for (target_paid, relay_possible) in [(false, false), (true, false), (false, true)] {
        let mut input = response(STANDARD.decode(PNG).unwrap(), "image/png", target_paid);
        input.relay_payment_may_have_occurred = relay_possible;
        assert_eq!(input.paid_submission, target_paid);
        let output = input.render(None, &Default::default()).unwrap();
        assert_eq!(
            output.payment_may_have_occurred,
            target_paid || relay_possible
        );
        let error = output.into_text().unwrap_err();
        assert_eq!(
            format!("{error:#}").contains("do not automatically repeat"),
            target_paid || relay_possible
        );
    }
}
