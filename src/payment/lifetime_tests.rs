use super::*;
use crate::payment::{Payer, SpendPolicy, USDC};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
fn offer(version: u8, scheme: &str, timeout: u64) -> Value {
    let mut offer = serde_json::json!({"scheme":scheme,"network":"eip155:8453", "asset":USDC,
        "amount":"1","payTo":format!("0x{:040x}", 1),"maxTimeoutSeconds":timeout,
        "extra":{"name":"USD Coin","version":"2", "facilitatorAddress":format!("0x{:040x}", 2)},
        "unknown":{"nested":["original",42]}});
    if version == 1 {
        offer["network"] = "base".into();
        offer["maxAmountRequired"] = offer["amount"].take();
        offer["resource"] = "https://example.com/pay".into();
        offer["description"] = "test".into();
        offer["mimeType"] = "application/json".into();
    }
    offer
}
fn challenge(version: u8, offers: Vec<Value>) -> Value {
    serde_json::json!({"x402Version":version,"resource":{"url":"https://example.com/pay"},"accepts":offers})
}
fn response(version: u8, challenge: &Value) -> reqwest::Response {
    let mut builder = axum::http::Response::builder().status(402);
    if version == 2 {
        builder = builder.header("payment-required", STANDARD.encode(challenge.to_string()));
    }
    reqwest::Response::from(builder.body(challenge.to_string()).unwrap())
}
fn assert_expiry(payload: &Value, scheme: &str, start: u64, timeout: u64) {
    let expiry = if scheme == "upto" {
        &payload["payload"]["permit2Authorization"]["deadline"]
    } else {
        &payload["payload"]["authorization"]["validBefore"]
    };
    let expiry: u64 = expiry.as_str().unwrap().parse().unwrap();
    let timeout = timeout.min(MAX_AUTHORITY_SECONDS);
    assert!(expiry >= start + timeout);
    assert!(expiry <= now() + timeout);
}

