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
) -> Result<ParsedChallenge> {
    let mut headers = response.headers().clone();
    let body = crate::limits::read(
        response,
        limit,
        "payment challenge body",
        "max_response_bytes",
    )
    .await
    .context("payment challenge rejected before signing")?;
    ensure!(
        headers.get_all(HEADER).iter().count() <= 1,
        PinError::DuplicateHeaders
    );
    let header = headers
        .get(HEADER)
        .map(|h| decode_header(h.as_bytes()))
        .transpose()?;
    let chosen = if version == Some(X402Version::V2) {
        header
            .filter(|h| h.version() == Some(2))
            .context(PinError::Missing(X402Version::V2))?
    } else if version.is_none() && header.as_ref().is_some_and(|h| h.version() != Some(1)) {
        header.expect("present header")
    } else {
        let legacy = parse(&body)?.filter(|h| h.version() == Some(1));
        let first = header.filter(|h| h.version() == Some(1));
        if let (Some(first), Some(body)) = (&first, &legacy) {
            ensure!(
                first.view["accepts"] == body.view["accepts"],
                PinError::ConflictingV1Offers
            );
        }
        let selected = first.or(legacy).ok_or_else(|| match version {
            Some(pin) => anyhow::Error::new(PinError::Missing(pin)),
            None => AdmissionError::UnsupportedPayment("payment challenge required").into(),
        })?;
        if version.is_some() || !headers.contains_key(HEADER) {
            set_header(&mut headers, &selected.view)?;
        }
        selected
    };
    Ok(ParsedChallenge { headers, ..chosen })
}

#[derive(Debug)]
pub(crate) struct ParsedChallenge {
    headers: HeaderMap,
    pub(crate) view: Value,
    exact_extensions: bool,
    originals: Vec<Box<RawValue>>,
}
impl ParsedChallenge {
    pub(crate) fn headers(&self) -> &HeaderMap {
        &self.headers
    }
    pub(crate) fn version(&self) -> Option<u64> {
        self.view["x402Version"].as_u64()
    }
}
pub(crate) fn decode_header(raw: &[u8]) -> Result<ParsedChallenge> {
    parse(&STANDARD.decode(raw).map_err(|_| PinError::InvalidHeader)?)?
        .context(PinError::InvalidHeader)
}
fn parse(bytes: &[u8]) -> Result<Option<ParsedChallenge>> {
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Ok(None);
    }
    match crate::strict_json::challenge(bytes) {
        Ok(crate::strict_json::Challenge {
            view,
            offers: originals,
            exact_extensions,
        }) => Ok(Some(ParsedChallenge {
            headers: HeaderMap::new(),
            view,
            originals,
            exact_extensions,
        })),
        Err(e) if e.is_data() => Err(PinError::AmbiguousJson.into()),
        Err(_) => Ok(None),
    }
}

// Unrecognized receipt metadata is opaque, including numbers outside Value's range.
pub(crate) fn decode_receipt_header(raw: &[u8]) -> Option<Value> {
    let bytes = STANDARD.decode(raw).ok()?;
    let fields: BTreeMap<String, &RawValue> = crate::strict_json::raw(&bytes).ok()?;
    let mut result = serde_json::Map::new();
    for key in [
        "success",
        "network",
        "transaction",
        "errorReason",
        "errorMessage",
        "payer",
    ] {
        if let Some(field) = fields.get(key) {
            result.insert(key.into(), crate::strict_json::from_str(field.get()).ok()?);
        }
    }
    Some(Value::Object(result))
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

fn set_header(headers: &mut HeaderMap, challenge: &impl serde::Serialize) -> Result<()> {
    headers.insert(
        HEADER,
        STANDARD.encode(serde_json::to_vec(challenge)?).parse()?,
    );
    Ok(())
}

use super::{SpendPolicy, USDC, diagnostics};
use crate::rotation::{base::now, error::AdmissionError, store::Authorization};
use alloy_primitives::{Address, B256, U256};
use x402_types::scheme::client::{PaymentCandidate, PaymentSelector};
#[derive(Clone, Copy, PartialEq, Eq)]
enum Transfer {
    Exact,
    Permit2,
    Upto(Address),
}
impl Transfer {
    fn scheme(self) -> &'static str {
        if matches!(self, Self::Upto(_)) {
            "upto"
        } else {
            "exact"
        }
    }
}
pub(crate) struct Offer {
    index: usize,
    transfer: Transfer,
    managed: bool,
    pub(crate) version: u8,
    pub(crate) original: Box<RawValue>,
    pub(crate) timeout: u64,
    pub(crate) amount: U256,
    pub(crate) payee: Address,
}
impl PaymentSelector for Offer {
    fn select<'a>(&self, candidates: &'a [PaymentCandidate]) -> Option<&'a PaymentCandidate> {
        candidates.iter().find(|c| {
            c.x402_version == self.version
                && c.scheme == self.transfer.scheme()
                && c.chain_id.to_string() == "eip155:8453"
                && c.asset.eq_ignore_ascii_case(USDC)
                && c.amount == self.amount
                && c.pay_to.parse::<Address>().ok() == Some(self.payee)
        })
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayerCapabilities {
    Static,
    Managed,
}

