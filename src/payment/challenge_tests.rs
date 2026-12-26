use super::*;
use axum::{
    Json, Router,
    extract::Path,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
};
use serde_json::json;
use std::sync::Mutex;

fn legacy() -> Value {
    json!({
        "x402Version":1,
        "accepts":[{
            "scheme":"exact","network":"base","asset":USDC,"maxAmountRequired":"10000",
            "resource":"https://localhost/patents","description":"Patent lookup",
            "mimeType":"application/json","payTo":"0x0000000000000000000000000000000000000003",
            "maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}
        }]
    })
}

#[tokio::test]
async fn provider_x402_version_selects_one_static_signing_protocol() {
    let signed = Arc::new(Mutex::new(Vec::new()));
    let seen = signed.clone();
    let app = Router::new().route(
        "/{kind}",
        get(move |Path(kind): Path<String>, headers: HeaderMap| {
            let seen = seen.clone();
            async move {
                assert!(
                    !(headers.contains_key("x-payment")
                        && headers.contains_key("payment-signature"))
                );
                for (header, version) in [("x-payment", 1), ("payment-signature", 2)] {
                    if let Some(signature) = headers.get(header) {
                        let payload: Value = serde_json::from_slice(
                            &STANDARD.decode(signature.as_bytes()).unwrap(),
                        ).unwrap();
                        assert_eq!(payload["x402Version"], version);
                        let auth = &payload["payload"]["authorization"];
                        assert_eq!(auth["value"], "10000");
                        assert_eq!(auth["to"], "0x0000000000000000000000000000000000000003");
                        crate::test_signatures::recover_exact(&payload);
                        seen.lock().unwrap().push((kind, version));
                        return "paid".into_response();
                    }
                }
                let body = legacy();
                let mut header = body.clone();
                match kind.as_str() {
                    "duplicate" => {
                        let mut headers = HeaderMap::new();
                        for _ in 0..2 {
                            headers.append("payment-required", STANDARD.encode(header.to_string()).parse().unwrap());
                        }
                        return (StatusCode::PAYMENT_REQUIRED, headers, Json(body)).into_response();
                    }
                    "payee-twice" => {
                        let raw = body.to_string().replace(
                            r#""payTo":"#,
                            r#""payTo":"0x0000000000000000000000000000000000000004","pay\u0054o":"#,
                        );
                        return (StatusCode::PAYMENT_REQUIRED,
                            [("payment-required", STANDARD.encode(raw))], Json(body)).into_response();
                    }
                    "amount-twice" => {
                        let raw = body.to_string().replace(
                            r#""maxAmountRequired":"10000""#,
                            r#""maxAmountRequired":"99999","maxAmountRequired":"10000""#,
                        );
                        return (StatusCode::PAYMENT_REQUIRED, raw).into_response();
                    }
                    "v2-only" => {
                        header["x402Version"] = json!(2);
                        return (StatusCode::PAYMENT_REQUIRED, [("payment-required", STANDARD.encode(header.to_string()))], "seller wrapper").into_response();
                    }
                    "v1-header" => return (
                        StatusCode::PAYMENT_REQUIRED,
                        [("payment-required", STANDARD.encode(header.to_string()))],
                        "seller wrapper",
                    ).into_response(),
                    "conflict" => header["accepts"][0]["maxAmountRequired"] = json!("20000"),
                    "deep" | "surrogate" => {
                        header["accepts"][0]["maxAmountRequired"] = json!("20000");
                        let prefix = if kind == "deep" {
                            format!(r#"{{"annotation":{}0{},"#, "[".repeat(128),"]".repeat(128))
                        } else {
                            r#"{"\ud800":0,"#.to_owned()
                        };
                        let raw = body.to_string().replacen('{', &prefix, 1);
                        return (StatusCode::PAYMENT_REQUIRED, [("payment-required", STANDARD.encode(header.to_string()))],raw).into_response();
                    }
                    "rounded" => {
                        let annotated = |n: &str| body.to_string().replace(r#""scheme":"#, &format!(r#""n":{n},"scheme":"#));
                        return (StatusCode::PAYMENT_REQUIRED, [("payment-required", STANDARD.encode(annotated("18446744073709551616")))],annotated("18446744073709551617")).into_response();
                    }
                    "wide-body" | "wide-header" => {
                        let plain = body.to_string();
                        header["accepts"][0]["maxAmountRequired"] = json!("20000");
                        let wide = header.to_string().replacen('{', r#"{"annotation":1e400,"#, 1);
                        let (header, body) = if kind == "wide-header" { (wide, plain) } else { (plain, wide) };
                        return (StatusCode::PAYMENT_REQUIRED,
                            [("payment-required", STANDARD.encode(header))], body).into_response();
                    }
                    "malformed-v2" => {
                        header["x402Version"] = json!(2);
                        header["resource"] = json!("not an object");
                    }
                    "invalid-header" => return (StatusCode::PAYMENT_REQUIRED,
                        [("payment-required", "!")], Json(body)).into_response(),
                    "valid-v2" | "ambiguous-amount" => header = json!({
                        "x402Version":2,"resource":{"url":"https://localhost/valid-v2"},
                        "accepts":[{"scheme":"exact","network":"eip155:8453","asset":USDC,
                            "amount":"10000","payTo":"0x0000000000000000000000000000000000000003",
                            "maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}}]
                    }),
                    _ => header["x402Version"] = json!(2),
                }
                if kind == "ambiguous-amount" {
                    header["accepts"][0]["amount"] = json!({"$serde_json::private::RawValue":r#""10000""#});
                }
                (
                    StatusCode::PAYMENT_REQUIRED,
                    [("payment-required", STANDARD.encode(header.to_string()))],
                    Json(body),
                ).into_response()
            }
        }),
    );
    let (address, task) = crate::test_tls::serve(app).await;
    for (version, kind, cap, accepted) in [
        (None, "ambiguous-amount", "0.01", false),
        (None, "invalid-header", "0.01", false),
        (Some(X402Version::V1), "invalid-header", "0.01", false),
        (None, "duplicate", "0.01", false),
        (None, "amount-twice", "0.01", false),
        (None, "payee-twice", "0.01", false),
        (Some(X402Version::V1), "payee-twice", "0.01", false),
        (Some(X402Version::V1), "amount-twice", "0.01", false),
        (None, "hybrid", "0.01", false),
        (Some(X402Version::V1), "hybrid", "0.01", true),
        (Some(X402Version::V1), "hybrid", "0.009999", false),
        (Some(X402Version::V1), "v1-header", "0.01", true),
        (None, "conflict", "0.02", false),
        (Some(X402Version::V1), "conflict", "0.02", false),
        (None, "surrogate", "0.02", false),
        (None, "deep", "0.02", false),
        (None, "rounded", "0.02", false),
        (None, "wide-body", "0.02", false),
        (None, "wide-header", "0.02", false),
        (Some(X402Version::V1), "wide-body", "0.02", false),
        (Some(X402Version::V1), "wide-header", "0.02", false),
        (Some(X402Version::V1), "duplicate", "0.01", false),
        (Some(X402Version::V1), "v2-only", "0.01", false),
        (None, "malformed-v2", "0.01", false),
        (Some(X402Version::V2), "malformed-v2", "0.01", false),
        (Some(X402Version::V2), "v1-header", "0.01", false),
        (Some(X402Version::V1), "valid-v2", "0.01", true),
        (Some(X402Version::V2), "valid-v2", "0.01", true),
    ] {
        let payer = Payer::new(&format!("{:064x}", 1), SpendPolicy::dollars(cap).unwrap()).unwrap();
        let result = PaidClient::new(payer)
            .with_x402_version(version)
            .execute(RoutedRequest {
                method: "GET".into(),
                url: format!("https://{address}/{kind}"),
                json_media_type: None,
                headers: Default::default(),
                query: Default::default(),
                body: None,
            })
            .await;
        assert_eq!(
            result.is_ok(),
            accepted,
            "{version:?} {kind} {cap}: {result:?}"
        );
        let expected = match kind {
            "conflict" => PinError::ConflictingV1Offers,
            "duplicate" => PinError::DuplicateHeaders,
            "invalid-header" => PinError::InvalidHeader,
            "surrogate" | "deep" | "rounded" | "amount-twice" | "payee-twice"
            | "ambiguous-amount" | "wide-body" | "wide-header" => PinError::AmbiguousJson,
            "v2-only" => PinError::Missing(X402Version::V1),
            "v1-header" if version == Some(X402Version::V2) => PinError::Missing(X402Version::V2),
            _ => continue,
        };
        let error = result.unwrap_err();
        assert_eq!(error.downcast_ref::<PinError>(), Some(&expected));
        assert!(
            api_error_summary(&error)
                .unwrap()
                .contains(expected.reason())
        );
        let relay = crate::discovery_relay::RelayFailure::from_error(&error);
        assert_eq!(relay.kind(), expected.code());
        assert_eq!(relay.status(), Some(402));
        assert_eq!(relay.explanation(), expected.reason());
    }
    assert_eq!(
        *signed.lock().unwrap(),
        [
            ("hybrid".into(), 1),
            ("v1-header".into(), 1),
            ("valid-v2".into(), 1),
            ("valid-v2".into(), 2)
        ]
    );
    task.abort();
}

#[test]
fn receipt_replay_requires_valid_metadata_and_unambiguous_failure() {
    let retry = |metadata: &str| {
        let receipt = format!(
            r#"{{"success":false,"errorReason":"insufficient_funds","transaction":"","network":"eip155:8453","metadata":{metadata}}}"#
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "payment-response",
            STANDARD.encode(receipt).parse().unwrap(),
        );
        super::insufficient_funds(&headers)
    };
    assert!(retry("1e400"));
    assert!(!retry(r#""\ud800""#));
    assert!(!retry(r#"{"x":0,"x":1}"#));
}

#[tokio::test]
async fn missing_challenges_only_name_configured_pins() {
    for pin in [None, Some(X402Version::V1), Some(X402Version::V2)] {
        let response = axum::http::Response::builder()
            .status(402)
            .body("seller wrapper")
            .unwrap()
            .into();
        let error = bound_challenge(response, 4096, pin).await.unwrap_err();
        if let Some(version) = pin {
            assert_eq!(
                error.downcast_ref::<PinError>(),
                Some(&PinError::Missing(version))
            );
        } else {
            assert!(matches!(
                error.downcast_ref::<crate::rotation::error::AdmissionError>(),
                Some(crate::rotation::error::AdmissionError::UnsupportedPayment(
                    _
                ))
            ));
        }
    }
}

#[tokio::test]
async fn null_and_non_object_extensions_behave_uniformly_across_payer_modes() {
    use super::{PayerCapabilities, SpendPolicy};
    use alloy_primitives::U256;

    let policy = SpendPolicy {
        max_atomic: Some(U256::from(10_000_000u64)),
    };
    let make_challenge = |scheme: &str, extensions: &str| {
        let extra = if scheme == "upto" {
            r#"{"assetTransferMethod":"permit2","facilitatorAddress":"0x2222222222222222222222222222222222222222"}"#
        } else {
            r#"{"name":"USD Coin","version":"2"}"#
        };
        let body = format!(
            r#"{{"x402Version":2,"resource":{{"url":"https://api.example.com/tool","description":"demo","mimeType":"application/json"}},"accepts":[{{"scheme":"{scheme}","network":"eip155:8453","amount":"100","asset":"0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913","payTo":"0x1111111111111111111111111111111111111111","maxTimeoutSeconds":60,"extra":{extra}}}],"extensions":{extensions}}}"#
        );
        axum::http::Response::builder()
            .status(402)
            .header("payment-required", STANDARD.encode(body))
            .body("")
            .unwrap()
            .into()
    };

    for (scheme, caps) in [
        ("exact", PayerCapabilities::Static),
        ("exact", PayerCapabilities::Managed),
        ("upto", PayerCapabilities::Static),
    ] {
        let parsed = bound_challenge(make_challenge(scheme, "null"), 8192, Some(X402Version::V2))
            .await
            .unwrap();
        let (_, _, omitted) = parsed.prepare(&policy, caps).unwrap();
        assert!(
            !omitted,
            "null extensions must be treated as absent for {scheme}"
        );

        for bad in ["[]", "123", "\"bad\"", "true"] {
            let parsed = bound_challenge(make_challenge(scheme, bad), 8192, Some(X402Version::V2))
                .await
                .unwrap();
            let err = parsed
                .prepare(&policy, caps)
                .err()
                .expect("non-object extensions must fail");
            assert!(
                matches!(
                    err.downcast_ref::<crate::rotation::error::AdmissionError>(),
                    Some(crate::rotation::error::AdmissionError::UnsupportedPayment(
                        _
                    ))
                ),
                "non-object extensions {bad} must fail for {scheme}: {err:#}"
            );
        }

        let strict_policy = SpendPolicy::dollars("0.00001").unwrap();
        let parsed = bound_challenge(
            make_challenge(scheme, "\"bad\""),
            8192,
            Some(X402Version::V2),
        )
        .await
        .unwrap();
        let err = parsed
            .prepare(&strict_policy, caps)
            .err()
            .expect("malformed extensions must fail before price limit");
        assert!(
            matches!(
                err.downcast_ref::<crate::rotation::error::AdmissionError>(),
                Some(crate::rotation::error::AdmissionError::UnsupportedPayment(
                    _
                ))
            ),
            "malformed extensions precedence must match for {scheme}: {err:#}"
        );
    }
}