#[tokio::test]
async fn static_payer_bounds_all_registered_schemes_and_preserves_original_offer() {
    let key = format!("0x{}", "5b".repeat(32));
    let payer = Payer::new(&key, SpendPolicy { max_atomic: None }).unwrap();
    for (version, scheme) in [(1, "exact"), (2, "exact"), (2, "upto")] {
        for timeout in [30, 3600, u64::MAX] {
            let original = offer(version, scheme, timeout);
            let challenge = challenge(version, vec![original.clone()]);
            let start = now();
            let headers = payer
                .make_payment_headers(response(version, &challenge))
                .await
                .unwrap();
            let header = if version == 1 {
                "x-payment"
            } else {
                "payment-signature"
            };
            let payload: Value =
                serde_json::from_slice(&STANDARD.decode(headers[header].as_bytes()).unwrap())
                    .unwrap();
            assert_expiry(&payload, scheme, start, timeout);
            if scheme == "exact" {
                assert_eq!(
                    crate::test_signatures::recover_exact(&payload).to_string(),
                    payer.address
                );
            }
            assert_eq!(payload["x402Version"], version);
            if version == 2 {
                assert_eq!(payload["accepted"], original);
            }
        }
        assert!(
            payer
                .make_payment_headers(response(
                    version,
                    &challenge(version, vec![offer(version, scheme, 0)])
                ))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn static_exact_skips_invalid_usdc_domains_before_signing() {
    let payer = Payer::new(&format!("{:064x}", 91), SpendPolicy { max_atomic: None }).unwrap();
    for version in [1, 2] {
        let valid = offer(version, "exact", 60);
        let mut invalid = Vec::new();
        for (field, value) in [("name", "USDC Coin"), ("version", "1")] {
            let mut wrong = valid.clone();
            wrong["extra"][field] = value.into();
            if version == 1 {
                wrong["extra"]["assetTransferMethod"] = "permit2".into();
            }
            invalid.push(wrong);
        }
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove("extra");
        invalid.push(missing);
        let headers =
            |offers| payer.make_payment_headers(response(version, &challenge(version, offers)));
        assert!(headers(invalid.clone()).await.is_err());
        invalid.push(valid);
        let signed = headers(invalid).await.unwrap();
        let key = if version == 1 {
            "x-payment"
        } else {
            "payment-signature"
        };
        let payload: Value =
            serde_json::from_slice(&STANDARD.decode(signed[key].as_bytes()).unwrap()).unwrap();
        assert_eq!(
            crate::test_signatures::recover_exact(&payload).to_string(),
            payer.address
        );
    }
}

#[tokio::test]
async fn static_offer_keeps_opaque_numbers_exactly() {
    let payer = Payer::new(&format!("{:064x}", 91), SpendPolicy { max_atomic: None }).unwrap();
    let mut raw = offer(2, "exact", 3600);
    raw["extra"]["annotation"] = raw["unknown"]["nested"].clone();
    raw["outputSchema"] = raw["unknown"].clone();
    let original = raw.to_string().replace(
        "[\"original\",42]",
        "[\"original\",18446744073709551617,1e400]",
    );
    assert!(original.contains("1e400"));
    let challenge = format!(
        r#"{{"x402Version":2,"resource":{{"url":"https://example.com/pay","description":"{}"}},"accepts":[{original}]}}"#,
        "x".repeat(501)
    );
    let response = reqwest::Response::from(
        axum::http::Response::builder()
            .status(402)
            .header("payment-required", STANDARD.encode(challenge))
            .body(Vec::<u8>::new())
            .unwrap(),
    );
    let response = crate::payment::bound_challenge(response, 4096, None)
        .await
        .unwrap();

    let headers = payer.payment_headers(response).await.unwrap();
    let payload: BTreeMap<String, Box<RawValue>> = serde_json::from_slice(
        &STANDARD
            .decode(headers["payment-signature"].as_bytes())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(payload["accepted"].get(), original);
    let signed: Value = serde_json::from_str(payload["payload"].get()).unwrap();
    let resource: Value = serde_json::from_str(payload["resource"].get()).unwrap();
    assert_eq!(resource["description"], "x".repeat(500));
    assert_eq!(
        crate::test_signatures::recover_exact(&serde_json::json!({"payload":signed})).to_string(),
        payer.address
    );
    let before: u64 = signed["authorization"]["validBefore"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(before <= now() + MAX_AUTHORITY_SECONDS);
}

#[tokio::test]
async fn static_exact_rejects_unknown_methods_even_with_wide_metadata() {
    let payer = Payer::new(&format!("{:064x}", 91), SpendPolicy { max_atomic: None }).unwrap();
    for (method, expected) in [
        ("1e400", None),
        ("null", None),
        (r#""future""#, None),
        (r#""eip3009""#, Some("authorization")),
        (r#""permit2""#, Some("permit2Authorization")),
    ] {
        let mut raw = offer(2, "exact", 60);
        raw["extra"]["assetTransferMethod"] = "METHOD".into();
        raw["extra"]["info"] = "WIDE".into();
        let body = challenge(2, vec![raw])
            .to_string()
            .replace(r#""METHOD""#, method)
            .replace(r#""WIDE""#, "1e400");
        let response = axum::http::Response::builder()
            .status(402)
            .header("payment-required", STANDARD.encode(body))
            .body(Vec::<u8>::new())
            .unwrap()
            .into();
        let response = crate::payment::bound_challenge(response, 4096, None)
            .await
            .unwrap();

        let result = payer.payment_headers(response).await;
        let Some(field) = expected else {
            assert!(result.is_err(), "{method}");
            continue;
        };
        let signed = STANDARD
            .decode(result.unwrap()["payment-signature"].as_bytes())
            .unwrap();
        let fields: BTreeMap<String, &RawValue> = serde_json::from_slice(&signed).unwrap();
        let payload: Value = serde_json::from_str(fields["payload"].get()).unwrap();
        assert!(payload[field].is_object(), "{method}");
    }
}

#[tokio::test]
async fn duplicate_offers_retain_their_own_original_metadata() {
    let payer = Payer::new(&format!("{:064x}", 91), SpendPolicy { max_atomic: None }).unwrap();
    for version in [1, 2] {
        for scheme in if version == 1 {
            vec!["exact"]
        } else {
            vec!["exact", "upto"]
        } {
            let first = offer(version, scheme, 3600);
            let mut second = first.clone();
            second["unknown"]["nested"] = serde_json::json!(["different"]);
            second["maxTimeoutSeconds"] = 7200.into();
            for (original, other) in [(first.clone(), second.clone()), (second, first)] {
                let start = now();
                let envelope = challenge(version, vec![original.clone(), other]);
                let headers = payer
                    .make_payment_headers(response(version, &envelope))
                    .await
                    .unwrap();
                let key = if version == 1 {
                    "x-payment"
                } else {
                    "payment-signature"
                };
                let payload: Value =
                    serde_json::from_slice(&STANDARD.decode(headers[key].as_bytes()).unwrap())
                        .unwrap();
                assert_expiry(&payload, scheme, start, 300);
                if version == 2 {
                    assert_eq!(payload["accepted"], original);
                }
            }
        }
    }
}

impl Payer {
    async fn make_payment_headers(
        &self,
        response: reqwest::Response,
    ) -> anyhow::Result<reqwest::header::HeaderMap> {
        self.payment_headers(crate::payment::bound_challenge(response, 4096, None).await?)
            .await
    }
}

#[test]
fn static_and_managed_share_offer_and_resource_admission() {
    use crate::payment::challenge::{PayerCapabilities, decode_header};
    let policy = SpendPolicy::dollars("0.01").unwrap();
    for payer in [PayerCapabilities::Static, PayerCapabilities::Managed] {
        let prepare = |value: Value| {
            let bytes = value.to_string().replace("987654321", "1e400");
            decode_header(STANDARD.encode(bytes).as_bytes())
                .unwrap()
                .prepare(&policy, payer)
        };
        let mut valid = challenge(2, vec![offer(2, "exact", 30)]);
        valid["resource"]["annotation"] = 987654321.into();
        valid["accepts"][0]["annotation"] = 987654321.into();
        let (_, selected, _) = prepare(valid.clone()).unwrap();
        assert!(selected.original.get().contains("1e400"));
        for (field, bad) in [
            ("amount", "0".to_owned()),
            ("payTo", format!("0x{:040x}", 0)),
        ] {
            let mut invalid = valid.clone();
            invalid["accepts"][0][field] = bad.into();
            assert!(prepare(invalid).is_err());
        }
        let mut sequence = valid.clone();
        sequence["resource"] = serde_json::json!(["https://example.com", "x".repeat(501), null]);
        assert!(prepare(sequence).is_err());
        let mut wide = valid.clone();
        wide["extensions"] = serde_json::json!({"opaque":{"id":987654321}});
        assert_eq!(prepare(wide).is_ok(), payer == PayerCapabilities::Managed);
        for field in ["url", "description", "mimeType"] {
            let mut invalid = valid.clone();
            invalid["resource"][field] = 42.into();
            assert!(prepare(invalid).is_err());
        }
    }
}

#[tokio::test]
async fn static_upto_requires_facilitator_and_checks_signed_authority() {
    use crate::payment::challenge::{PayerCapabilities, decode_header, validate_signed};
    let payer = Payer::new(&format!("{:064x}", 91), SpendPolicy { max_atomic: None }).unwrap();
    let mut raw = offer(2, "upto", 60);
    raw["extra"] = serde_json::json!({"facilitatorAddress":format!("0x{:040x}",2)});
    let value = challenge(2, vec![raw.clone()]);
    let mut malformed = value.clone();
    malformed["extensions"] = serde_json::json!([]);
    assert!(
        decode_header(STANDARD.encode(malformed.to_string()).as_bytes())
            .and_then(|header| header.prepare(&payer.policy, PayerCapabilities::Static))
            .is_err()
    );
    let (_, selected, _) = decode_header(STANDARD.encode(value.to_string()).as_bytes())
        .unwrap()
        .prepare(&payer.policy, PayerCapabilities::Static)
        .unwrap();
    let headers = payer
        .make_payment_headers(response(2, &value))
        .await
        .unwrap();
    let bytes = STANDARD
        .decode(headers["payment-signature"].as_bytes())
        .unwrap();
    let signed: Value = serde_json::from_slice(&bytes).unwrap();
    validate_signed(&bytes, &selected, &payer.address).unwrap();
    for path in [
        "/spender",
        "/from",
        "/witness/to",
        "/witness/facilitator",
        "/permitted/token",
        "/permitted/amount",
        "/deadline",
        "/nonce",
    ] {
        let mut corrupted = signed.clone();
        *corrupted["payload"]["permit2Authorization"]
            .pointer_mut(path)
            .unwrap() = "invalid".into();
        assert!(
            validate_signed(
                &serde_json::to_vec(&corrupted).unwrap(),
                &selected,
                &payer.address
            )
            .is_err()
        );
    }
    raw["extra"]["facilitatorAddress"] = format!("0x{:040x}", 0).into();
    assert!(
        payer
            .make_payment_headers(response(2, &challenge(2, vec![raw])))
            .await
            .is_err()
    );
}

#[test]
fn static_selection_follows_registered_scheme_order_and_managed_uses_price() {
    use crate::payment::challenge::{PayerCapabilities, decode_header};
    let mut first = offer(2, "exact", 30);
    first["amount"] = "5".into();
    let input = challenge(2, vec![offer(2, "upto", 30), first, offer(2, "exact", 30)]);
    let encoded = STANDARD.encode(input.to_string());
    for (kind, amount) in [
        (PayerCapabilities::Static, 5u64),
        (PayerCapabilities::Managed, 1),
    ] {
        let (_, selected, _) = decode_header(encoded.as_bytes())
            .unwrap()
            .prepare(&SpendPolicy { max_atomic: None }, kind)
            .unwrap();
        assert_eq!(selected.scheme(), "exact");
        assert_eq!(selected.amount, alloy_primitives::U256::from(amount));
    }
}

#[tokio::test]
async fn static_integer_offer_precedes_later_more_expensive_string() {
    let payer = Payer::new(&format!("{:064x}", 91), SpendPolicy::dollars("1").unwrap()).unwrap();
    for (version, scheme) in [(1, "exact"), (2, "exact"), (2, "upto")] {
        let field = if version == 1 {
            "maxAmountRequired"
        } else {
            "amount"
        };
        let mut first = offer(version, scheme, 60);
        first[field] = 1.into();
        let mut later = first.clone();
        later[field] = "100".into();
        let envelope = challenge(version, vec![first.clone(), later]);
        let headers = payer
            .make_payment_headers(response(version, &envelope))
            .await
            .unwrap();
        let key = if version == 1 {
            "x-payment"
        } else {
            "payment-signature"
        };
        let signed: Value =
            serde_json::from_slice(&STANDARD.decode(headers[key].as_bytes()).unwrap()).unwrap();
        if version == 2 {
            assert_eq!(signed["accepted"], first);
        }
        if scheme == "exact" {
            assert_eq!(signed["payload"]["authorization"]["value"], "1");
        } else {
            assert_eq!(
                signed["payload"]["permit2Authorization"]["permitted"]["amount"],
                "1"
            );
        }
    }
}