impl ParsedChallenge {
    pub(crate) fn prepare(
        self,
        policy: &SpendPolicy,
        capabilities: PayerCapabilities,
    ) -> Result<(x402_types::proto::PaymentRequired, Offer, bool)> {
        let managed = capabilities == PayerCapabilities::Managed;
        let mut challenge = self.view;
        let omitted = managed && strip_extensions(&mut challenge)?;
        let offer = select_original(&challenge, policy, self.originals, managed)?;
        if !managed
            && validated_extensions(&challenge)?.is_none()
            && let Some(object) = challenge.as_object_mut()
        {
            object.remove("extensions");
        }
        if matches!(offer.transfer, Transfer::Upto(_)) {
            // The registered Permit2 client has no gas sponsorship provider.
            if let Some(object) = challenge.as_object_mut() {
                object.remove("extensions");
            }
        } else if !managed {
            ensure!(self.exact_extensions, PinError::AmbiguousJson);
        }
        let bounded = offer.signing_input(challenge["accepts"][offer.index].take())?;
        challenge["accepts"] = serde_json::json!([]);
        if offer.version == 2
            && let Some(resource) = challenge.get_mut("resource")
        {
            ensure!(
                resource.is_object() || resource.is_null(),
                AdmissionError::UnsupportedPayment("invalid resource")
            );
            truncate_description(resource);
        }
        // Parse once; the SDK signs this exact selected envelope on each
        // permitted unpublished attempt, without reconstructing HTTP responses.
        let challenge = if offer.version == 1 {
            let mut envelope: x402_types::proto::v1::PaymentRequired<
                x402_types::proto::OriginalJson,
            > = serde_json::from_value(challenge)
                .map_err(|_| AdmissionError::UnsupportedPayment("malformed v1 envelope"))?;
            envelope.accepts.push(bounded);
            x402_types::proto::PaymentRequired::V1(envelope)
        } else {
            let mut envelope: x402_types::proto::v2::PaymentRequired<
                x402_types::proto::OriginalJson,
            > = serde_json::from_value(challenge)
                .map_err(|_| AdmissionError::UnsupportedPayment("malformed v2 envelope"))?;
            envelope.accepts.push(bounded);
            x402_types::proto::PaymentRequired::V2(envelope)
        };
        Ok((challenge, offer, omitted))
    }
}
fn validated_extensions(challenge: &Value) -> Result<Option<&serde_json::Map<String, Value>>> {
    match challenge.get("extensions") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_object()
            .map(Some)
            .context(AdmissionError::UnsupportedPayment(
                "malformed extensions: expected an object",
            )),
    }
}

