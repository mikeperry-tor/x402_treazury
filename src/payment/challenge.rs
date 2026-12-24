//! Bounded unsigned challenges shared by static and managed signers.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::header::HeaderMap;
use serde_json::{Value, value::RawValue};
use std::collections::BTreeMap;

const HEADER: &str = "payment-required";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PinError {
    DuplicateHeaders,
    ConflictingV1Offers,
    AmbiguousJson,
    InvalidHeader,
    Missing(X402Version),
}

impl PinError {
    pub(crate) fn from_code(code: &str) -> Option<Self> {
        [
            Self::DuplicateHeaders,
            Self::ConflictingV1Offers,
            Self::AmbiguousJson,
            Self::InvalidHeader,
            Self::Missing(X402Version::V1),
            Self::Missing(X402Version::V2),
        ]
        .into_iter()
        .find(|error| error.code() == code)
    }

    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::DuplicateHeaders => "duplicate_payment_challenge_headers",
            Self::ConflictingV1Offers => "conflicting_v1_offers",
            Self::AmbiguousJson => "ambiguous_payment_challenge",
            Self::InvalidHeader => "invalid_payment_challenge_header",
            Self::Missing(X402Version::V1) => "missing_pinned_v1_challenge",
            Self::Missing(X402Version::V2) => "missing_pinned_v2_challenge",
        }
    }

    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::DuplicateHeaders => "the provider sent duplicate payment challenge headers",
            Self::ConflictingV1Offers => "the provider sent conflicting x402 version 1 offers",
            Self::AmbiguousJson => "the provider sent an ambiguous payment challenge",
            Self::InvalidHeader => "the provider sent an invalid payment challenge header",
            Self::Missing(X402Version::V1) => {
                "the provider did not send the configured x402 version 1 challenge"
            }
            Self::Missing(X402Version::V2) => {
                "the provider did not send the configured x402 version 2 challenge header"
            }
        }
    }
}

impl std::fmt::Display for PinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}
impl std::error::Error for PinError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "u8", into = "u8")]
pub enum X402Version {
    V1 = 1,
    V2 = 2,
}

impl TryFrom<u8> for X402Version {
    type Error = &'static str;

    fn try_from(value: u8) -> std::result::Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::V1),
            2 => Ok(Self::V2),
            _ => Err("x402_version must be 1 or 2"),
        }
    }
}

impl From<X402Version> for u8 {
    fn from(value: X402Version) -> Self {
        value as u8
    }
}

pub(crate) async fn bound_challenge(
    response: reqwest::Response,
    limit: usize,
    version: Option<X402Version>,
) -> Result<reqwest::Response> {
    let mut envelope = axum::http::Response::builder().status(response.status());
    *envelope.headers_mut().expect("valid status") = response.headers().clone();
    let mut body = crate::limits::read(
        response,
        limit,
        "payment challenge body",
        "max_response_bytes",
    )
    .await
    .context("payment challenge rejected before signing")?;
    let headers = envelope.headers_mut().expect("valid status");
    ensure!(
        headers.get_all(HEADER).iter().count() <= 1,
        PinError::DuplicateHeaders,
    );
    let header = headers
        .get(HEADER)
        .and_then(|value| STANDARD.decode(value.as_bytes()).ok())
        .map(|bytes| payment_json(&bytes))
        .transpose()?
        .flatten();
    if version == Some(X402Version::V2) {
        ensure!(
            header.is_some_and(|value| value["x402Version"] == 2),
            PinError::Missing(X402Version::V2),
        );
        body.clear();
    } else if version.is_none()
        && headers.contains_key(HEADER)
        && header
            .as_ref()
            .is_none_or(|value| value["x402Version"] != 1)
    {
        // A non-v1 header governs unpinned negotiation; clear the body so the
        // static SDK cannot fall back from a malformed v2 header to a v1 body.
        ensure!(header.is_some(), PinError::InvalidHeader);
        body.clear();
    } else {
        let legacy = payment_json(&body)?.filter(|value| value["x402Version"] == 1);
        if legacy.is_none() {
            body.clear();
        }
        let v1_header = header.as_ref().filter(|value| value["x402Version"] == 1);
        if let (Some(header), Some(body)) = (v1_header, &legacy) {
            ensure!(
                header["accepts"] == body["accepts"],
                PinError::ConflictingV1Offers
            );
        }
        if version == Some(X402Version::V1) {
            let challenge = v1_header
                .or(legacy.as_ref())
                .context(PinError::Missing(X402Version::V1))?;
            set_header(headers, challenge)?;
        } else if !headers.contains_key(HEADER)
            && let Some(challenge) = legacy
        {
            set_header(headers, &challenge)?;
        }
    }
    Ok(envelope.body(body)?.into())
}

