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
    match crate::strict_json::challenge(bytes) {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.is_data() => Err(PinError::AmbiguousJson.into()),
        // A provider may wrap a header challenge in a non-JSON response.
        Err(_) => Ok(None),
    }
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
    let mut challenge: BTreeMap<String, Box<RawValue>> = crate::strict_json::raw(&bytes)?;
    if challenge.get("x402Version").is_some_and(|v| v.get() == "1") {
        let mut envelope = axum::http::Response::builder().status(response.status());
        *envelope.headers_mut().expect("valid status") = response.headers().clone();
        *response = envelope.body(bytes)?.into();
    } else if let Some(raw) = challenge.get_mut("resource") {
        let mut resource: Value = crate::strict_json::from_str(raw.get())?;
        truncate_description(&mut resource);
        *raw = serde_json::value::to_raw_value(&resource)?;
        set_header(response.headers_mut(), &challenge)?;
    }
    Ok(())
}

pub(crate) fn decode_payment_header(raw: &[u8]) -> Option<Value> {
    payment_json(&STANDARD.decode(raw).ok()?).ok().flatten()
}

fn set_header(headers: &mut HeaderMap, challenge: &impl serde::Serialize) -> Result<()> {
    headers.insert(
        HEADER,
        STANDARD.encode(serde_json::to_vec(challenge)?).parse()?,
    );
    Ok(())
}