fn strip_extensions(challenge: &mut Value) -> Result<bool> {
    let extensions = validated_extensions(challenge)?;
    let omitted = match extensions {
        Some(extensions) if !extensions.is_empty() => {
            diagnostics::omitted_extensions(extensions);
            tracing::debug!(
                stage = "challenge_preparation",
                "Managed payment omitted advertised extensions; a provider may require them"
            );
            true
        }
        _ => false,
    };
    if let Some(object) = challenge.as_object_mut() {
        object.remove("extensions");
    }
    Ok(omitted)
}
fn select_original(
    challenge: &Value,
    policy: &SpendPolicy,
    originals: Vec<Box<RawValue>>,
    managed: bool,
) -> Result<Offer> {
    let version = match challenge["x402Version"].as_u64() {
        Some(1) => 1u8,
        Some(2) => 2u8,
        _ => anyhow::bail!(AdmissionError::UnsupportedPayment(
            "only v1/v2 Base USDC is supported"
        )),
    };
    let mut price_rejected = false;
    let mut selected: Option<Offer> = None;
    for (index, (raw, original)) in challenge["accepts"]
        .as_array()
        .context(AdmissionError::UnsupportedPayment("missing offers"))?
        .iter()
        .zip(originals)
        .enumerate()
    {
        let parsed = parse_offer(index, raw, original, version, managed);

        if let Ok(offer) = parsed {
            if policy.max_atomic.is_some_and(|cap| offer.amount > cap) {
                price_rejected = true;
                continue;
            }
            // Static SDK registration gives exact priority. Keep order on ties.
            if selected.as_ref().is_none_or(|old| {
                if managed {
                    offer.amount < old.amount
                } else {
                    old.transfer.scheme() == "upto" && offer.transfer.scheme() == "exact"
                }
            }) {
                selected = Some(offer);
            }
        }
    }
    if let Some(offer) = selected {
        return Ok(offer);
    }
    if price_rejected {
        anyhow::bail!(AdmissionError::PriceLimit(
            "no offer fits configured API payment ceiling"
        ));
    }
    anyhow::bail!(AdmissionError::UnsupportedPayment(
        "no compatible Base USDC offer"
    ))
}
fn parse_offer(
    index: usize,
    raw: &Value,
    original: Box<RawValue>,
    version: u8,
    managed: bool,
) -> Result<Offer> {
    ensure!(raw.is_object(), "malformed offer");
    // Preserve opaque annotations. Admission follows the fields consumed
    // by the pinned SDK, not the names of unrelated metadata keys.
    let amount_raw = if version == 1 {
        ensure!(
            raw["network"] == "base"
                && raw["resource"].is_string()
                && raw["description"].is_string()
                && raw
                    .get("mimeType")
                    .is_none_or(|v| v.is_null() || v.is_string()),
            "unsupported offer"
        );
        &raw["maxAmountRequired"]
    } else {
        ensure!(raw["network"] == "eip155:8453", "unsupported offer");
        &raw["amount"]
    };
    ensure!(
        raw["asset"]
            .as_str()
            .is_some_and(|v| v.eq_ignore_ascii_case(USDC)),
        "unsupported offer"
    );
    let extra = raw["extra"].as_object().context("missing USDC domain")?;
    let transfer = transfer(raw, version, managed, extra)?;
    let amount = if managed {
        atomic(amount_raw)?
    } else {
        offer_amount(amount_raw)?
    };
    ensure!(amount > U256::ZERO, "zero amount");
    let payee: Address = raw["payTo"].as_str().context("missing payee")?.parse()?;
    ensure!(payee != Address::ZERO, "zero payee");
    let timeout = raw["maxTimeoutSeconds"]
        .as_u64()
        .context("invalid payment timeout")?;
    ensure!(timeout > 0, "invalid payment timeout");
    Ok(Offer {
        index,
        transfer,
        managed,
        version,
        original,
        timeout,
        amount,
        payee,
    })
}
fn transfer(
    raw: &Value,
    version: u8,
    managed: bool,
    extra: &serde_json::Map<String, Value>,
) -> Result<Transfer> {
    let selector = extra.get("assetTransferMethod").filter(|_| version == 2);
    if version == 2 && !managed && raw["scheme"] == "upto" {
        ensure!(
            selector.is_none_or(|v| v == "permit2"),
            "unsupported transfer method"
        );
        let facilitator: Address = extra
            .get("facilitatorAddress")
            .and_then(Value::as_str)
            .context("missing facilitator")?
            .parse()?;
        ensure!(facilitator != Address::ZERO, "zero facilitator");
        return Ok(Transfer::Upto(facilitator));
    }
    ensure!(raw["scheme"] == "exact", "unsupported scheme");
    if !managed && selector.is_some_and(|v| v == "permit2") {
        ensure!(
            extra.get("name").is_some_and(Value::is_string)
                && extra.get("version").is_some_and(Value::is_string),
            "invalid Permit2 metadata"
        );
        return Ok(Transfer::Permit2);
    }
    ensure!(
        selector.is_none_or(|v| v == "eip3009")
            && extra.get("name").is_some_and(|v| v == "USD Coin")
            && extra.get("version").is_some_and(|v| v == "2"),
        "invalid USDC domain or method"
    );
    Ok(Transfer::Exact)
}
// Static SDK clients also accept native unsigned integers. Managed signing
// retains its decimal string requirement. Offer observations cover both.
pub(crate) fn offer_amount(value: &Value) -> Result<U256> {
    value
        .as_u64()
        .map(U256::from)
        .map_or_else(|| atomic(value), Ok)
}