// Preserve unrecognized seller metadata, but never let a map overwrite a
// signing or retry decision, including fields nested in accepts and extra.
pub(crate) fn payment_json(bytes: &[u8]) -> Result<Option<Value>> {
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Ok(None);
    }
    match serde_json::from_slice::<PaymentJson>(bytes) {
        Ok(value) => Ok(Some(value.0)),
        Err(e) if e.is_data() => Err(PinError::AmbiguousJson.into()),
        // A provider may wrap a header challenge in a non-JSON response.
        Err(_) => wide_offer_view(bytes),
    }
}

// A valid v2 offer can contain numbers outside serde_json::Value's range.
// Check the original syntax first. For policy reads only, represent those
// numbers as floats (never strings or unsigned integers). The SDK and the
// journal receive the original offer. Keep duplicate checks on the full tree.
fn wide_offer_view(bytes: &[u8]) -> Result<Option<Value>> {
    let Ok(document) = serde_json::from_slice::<&RawValue>(bytes) else {
        return Ok(None);
    };
    let view = numeric_view(document)?;
    let parsed =
        serde_json::from_slice::<PaymentJson>(&view).map_err(|_| PinError::AmbiguousJson)?;
    // A v1 copy must participate in offer comparison. The numeric view
    // cannot prove equality, and ignoring that copy could allow a conflict.
    ensure!(parsed.0["x402Version"] != 1, PinError::AmbiguousJson);
    Ok((parsed.0["x402Version"] == 2 && parsed.0["accepts"].is_array()).then_some(parsed.0))
}

fn numeric_view(document: &RawValue) -> Result<Vec<u8>> {
    let mut remaining = document.get();
    let mut view = remaining.as_bytes().to_vec();
    while let Some(start) = remaining.find(|c: char| matches!(c, '"' | '-') || c.is_ascii_digit()) {
        // Let serde_json consume each whole token, including escaped strings.
        let token = serde_json::Deserializer::from_str(&remaining[start..])
            .into_iter::<&RawValue>()
            .next()
            .context(PinError::AmbiguousJson)??
            .get();
        if !token.starts_with('"') && serde_json::from_str::<serde_json::Number>(token).is_err() {
            let offset = view.len() - remaining.len() + start;
            let number = &mut view[offset..offset + token.len()];
            number.fill(b' ');
            number[..3].copy_from_slice(b"0.0");
        }
        remaining = &remaining[start + token.len()..];
    }
    Ok(view)
}

pub(crate) fn truncate_description(resource: &mut Value) {
    if let Some(desc) = resource.get_mut("description")
        && let Some(text) = desc.as_str()
        && text.chars().count() > 500
    {
        tracing::debug!(
            limit_chars = 500,
            "x402 challenge description truncated for facilitator protocol compatibility"
        );
        *desc = Value::String(text.chars().take(500).collect());
    }
}

pub(super) fn sanitize_challenge(response: &mut reqwest::Response) -> Result<()> {
    let Some(header) = response.headers().get(HEADER) else {
        return Ok(());
    };
    let bytes = STANDARD.decode(header.as_bytes())?;
    let mut challenge: BTreeMap<String, Box<RawValue>> = serde_json::from_slice(&bytes)?;
    if challenge.get("x402Version").is_some_and(|v| v.get() == "1") {
        let mut envelope = axum::http::Response::builder().status(response.status());
        *envelope.headers_mut().expect("valid status") = response.headers().clone();
        *response = envelope.body(bytes)?.into();
    } else if let Some(raw) = challenge.get_mut("resource") {
        let mut resource: Value = serde_json::from_str(raw.get())?;
        truncate_description(&mut resource);
        *raw = serde_json::value::to_raw_value(&resource)?;
        set_header(response.headers_mut(), &challenge)?;
    }
    Ok(())
}

pub(crate) fn decode_payment_header(raw: &[u8]) -> Option<Value> {
    payment_json(&STANDARD.decode(raw).ok()?).ok().flatten()
}

struct PaymentJson(Value);

impl<'de> serde::Deserialize<'de> for PaymentJson {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(PaymentVisitor).map(Self)
    }
}

struct PaymentVisitor;

impl<'de> serde::de::Visitor<'de> for PaymentVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique object keys")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            // With raw_value enabled, serde_json::Value can reinterpret this
            // map as embedded JSON when the signer reads the offer again.
            if key == "$serde_json::private::RawValue" || object.contains_key(&key) {
                return Err(serde::de::Error::custom("ambiguous payment field"));
            }
            object.insert(key, map.next_value::<PaymentJson>()?.0);
        }
        Ok(Value::Object(object))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<PaymentJson>()? {
            items.push(item.0);
        }
        Ok(Value::Array(items))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
}

fn set_header(headers: &mut HeaderMap, challenge: &impl serde::Serialize) -> Result<()> {
    headers.insert(
        HEADER,
        STANDARD.encode(serde_json::to_vec(challenge)?).parse()?,
    );
    Ok(())
}