fn atomic(value: &Value) -> Result<U256> {
    let s = value.as_str().context("invalid atomic amount")?;
    ensure!(
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
        "invalid atomic amount"
    );
    Ok(U256::from_str_radix(s, 10)?)
}
pub(crate) fn validate_signed(
    bytes: &[u8],
    offer: &Offer,
    payer: &str,
) -> Result<Option<Authorization>> {
    let mut fields: std::collections::BTreeMap<String, &RawValue> = crate::strict_json::raw(bytes)?;
    if offer.version == 2 {
        ensure!(
            fields
                .remove("accepted")
                .is_some_and(|v| v.get() == offer.original.get()),
            "payment payload requirements mismatch"
        );
    }
    let payload = serde_json::to_value(fields)?;
    ensure!(
        !offer.managed
            || payload
                .get("extensions")
                .is_none_or(|v| v.as_object().is_some_and(|m| m.is_empty())),
        "managed signer unexpectedly emitted extensions"
    );
    if offer.version == 1 {
        ensure!(
            payload["x402Version"] == 1
                && payload["scheme"] == "exact"
                && payload["network"] == "base",
            "payment payload requirements mismatch"
        );
    } else {
        ensure!(
            payload["x402Version"] == 2,
            "payment payload requirements mismatch"
        );
    }
    if offer.transfer != Transfer::Exact {
        permit(&payload["payload"], offer, payer)?;
        return Ok(None);
    }
    let auth = &payload["payload"]["authorization"];
    let address = |key: &str| -> Result<Address> {
        Ok(auth[key]
            .as_str()
            .context("missing authorization address")?
            .parse()?)
    };
    ensure!(
        address("from")? == payer.parse::<Address>()?
            && address("to")? == offer.payee
            && atomic(&auth["value"])? == offer.amount,
        "payment payload payer or amount mismatch"
    );
    let nonce: B256 = auth["nonce"].as_str().context("missing nonce")?.parse()?;
    let after = u64::try_from(atomic(&auth["validAfter"])?)?;
    let before = u64::try_from(atomic(&auth["validBefore"])?)?;
    validity(after, before, offer)?;
    ensure!(
        payload["payload"].get("permit2Authorization").is_none(),
        "unexpected Permit2 payload"
    );
    Ok(Some(Authorization {
        payer: payer.into(),
        payee: offer.payee.to_string(),
        nonce: nonce.to_string(),
        valid_after: after,
        valid_before: before,
    }))
}

fn validity(after: u64, before: u64, offer: &Offer) -> Result<()> {
    let clock = now()?;
    ensure!(
        after <= clock
            && before > clock
            && before
                <= clock
                    .checked_add(offer.timeout.min(crate::payment::MAX_AUTHORITY_SECONDS))
                    .context("timeout overflow")?
            && after < before,
        "invalid signed validity interval"
    );
    Ok(())
}
fn permit(payload: &Value, offer: &Offer, payer: &str) -> Result<()> {
    use x402_chain_eip155::chain::permit2::{
        EXACT_PERMIT2_PROXY_ADDRESS, UPTO_PERMIT2_PROXY_ADDRESS,
    };
    ensure!(
        payload.get("authorization").is_none(),
        "unexpected EIP-3009 authorization"
    );
    let auth = &payload["permit2Authorization"];
    let witness = &auth["witness"];
    let address = |value: &Value| -> Result<Address> {
        Ok(value.as_str().context("missing Permit2 address")?.parse()?)
    };
    let spender = match offer.transfer {
        Transfer::Upto(facilitator) => {
            ensure!(
                address(&witness["facilitator"])? == facilitator,
                "wrong Permit2 facilitator"
            );
            UPTO_PERMIT2_PROXY_ADDRESS
        }
        Transfer::Permit2 => EXACT_PERMIT2_PROXY_ADDRESS,
        Transfer::Exact => anyhow::bail!("unexpected Permit2 payload"),
    };
    ensure!(
        address(&auth["from"])? == payer.parse::<Address>()?
            && address(&auth["spender"])? == spender
            && address(&auth["permitted"]["token"])? == USDC.parse::<Address>()?
            && atomic(&auth["permitted"]["amount"])? == offer.amount
            && address(&witness["to"])? == offer.payee,
        "Permit2 authority mismatch"
    );
    atomic(&auth["nonce"])?;
    validity(
        u64::try_from(atomic(&witness["validAfter"])?)?,
        u64::try_from(atomic(&auth["deadline"])?)?,
        offer,
    )
}

impl Offer {
    // Only the SDK input has a shorter lifetime and a reduced transfer domain.
    // The original offer supplies the journal hash and the v2 accepted field.
    fn signing_input(&self, mut selected: Value) -> Result<x402_types::proto::OriginalJson> {
        selected["maxTimeoutSeconds"] = self.timeout.min(super::MAX_AUTHORITY_SECONDS).into();
        selected["extra"]
            .as_object_mut()
            .context("missing transfer metadata")?
            .retain(|key, _| match self.transfer {
                Transfer::Upto(_) => key == "facilitatorAddress",
                _ => {
                    matches!(key.as_str(), "name" | "version")
                        || (self.version == 2 && key == "assetTransferMethod")
                }
            });
        Ok(x402_types::proto::OriginalJson(
            serde_json::value::to_raw_value(&selected)?,
        ))
    }
    pub(crate) fn scheme(&self) -> &'static str {
        self.transfer.scheme()
    }
}
