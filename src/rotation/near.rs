//! Explicit public or confidential foreign-chain swaps. No signer or wallet keys enter
//! this client. Its credential cannot follow redirects or reach another origin.
/// HTTP response class, without provider prose or credentials.
#[derive(Debug)]
pub(crate) struct HttpStatus(pub u16);
impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "near_http_{}", self.0)
    }
}
impl std::error::Error for HttpStatus {}

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub(crate) const QUOTE_WAITING_TIME_MS: u64 = 3000;

pub(crate) fn valid_quote_wait(value: &Value) -> bool {
    value.as_f64() == Some(QUOTE_WAITING_TIME_MS as f64)
}

pub const ORIGIN: &str = "https://1click.chaindefuser.com";
#[derive(Debug)]
pub(crate) struct QuoteWindowExpired;
impl std::fmt::Display for QuoteWindowExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("quote deadline has expired")
    }
}
impl std::error::Error for QuoteWindowExpired {}
const ZEC: &str = "nep141:zec.omft.near";
pub(crate) const USDC: &str = "nep141:base-0x833589fcd6edb6e08f4c7c32d4f71b54bda02913.omft.near";
#[derive(Clone, Serialize, Deserialize)]
pub struct Assets {
    pub origin: String,
    pub destination: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Quote {
    pub request: Value,
    pub response: Value,
    pub input: u64,
    pub deadline: u64,
    pub deposit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizing_preview: Option<SizingPreview>,
}
/// Exact provider inputs used to size a fixed-input swap, retained with its quote.
#[derive(Clone, Serialize, Deserialize)]
pub struct SizingPreview {
    pub request: Value,
    pub response: Value,
}
impl Quote {
    pub fn output_atomic(&self) -> Result<u64> {
        let value = if self.request["swapType"] == "EXACT_INPUT" {
            &self.response["quote"]["amountOut"]
        } else {
            &self.request["amount"]
        };
        atomic(value.as_str().context("missing output amount")?)
    }
    pub fn sizing_output_atomic(&self) -> Result<u64> {
        if self.request["swapType"] == "EXACT_INPUT" {
            atomic(
                self.sizing_preview
                    .as_ref()
                    .context("missing sizing preview")?
                    .request["amount"]
                    .as_str()
                    .context("missing sizing output amount")?,
            )
        } else {
            self.output_atomic()
        }
    }
}
#[derive(Clone)]
pub struct Limits {
    pub max_output: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapStatus {
    PendingDeposit,
    KnownDeposit,
    IncompleteDeposit,
    Processing,
    Success,
    Refunded,
    Failed,
    Unknown,
}
/// Value-only provider diagnostics; never preserve arbitrary upstream prose.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct StatusDetails {
    pub refund_reason: Option<&'static str>,
    pub deposited_zatoshi: Option<u64>,
    pub refunded_zatoshi: Option<u64>,
}
pub struct StatusObservation {
    pub status: SwapStatus,
    pub details: StatusDetails,
}
impl From<SwapStatus> for StatusObservation {
    fn from(status: SwapStatus) -> Self {
        Self {
            status,
            details: StatusDetails::default(),
        }
    }
}
impl SwapStatus {
    pub fn provider_name(self) -> &'static str {
        match self {
            Self::PendingDeposit => "PENDING_DEPOSIT",
            Self::KnownDeposit => "KNOWN_DEPOSIT_TX",
            Self::IncompleteDeposit => "INCOMPLETE_DEPOSIT",
            Self::Processing => "PROCESSING",
            Self::Success => "SUCCESS",
            Self::Refunded => "REFUNDED",
            Self::Failed => "FAILED",
            Self::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Debug)]
pub(crate) struct BridgeMinimum(pub(crate) u64);
impl std::fmt::Display for BridgeMinimum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "near_bridge_minimum_atomic:{}", self.0)
    }
}
impl std::error::Error for BridgeMinimum {}
fn bridge_minimum(value: &Value) -> Option<u64> {
    let digits = value
        .get("message")?
        .as_str()?
        .strip_prefix("Amount is too low for bridge, try at least ")?;
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|v| *v > 0)
}
#[derive(Clone)]
pub struct NearClient {
    headers: reqwest::header::HeaderMap,
    origin: String,
    address_network: AddressNetwork,
}
#[cfg(test)]
pub(crate) const PUBLIC_REFUND_UA: &str = "u1twhzfnwvps8vlv20jak2lud8x3j5y9p42unjrq69kvhlsu3yp88e8m4jn9r53369su3mx2e9hjan5kl4pwqkfgetam7v7rzwfduu2q6dp90um6al5zjyk3akns2923va5xyn92f6f5neq9amdshzpj67n2e9ez94qj36hgagpv5ltwk7";

#[cfg(test)]
pub(crate) fn test_shielded_refund(chain: &zingolib::config::ChainType) -> String {
    zcash_keys::address::Address::decode(&zcash_protocol::consensus::MAIN_NETWORK, PUBLIC_REFUND_UA)
        .unwrap()
        .encode(chain)
}

/// Current operator policy for new quote disclosure and new financial input ownership.
/// Ordinary stored-quote decoding retains its original receiver binding.
pub(crate) fn require_shielded_refund(
    chain: &zingolib::config::ChainType,
    address: &str,
) -> Result<()> {
    ensure!(
        matches!(zcash_keys::address::Address::decode(chain, address),
            Some(zcash_keys::address::Address::Unified(ua))
                if ua.orchard().is_some() && ua.transparent().is_none()),
        "Zcash refunds require a shielded-only unified address with an Orchard receiver"
    );
    Ok(())
}

// Production bridge routes are mainnet-only. The synthetic chain is available
// solely in opted-in unit tests, and is scoped to one client (never global).
#[derive(Clone, Copy)]
enum AddressNetwork {
    Mainnet,
    #[cfg(all(test, feature = "zcash-testutils"))]
    Synthetic,
}
impl AddressNetwork {
    fn chain(self) -> zingolib::config::ChainType {
        match self {
            Self::Mainnet => crate::rotation::store::TreasuryNetwork::Mainnet.chain(),
            #[cfg(all(test, feature = "zcash-testutils"))]
            Self::Synthetic => crate::rotation::store::TreasuryNetwork::Synthetic.chain(),
        }
    }
    fn transparent(self, address: &str) -> Result<()> {
        ensure!(
            matches!(
                zcash_keys::address::Address::decode(&self.chain(), address),
                Some(zcash_keys::address::Address::Transparent(_))
            ),
            "Zcash source deposit requires a transparent address on the configured network"
        );
        Ok(())
    }
    fn refund(self, address: &str) -> Result<()> {
        require_shielded_refund(&self.chain(), address)
    }
}
impl NearClient {
    pub(crate) fn chain(&self) -> zingolib::config::ChainType {
        self.address_network.chain()
    }
    #[cfg(all(test, feature = "zcash-testutils"))]
    pub(crate) fn synthetic_at(origin: &str) -> Result<Self> {
        let mut client = Self::test_at(origin)?;
        client.address_network = AddressNetwork::Synthetic;
        Ok(client)
    }
    pub(crate) fn validate_quote(
        &self,
        request: Value,
        response: Value,
        limits: &Limits,
        now: u64,
    ) -> Result<Quote> {
        validate_quote_on(self.address_network, request, response, limits, now)
    }
    pub(crate) fn validate_saved_quote(
        &self,
        quote: &Quote,
        limits: &Limits,
        now: u64,
    ) -> Result<Quote> {
        let mut checked =
            self.validate_quote(quote.request.clone(), quote.response.clone(), limits, now)?;
        ensure!(
            checked.input == quote.input
                && checked.deadline == quote.deadline
                && checked.deposit == quote.deposit,
            "saved quote facts mismatch"
        );
        if checked.request["swapType"] == "EXACT_INPUT" {
            let preview = quote
                .sizing_preview
                .as_ref()
                .context("missing sizing preview")?;
            ensure!(
                preview.request["dry"] == true
                    && preview.request["swapType"] == "EXACT_OUTPUT"
                    && preview.request["slippageTolerance"] == 0,
                "invalid sizing preview policy"
            );
            // This unsigned historical preview supplies sizing provenance, not a
            // second deadline for the accepted executable quote.
            let preview_time = timestamp(&preview.request["deadline"])?.saturating_sub(1);
            let sizing = validate_quote_structure(
                self.address_network,
                preview.request.clone(),
                preview.response.clone(),
                preview_time,
            )?;
            ensure!(
                sizing.output_atomic()? <= limits.max_output,
                super::error::FundingCondition::AmountLimit
            );
            let mut expected = sizing.request;
            expected["dry"] = json!(false);
            expected["swapType"] = json!("EXACT_INPUT");
            expected["amount"] = json!(sizing.input.to_string());
            expected["slippageTolerance"] = checked.request["slippageTolerance"].clone();
            // The quote wait is validated separately from transfer bindings.
            if let Some(wait) = checked.request.get("quoteWaitingTimeMs") {
                expected["quoteWaitingTimeMs"] = wait.clone();
            } else {
                expected
                    .as_object_mut()
                    .expect("validated quote request")
                    .remove("quoteWaitingTimeMs");
            }
            ensure!(
                expected == checked.request,
                "executable quote differs from sizing preview"
            );
            checked.sizing_preview = Some(preview.clone());
        } else {
            ensure!(quote.sizing_preview.is_none(), "unexpected sizing preview");
        }
        Ok(checked)
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request(
        &self,
        assets: &Assets,
        recipient: &str,
        refund: &str,
        amount: &str,
        confidentiality: &str,
        slippage: u32,
        deadline: u64,
        dry: bool,
    ) -> Result<Value> {
        request_on(
            self.address_network,
            assets,
            recipient,
            refund,
            amount,
            confidentiality,
            slippage,
            deadline,
            dry,
        )
    }

    #[cfg(test)]
    pub(crate) fn test_at(origin: &str) -> Result<Self> {
        Self::at(origin, None, None)
    }
    pub fn new(key: Option<&str>) -> Result<Self> {
        Self::with_session(key, None)
    }
    pub fn with_session(key: Option<&str>, session: Option<&str>) -> Result<Self> {
        Self::at(ORIGIN, key, session)
    }
    fn at(origin: &str, key: Option<&str>, session: Option<&str>) -> Result<Self> {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(key) = key {
            let mut value =
                reqwest::header::HeaderValue::from_str(key).context("invalid NEAR API key")?;
            value.set_sensitive(true);
            headers.insert("X-API-Key", value);
        }
        if let Some(session) = session {
            let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {session}"))
                .context("invalid NEAR user session")?;
            value.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        Ok(Self {
            address_network: AddressNetwork::Mainnet,
            origin: origin.into(),
            headers,
        })
    }
    fn wallet_http(&self, request: &Value) -> Result<reqwest::Client> {
        let address = request["recipient"]
            .as_str()
            .context("network_identity_missing: quote recipient")?;
        crate::network::global().http(
            &crate::network::IsolationId::evm(address)?,
            &self.origin,
            None,
        )
    }
    /// Direct operations retain their own durable transport identity. Route policy
    /// and response binding belong to the direct route module.
    pub(crate) async fn direct_request(
        &self,
        identity: &crate::network::IsolationId,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        query: &[(&str, &str)],
    ) -> Result<Value> {
        ensure!(
            matches!(
                (method.as_str(), path),
                ("GET", "/v0/tokens" | "/v0/status") | ("POST", "/v0/quote")
            ),
            "unsupported direct swap endpoint"
        );
        let mut request = crate::network::global()
            .http(identity, &self.origin, None)?
            .request(method, format!("{}{path}", self.origin))
            .headers(self.headers.clone())
            .query(query);
        if let Some(body) = body {
            request = request.json(body);
        }
        self.response(request).await
    }
    async fn response(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let mut response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                tracing::debug!(
                    stage = "near_response_headers",
                    reason = if error.is_connect() {
                        "connection_timeout"
                    } else {
                        "read_inactivity"
                    },
                    "NEAR HTTP timeout; affected request failed"
                );
            }
            anyhow::anyhow!(
                "near_unavailable: {}",
                if error.is_timeout() {
                    "timeout"
                } else if error.is_connect() {
                    "connect"
                } else {
                    "transport"
                }
            )
        })?;
        let status = response.status();
        ensure!(
            status.is_success() || status.as_u16() == 400,
            HttpStatus(status.as_u16())
        );
        if status == reqwest::StatusCode::PARTIAL_CONTENT
            || response
                .headers()
                .contains_key(reqwest::header::CONTENT_RANGE)
        {
            anyhow::bail!("near_partial_response: HTTP {}", status.as_u16());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            if error.is_timeout() {
                tracing::debug!(
                    stage = "near_response_body",
                    reason = "read_inactivity",
                    "NEAR HTTP timeout; affected request failed"
                );
            }
            anyhow::anyhow!(
                "near_response_failed: {}",
                if error.is_timeout() {
                    "timeout"
                } else {
                    "body transport"
                }
            )
        })? {
            if chunk.len() > 2_000_000usize.saturating_sub(bytes.len()) {
                tracing::warn!(
                    limit_bytes = 2_000_000,
                    "NEAR response exceeds fixed byte limit; content rejected"
                );
                anyhow::bail!(
                    "near_response_too_large: fixed 2000000-byte limit exceeded; content rejected"
                );
            }
            bytes.extend_from_slice(&chunk);
        }
        Self::decode_response(status.as_u16(), &bytes)
    }
    fn decode_response(status: u16, bytes: &[u8]) -> Result<Value> {
        if status == 400 {
            if let Ok(value) = crate::strict_json::value(bytes)
                && let Some(minimum) = bridge_minimum(&value)
            {
                return Err(BridgeMinimum(minimum).into());
            }
            return Err(HttpStatus(400).into());
        }
        crate::strict_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid NEAR JSON"))
    }
    pub async fn assets(&self, recipient: &str) -> Result<Assets> {
        validate_assets(
            &self
                .response(
                    crate::network::global()
                        .http(
                            &crate::network::IsolationId::evm(recipient)?,
                            &self.origin,
                            None,
                        )?
                        .get(format!("{}/v0/tokens", self.origin))
                        .headers(self.headers.clone()),
                )
                .await?,
        )
    }
    pub async fn quote(&self, mut request: Value, limits: &Limits, now: u64) -> Result<Quote> {
        require_shielded_refund(
            &self.address_network.chain(),
            request["refundTo"]
                .as_str()
                .context("missing refund binding")?,
        )?;
        request["quoteWaitingTimeMs"] = json!(QUOTE_WAITING_TIME_MS);
        let started = std::time::Instant::now();
        let response = self
            .response(
                self.wallet_http(&request)?
                    .post(format!("{}/v0/quote", self.origin))
                    .headers(self.headers.clone())
                    .json(&request),
            )
            .await
            .inspect_err(|error| {
                if let Some(minimum) = error.downcast_ref::<BridgeMinimum>() {
                    tracing::debug!(
                        swap_type = if request["swapType"] == "EXACT_INPUT" {
                            "EXACT_INPUT"
                        } else {
                            "EXACT_OUTPUT"
                        },
                        minimum_atomic = minimum.0,
                        minimum_unit = if request["swapType"] == "EXACT_INPUT" {
                            "zatoshi"
                        } else {
                            "usdc_atomic"
                        },
                        "NEAR rejected the quote below its route minimum; no funds submitted"
                    );
                }
            })?;
        let quote = self.validate_quote(
            request,
            response,
            limits,
            now.saturating_add(started.elapsed().as_secs()),
        )?;
        log_quote(&quote, "acquisition");
        Ok(quote)
    }
    /// Obtain one unsigned zero-slippage output preview used only for sizing.
    pub async fn sizing_preview(
        &self,
        mut request: Value,
        limits: &Limits,
        now: u64,
    ) -> Result<Quote> {
        ensure!(
            request["swapType"] == "EXACT_OUTPUT" && request["destinationAsset"] == USDC,
            "sizing preview requires an EXACT_OUTPUT Base USDC request"
        );
        request["dry"] = json!(true);
        request["slippageTolerance"] = json!(0);
        self.quote(request, limits, now).await
    }
    /// Obtain the executable fixed-input offer from an accepted sizing preview.
    /// Slippage is applied only to this executable offer and only once.
    pub async fn executable_quote(
        &self,
        preview: &Quote,
        limits: &Limits,
        now: u64,
        slippage: u32,
    ) -> Result<Quote> {
        let mut request = preview.request.clone();
        request["dry"] = json!(false);
        request["swapType"] = json!("EXACT_INPUT");
        request["amount"] = json!(preview.input.to_string());
        request["slippageTolerance"] = json!(slippage);
        let mut quote = self.quote(request, limits, now).await?;
        quote.sizing_preview = Some(SizingPreview {
            request: preview.request.clone(),
            response: preview.response.clone(),
        });
        self.validate_saved_quote(&quote, limits, now)
    }
    pub async fn status(&self, quote: &Quote) -> Result<SwapStatus> {
        Ok(self.status_observation(quote).await?.status)
    }
    pub async fn status_observation(&self, quote: &Quote) -> Result<StatusObservation> {
        let deposit = quote
            .deposit
            .as_deref()
            .context("dry quote has no status")?;
        let v = self
            .response(
                self.wallet_http(&quote.request)?
                    .get(format!("{}/v0/status", self.origin))
                    .headers(self.headers.clone())
                    .query(&[("depositAddress", deposit)]),
            )
            .await?;
        ensure!(
            v["quoteResponse"]["quote"]["depositAddress"].as_str() == Some(deposit),
            "status deposit mismatch"
        );
        check_echo(&quote.request, &v["quoteResponse"]["quoteRequest"], false)?;
        let status = match v["status"].as_str() {
            Some("PENDING_DEPOSIT") => SwapStatus::PendingDeposit,
            Some("KNOWN_DEPOSIT_TX") => SwapStatus::KnownDeposit,
            Some("INCOMPLETE_DEPOSIT") => SwapStatus::IncompleteDeposit,
            Some("PROCESSING") => SwapStatus::Processing,
            Some("SUCCESS") => SwapStatus::Success,
            Some("REFUNDED") => SwapStatus::Refunded,
            Some("FAILED") => SwapStatus::Failed,
            _ => SwapStatus::Unknown,
        };
        log_status(&v, status);
        Ok(StatusObservation {
            status,
            details: StatusDetails {
                refund_reason: refund_reason(&v["swapDetails"]["refundReason"]),
                deposited_zatoshi: diagnostic_atomic(&v["swapDetails"]["depositedAmount"]),
                refunded_zatoshi: diagnostic_atomic(&v["swapDetails"]["refundedAmount"]),
            },
        })
    }
}
pub fn validate_assets(v: &Value) -> Result<Assets> {
    let tokens = v.as_array().context("invalid token catalog")?;
    for (id, chain, decimals, symbol) in [(ZEC, "zec", 8, "ZEC"), (USDC, "base", 6, "USDC")] {
        let matches: Vec<_> = tokens.iter().filter(|t| t["assetId"] == id).collect();
        ensure!(matches.len() == 1, "required asset missing or ambiguous");
        let token = matches[0];
        ensure!(
            token["blockchain"] == chain
                && token["decimals"] == decimals
                && token["symbol"] == symbol,
            "asset metadata mismatch"
        );
        if chain == "base" {
            ensure!(
                token["contractAddress"]
                    .as_str()
                    .is_some_and(|a| a.eq_ignore_ascii_case(crate::payment::USDC)),
                "USDC contract mismatch"
            );
        } else {
            ensure!(
                token.get("contractAddress").is_none_or(Value::is_null),
                "ZEC must be native"
            );
        }
    }
    Ok(Assets {
        origin: ZEC.into(),
        destination: USDC.into(),
    })
}
#[allow(clippy::too_many_arguments)]
pub fn request(
    assets: &Assets,
    recipient: &str,
    refund: &str,
    amount: &str,
    confidentiality: &str,
    slippage: u32,
    deadline: u64,
    dry: bool,
) -> Result<Value> {
    request_on(
        AddressNetwork::Mainnet,
        assets,
        recipient,
        refund,
        amount,
        confidentiality,
        slippage,
        deadline,
        dry,
    )
}
#[allow(clippy::too_many_arguments)]
fn request_on(
    network: AddressNetwork,
    assets: &Assets,
    recipient: &str,
    refund: &str,
    amount: &str,
    confidentiality: &str,
    slippage: u32,
    deadline: u64,
    dry: bool,
) -> Result<Value> {
    ensure!(
        assets.origin == ZEC && assets.destination == USDC,
        "unsupported assets"
    );
    recipient
        .parse::<alloy_primitives::Address>()
        .context("invalid EVM recipient")?;
    network.refund(refund)?;
    ensure!(
        atomic(amount)? > 0
            && matches!(confidentiality, "public" | "basic" | "advanced")
            && slippage <= 10000,
        "invalid quote policy"
    );
    let deadline = chrono::DateTime::from_timestamp(i64::try_from(deadline)?, 0)
        .context("invalid deadline")?
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    Ok(
        json!({"dry":dry,"swapType":"EXACT_OUTPUT","originAsset":assets.origin,"destinationAsset":assets.destination,"depositType":"ORIGIN_CHAIN","recipientType":"DESTINATION_CHAIN","refundType":"ORIGIN_CHAIN","depositMode":"SIMPLE","amount":amount,"recipient":recipient,"refundTo":refund,"confidentiality":confidentiality,"slippageTolerance":slippage,"deadline":deadline,"quoteWaitingTimeMs":QUOTE_WAITING_TIME_MS}),
    )
}
fn atomic(s: &str) -> Result<u64> {
    ensure!(
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
        "invalid atomic amount"
    );
    Ok(s.parse()?)
}
fn timestamp(v: &Value) -> Result<u64> {
    Ok(u64::try_from(
        chrono::DateTime::parse_from_rfc3339(v.as_str().context("missing deadline")?)?.timestamp(),
    )?)
}
fn check_echo(request: &Value, echo: &Value, accepting_quote: bool) -> Result<()> {
    for (key, value) in request.as_object().context("invalid request")? {
        let matches = if key == "deadline" {
            timestamp(value)? == timestamp(&echo[key])?
        } else if key == "quoteWaitingTimeMs" {
            !accepting_quote || valid_quote_wait(&echo[key])
        } else {
            echo.get(key) == Some(value)
        };
        ensure!(matches, "quote binding mismatch: {key}");
    }
    for key in [
        "virtualChainRecipient",
        "virtualChainRefundRecipient",
        "customRecipientMsg",
    ] {
        ensure!(
            echo.get(key)
                .is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty)),
            "unsupported quote routing"
        );
    }
    // Provider-added commission metadata is retained in the raw response. It
    // cannot change the requested transfer bindings or veto later status reads.
    Ok(())
}
pub fn validate_quote(request: Value, response: Value, limits: &Limits, now: u64) -> Result<Quote> {
    validate_quote_on(AddressNetwork::Mainnet, request, response, limits, now)
}
fn validate_quote_on(
    network: AddressNetwork,
    request: Value,
    response: Value,
    limits: &Limits,
    now: u64,
) -> Result<Quote> {
    let quote = validate_quote_structure(network, request, response, now)?;
    validate_output_limit(&quote, limits)?;
    Ok(quote)
}
fn validate_quote_structure(
    network: AddressNetwork,
    request: Value,
    response: Value,
    now: u64,
) -> Result<Quote> {
    // Rebuild policy even when validating persisted data, not just fresh requests.
    let assets = Assets {
        origin: ZEC.into(),
        destination: USDC.into(),
    };
    let text = |k| request[k].as_str().context("missing quote binding");
    let mut rebuilt = request_on(
        network,
        &assets,
        text("recipient")?,
        text("refundTo")?,
        text("amount")?,
        text("confidentiality")?,
        u32::try_from(
            request["slippageTolerance"]
                .as_u64()
                .context("missing slippage")?,
        )?,
        timestamp(&request["deadline"])?,
        request["dry"].as_bool().context("missing dry flag")?,
    )?;
    let exact_input = request["swapType"] == "EXACT_INPUT";
    if exact_input {
        rebuilt["swapType"] = json!("EXACT_INPUT");
    }
    if let Some(wait) = request.get("quoteWaitingTimeMs") {
        ensure!(valid_quote_wait(wait), "invalid quote waiting time");
        rebuilt["quoteWaitingTimeMs"] = wait.clone();
    } else {
        rebuilt
            .as_object_mut()
            .expect("rebuilt quote request")
            .remove("quoteWaitingTimeMs");
    }
    ensure!(rebuilt == request, "unsupported quote request");
    check_echo(&request, &response["quoteRequest"], true)?;
    let q = &response["quote"];
    let input = atomic(q["amountIn"].as_str().context("missing input")?)?;
    let amount = atomic(text("amount")?)?;
    let target = atomic(q["amountOut"].as_str().context("missing output")?)?;
    ensure!(target > 0, "zero quote output");
    if exact_input {
        ensure!(input == amount, "quote input mismatch");
        let minimum = atomic(
            q["minAmountOut"]
                .as_str()
                .context("missing minimum output")?,
        )?;
        let slippage = request["slippageTolerance"]
            .as_u64()
            .context("missing slippage")?;
        let floor = u128::from(target) * u128::from(10000 - slippage) / 10000;
        ensure!(
            minimum > 0 && minimum <= target && u128::from(minimum) >= floor,
            "quote minimum output exceeds slippage"
        );
    } else {
        ensure!(target == amount, "quote output mismatch");
    }
    ensure!(input > 0, "zero quote input");
    ensure!(
        q.get("depositMemo").is_none_or(Value::is_null),
        "deposit memo unsupported"
    );
    let dry = request["dry"] == true;
    let deadline = if dry {
        timestamp(&request["deadline"])?
    } else {
        timestamp(&q["deadline"])?
    };
    // The provider can keep the deposit address active longer than requested.
    ensure!(deadline > now, QuoteWindowExpired);
    let deposit = if dry {
        ensure!(
            q.get("depositAddress").is_none_or(Value::is_null),
            "dry quote allocated deposit"
        );
        None
    } else {
        let address = q["depositAddress"].as_str().context("missing deposit")?;
        network.transparent(address)?;
        Some(address.into())
    };
    Ok(Quote {
        request,
        response,
        input,
        deadline,
        deposit,
        sizing_preview: None,
    })
}

/// Reserve bounds authorize nominal output sizing, not exchange pricing or a
/// maximum credit when a fixed-input executable quote improves on its preview.
fn validate_output_limit(quote: &Quote, limits: &Limits) -> Result<()> {
    if quote.request["swapType"] == "EXACT_OUTPUT" {
        ensure!(
            quote.output_atomic()? <= limits.max_output,
            super::error::FundingCondition::AmountLimit
        );
    }
    Ok(())
}

fn diagnostic_atomic(value: &Value) -> Option<u64> {
    atomic(value.as_str()?).ok()
}
pub(crate) fn diagnostic_id(value: &Value) -> Option<String> {
    uuid::Uuid::parse_str(value.as_str()?)
        .ok()
        .map(|id| id.to_string())
}
pub(crate) fn diagnostic_time(value: &Value) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}
pub(crate) fn refund_reason(value: &Value) -> Option<&'static str> {
    Some(match value.as_str()? {
        "AMOUNT_LESS_THAN_MIN_AMOUNT_OUT" => "AMOUNT_LESS_THAN_MIN_AMOUNT_OUT",
        "AMOUNT_MORE_THAN_BALANCE" => "AMOUNT_MORE_THAN_BALANCE",
        "INTENT_SUBMIT_FAILED" => "INTENT_SUBMIT_FAILED",
        "PARTIAL_DEPOSIT" => "PARTIAL_DEPOSIT",
        "CIRCUIT_BREAKER_BLOCKED" => "CIRCUIT_BREAKER_BLOCKED",
        "FEE_ESTIMATION_FAILED" => "FEE_ESTIMATION_FAILED",
        "NO_LIQUIDITY" => "NO_LIQUIDITY",
        "AMOUNT_LESS_THAN_MIN_WITHDRAWABLE" => "AMOUNT_LESS_THAN_MIN_WITHDRAWABLE",
        "INSUFFICIENT_BALANCE" => "INSUFFICIENT_BALANCE",
        "REFUND_ADD_FAILED" => "REFUND_ADD_FAILED",
        _ => "UNKNOWN",
    })
}
pub(crate) fn log_quote(quote: &Quote, stage: &'static str) {
    let response = &quote.response;
    let q = &response["quote"];
    let age = timestamp(&response["timestamp"]).ok().map(|time| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|now| now.as_secs().saturating_sub(time))
            .unwrap_or(0)
    });
    tracing::debug!(
        stage,
        correlation_id = ?diagnostic_id(&response["correlationId"]),
        provider_timestamp = ?diagnostic_time(&response["timestamp"]),
        requested_deadline = ?diagnostic_time(&quote.request["deadline"]),
        provider_deadline = ?diagnostic_time(&q["deadline"]),
        inactive_at = ?diagnostic_time(&q["timeWhenInactive"]),
        refund_fee_zatoshi = ?diagnostic_atomic(&q["refundFee"]),
        withdrawal_fee_usdc_atomic = ?diagnostic_atomic(&q["withdrawFee"]),
        quote_age_seconds = ?age,
        swap_type = if quote.request["swapType"] == "EXACT_INPUT" {"EXACT_INPUT"} else {"EXACT_OUTPUT"},
        dry = quote.request["dry"] == true,
        input_zatoshi = quote.input,
        output_usdc_atomic = ?diagnostic_atomic(&q["amountOut"]),
        minimum_output_usdc_atomic = ?diagnostic_atomic(&q["minAmountOut"]),
        slippage_bps = ?quote.request["slippageTolerance"].as_u64(),
        estimated_seconds = ?q["timeEstimate"].as_u64(),
        "NEAR quote response validated"
    );
}
fn log_status(response: &Value, status: SwapStatus) {
    let details = &response["swapDetails"];
    tracing::debug!(
        near_status = ?status,
        correlation_id = ?diagnostic_id(&response["quoteResponse"]["correlationId"]),
        provider_updated_at = ?diagnostic_time(&response["updatedAt"]),
        refund_reason = ?refund_reason(&details["refundReason"]),
        deposited_zatoshi = ?diagnostic_atomic(&details["depositedAmount"]),
        refunded_zatoshi = ?diagnostic_atomic(&details["refundedAmount"]),
        "NEAR provider status and refund diagnostics validated"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_socks as socks;

    // Public abandon...about BIP39 mnemonic, account 0/address 1. The current
    // unified-address encoding retains both Orchard and Sapling refund receivers.

    #[tokio::test]
    async fn direct_near_timeouts_log_debug_without_private_url() {
        if crate::test_log_capture::run_in_child(
            "rotation::near::tests::direct_near_timeouts_log_debug_without_private_url",
        ) {
            return;
        }
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tracing::instrument::WithSubscriber;
        for body in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!(
                "http://{}/PRIVATE_PATH?key=PRIVATE_KEY",
                listener.local_addr().unwrap()
            );
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                if body {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n{")
                        .await
                        .unwrap();
                }
                std::future::pending::<()>().await;
            });
            let client = NearClient::test_at(&url).unwrap();
            let http =
                crate::network::discovery(&url, std::time::Duration::from_millis(100)).unwrap();
            let logs = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(logs.reopen().unwrap())
                .finish();
            let result = client
                .response(http.get(&url))
                .with_subscriber(subscriber)
                .await;
            let expected = if body {
                "near_response_failed: timeout"
            } else {
                "near_unavailable: timeout"
            };
            assert!(result.unwrap_err().to_string().contains(expected));
            let text = std::fs::read_to_string(logs.path()).unwrap();
            let stage = if body {
                "near_response_body"
            } else {
                "near_response_headers"
            };
            let event = text.lines().find(|line| line.contains(stage)).unwrap();
            assert!(
                event.contains("DEBUG") && event.contains("read_inactivity"),
                "{text}"
            );
            assert!(
                !text.contains("WARN") && !text.contains("PRIVATE_"),
                "{text}"
            );
            server.abort();
        }
    }

    #[cfg(feature = "zcash-testutils")]
    #[test]
    fn synthetic_address_codec_is_scoped_to_its_test_client() {
        let assets = Assets {
            origin: ZEC.into(),
            destination: USDC.into(),
        };
        let synthetic = NearClient::synthetic_at("http://127.0.0.1:1").unwrap();
        let ordinary = NearClient::test_at("http://127.0.0.1:1").unwrap();
        let recipient = "0x0000000000000000000000000000000000000003";
        let refund =
            test_shielded_refund(&crate::rotation::store::TreasuryNetwork::Synthetic.chain());
        let request = synthetic
            .request(
                &assets,
                recipient,
                &refund,
                "5000000",
                "public",
                100,
                2_000_007_200,
                false,
            )
            .unwrap();
        assert!(
            ordinary
                .request(
                    &assets,
                    recipient,
                    &refund,
                    "5000000",
                    "public",
                    100,
                    2_000_007_200,
                    false
                )
                .is_err()
        );
        assert!(
            super::request(
                &assets,
                recipient,
                &refund,
                "5000000",
                "public",
                100,
                2_000_007_200,
                false
            )
            .is_err()
        );
        let response = json!({"quoteRequest":request,"quote":{"amountIn":"50000","amountOut":"5000000","amountInUsd":"5","depositAddress":"t2RnBRiqrN1nW4ecZs1Fj3WWjNdnSs4kiX8","deadline":request["deadline"]}});
        let limits = Limits {
            max_output: 5_000_000,
        };
        synthetic
            .validate_quote(request.clone(), response.clone(), &limits, 2_000_000_000)
            .unwrap();
        assert!(
            ordinary
                .validate_quote(request.clone(), response.clone(), &limits, 2_000_000_000)
                .is_err()
        );
        assert!(validate_quote(request, response, &limits, 2_000_000_000).is_err());
        let address = zcash_keys::address::Address::decode(
            &zcash_protocol::consensus::Network::MainNetwork,
            PUBLIC_REFUND_UA,
        )
        .unwrap();
        let regtest = address.encode(&crate::rotation::store::TreasuryNetwork::Synthetic.chain());
        let testnet = address.encode(&zcash_protocol::consensus::Network::TestNetwork);
        for (client, refund, accepted) in [
            (&synthetic, regtest.as_str(), true),
            (&synthetic, testnet.as_str(), false),
            (&ordinary, regtest.as_str(), false),
        ] {
            assert_eq!(
                client
                    .request(
                        &assets,
                        recipient,
                        refund,
                        "5000000",
                        "public",
                        100,
                        2_000_007_200,
                        false,
                    )
                    .is_ok(),
                accepted,
            );
        }
    }

    #[test]
    fn near_requests_use_recipient_and_discovery_isolation() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "rotation::near::tests::proxied_near_child",
            ])
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "*")
            .output()
            .unwrap();
        crate::exact::assert_passed(&output);
    }

    #[tokio::test]
    #[ignore = "isolated process network policy; exercised by parent test"]
    async fn proxied_near_child() {
        use crate::network::{IsolationId, Mode, NetworkPolicy};
        let (request, mut response, limits) = fixture(false);
        response["quoteRequest"]["appFees"] = json!([
            {"recipient":"changed-collector", "fee":0.5, "limitOrderId":"provider-order"},
            {"recipient":"another-collector", "fee":1000000}
        ]);
        response["quoteRequest"]["rebates"] = json!({"provider":"metadata"});
        let quote_response = response.clone();
        let mut status_response = json!({"status":"SUCCESS", "quoteResponse":response});
        status_response["quoteResponse"]["quoteRequest"]["appFees"] = json!("unavailable report");
        status_response["quoteResponse"]["quoteRequest"]["rebates"] = Value::Null;
        let app = axum::Router::new()
            .route(
                "/v0/tokens",
                axum::routing::get(|| async {
                    axum::Json(
                        serde_json::from_str::<Value>(include_str!(
                            "../../tests/fixtures/near/tokens.json"
                        ))
                        .unwrap(),
                    )
                }),
            )
            .route(
                "/v0/quote",
                axum::routing::post(move || {
                    let v = quote_response.clone();
                    async move { axum::Json(v) }
                }),
            )
            .route(
                "/v0/status",
                axum::routing::get(move || {
                    let v = status_response.clone();
                    async move { axum::Json(v) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = socks::Socks::start(
            std::collections::BTreeMap::from([(
                "near.invalid".into(),
                listener.local_addr().unwrap(),
            )]),
            socks::Fault::None,
        )
        .await;
        crate::network::install(NetworkPolicy {
            mode: Mode::Tor,
            socks_endpoint: Some(proxy.address.into()),
            ..Default::default()
        })
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = NearClient::at("http://near.invalid", None, None).unwrap();
        client
            .assets(request["recipient"].as_str().unwrap())
            .await
            .unwrap();
        let quote = client
            .quote(request.clone(), &limits, 2_000_000_000)
            .await
            .unwrap();
        assert_eq!(client.status(&quote).await.unwrap(), SwapStatus::Success);
        // Reconstruct the client and quote as recovery does; recipient identity must persist.
        let recovered: Quote =
            serde_json::from_value(serde_json::to_value(&quote).unwrap()).unwrap();
        assert_eq!(
            NearClient::at("http://near.invalid", None, None)
                .unwrap()
                .status(&recovered)
                .await
                .unwrap(),
            SwapStatus::Success
        );
        let records = proxy.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        for (record, id) in records
            .iter()
            .zip([IsolationId::evm(request["recipient"].as_str().unwrap()).unwrap()])
        {
            assert_eq!(record.password, crate::network::global().credentials(&id).1);
            assert_eq!(record.address_type, 3);
        }
        server.abort();
    }
    fn fixture(dry: bool) -> (Value, Value, Limits) {
        let assets = validate_assets(
            &serde_json::from_str(include_str!("../../tests/fixtures/near/tokens.json")).unwrap(),
        )
        .unwrap();
        let request = request(
            &assets,
            "0x0000000000000000000000000000000000000001",
            PUBLIC_REFUND_UA,
            "5000000",
            "basic",
            100,
            2_000_001_000,
            dry,
        )
        .unwrap();
        let mut response = json!({"quoteRequest":request,"quote":{"amountIn":"100000","amountOut":"5000000","amountInUsd":"5.25"}});
        if !dry {
            response["quote"]["depositAddress"] = json!("t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F");
            response["quote"]["deadline"] = request["deadline"].clone();
        }
        (
            request,
            response,
            Limits {
                max_output: u64::MAX,
            },
        )
    }

    fn input_fixture() -> (Quote, Limits) {
        let (mut request, mut response, mut limits) = fixture(true);
        request["slippageTolerance"] = json!(0);
        response["quoteRequest"] = request.clone();
        limits.max_output = 5_000_000;
        let preview = SizingPreview {
            request: request.clone(),
            response,
        };
        request["swapType"] = json!("EXACT_INPUT");
        request["dry"] = json!(false);
        request["amount"] = json!("100000");
        request["slippageTolerance"] = json!(250);
        let response = json!({"quoteRequest":request,"quote":{
            "amountIn":"100000","amountOut":"5000000","minAmountOut":"4875000",
            "amountInUsd":"5.25","depositAddress":"t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F",
            "deadline":request["deadline"]}});
        let mut quote = validate_quote(request, response, &limits, 2_000_000_000).unwrap();
        quote.sizing_preview = Some(preview);
        (quote, limits)
    }

    #[test]
    fn input_quotes_preserve_sizing_and_apply_slippage_once() {
        let client = NearClient::new(None).unwrap();
        let (quote, limits) = input_fixture();
        let checked = client
            .validate_saved_quote(&quote, &limits, 2_000_000_000)
            .unwrap();
        assert_eq!(checked.output_atomic().unwrap(), 5_000_000);
        assert_eq!(checked.sizing_output_atomic().unwrap(), 5_000_000);
        assert_eq!(checked.input, 100000);
        let mut better = quote.clone();
        better.response["quote"]["amountOut"] = json!("6000000");
        better.response["quote"]["minAmountOut"] = json!("5850000");
        assert!(
            client
                .validate_saved_quote(&better, &limits, 2_000_000_000)
                .is_ok(),
            "more USDC for the same authorized ZEC does not exceed sizing authority"
        );
        for (pointer, value) in [
            ("/response/quote/amountIn", json!("100001")),
            ("/response/quote/minAmountOut", json!("4874999")),
            ("/response/quote/minAmountOut", json!("5000001")),
            ("/response/quote/minAmountOut", Value::Null),
            ("/sizing_preview/request/amount", json!("6000000")),
            ("/sizing_preview/request/slippageTolerance", json!(250)),
        ] {
            let mut bad = serde_json::to_value(&quote).unwrap();
            *bad.pointer_mut(pointer).unwrap() = value;
            let bad = serde_json::from_value(bad).unwrap();
            assert!(
                client
                    .validate_saved_quote(&bad, &limits, 2_000_000_000)
                    .is_err(),
                "{pointer}"
            );
        }
        let mut missing = quote;
        missing.sizing_preview = None;
        assert!(
            client
                .validate_saved_quote(&missing, &limits, 2_000_000_000)
                .is_err()
        );
    }

    #[test]
    fn full_percentage_slippage_preserves_quote_and_saved_floor_bindings() {
        let client = NearClient::new(None).unwrap();
        for (slippage, minimum) in [
            (0, 5_000_000u64),
            (1001, 4_499_500),
            (2500, 3_750_000),
            (10000, 1),
        ] {
            let (mut request, mut response, limits) = fixture(false);
            request["slippageTolerance"] = json!(slippage);
            response["quoteRequest"] = request.clone();
            let output = validate_quote(request, response, &limits, 2_000_000_000).unwrap();
            client
                .validate_saved_quote(&output, &limits, 2_000_000_000)
                .unwrap();

            let (mut input, limits) = input_fixture();
            input.request["slippageTolerance"] = json!(slippage);
            input.response["quoteRequest"] = input.request.clone();
            input.response["quote"]["minAmountOut"] = json!(minimum.to_string());
            client
                .validate_saved_quote(&input, &limits, 2_000_000_000)
                .unwrap();
            input.response["quote"]["minAmountOut"] = json!((minimum - 1).to_string());
            assert!(
                client
                    .validate_saved_quote(&input, &limits, 2_000_000_000)
                    .is_err()
            );
            input.response["quote"]["minAmountOut"] = json!(minimum.to_string());
            input.response["quoteRequest"]["slippageTolerance"] = json!(slippage + 1);
            assert!(
                client
                    .validate_saved_quote(&input, &limits, 2_000_000_000)
                    .is_err()
            );
        }
        let (mut input, limits) = input_fixture();
        input.request["slippageTolerance"] = json!(10001);
        input.response["quoteRequest"] = input.request.clone();
        assert!(
            client
                .validate_saved_quote(&input, &limits, 2_000_000_000)
                .is_err()
        );
    }

    #[test]
    fn sizing_preview_does_not_extend_or_shorten_executable_authority() {
        let client = NearClient::new(None).unwrap();
        let (mut quote, limits) = input_fixture();
        let extended = 2_000_002_000;
        quote.response["quote"]["deadline"] = json!(
            chrono::DateTime::from_timestamp(extended, 0)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        );
        quote.deadline = extended as u64;
        assert!(
            client
                .validate_saved_quote(&quote, &limits, 2_000_001_500)
                .is_ok()
        );
        assert!(
            client
                .validate_saved_quote(&quote, &limits, extended as u64)
                .is_err()
        );
        let (request, response, limits) = fixture(false);
        let old = validate_quote(request, response, &limits, 2_000_000_000).unwrap();
        let value = serde_json::to_value(&old).unwrap();
        assert!(value.get("sizing_preview").is_none());
        let recovered: Quote = serde_json::from_value(value).unwrap();
        let checked = client
            .validate_saved_quote(&recovered, &limits, 2_000_000_000)
            .unwrap();
        assert_eq!(checked.request["slippageTolerance"], 100);
        assert_eq!(checked.request["swapType"], "EXACT_OUTPUT");
    }

    #[tokio::test]
    async fn sizing_preview_rejects_non_output_or_non_usdc_requests_before_io() {
        let client = NearClient::test_at("http://127.0.0.1:1").unwrap();
        let (mut request, _, limits) = fixture(true);
        request["swapType"] = json!("EXACT_INPUT");
        let error = client
            .sizing_preview(request, &limits, 2_000_000_000)
            .await
            .err()
            .expect("sizing preview must reject a non-output request");
        assert!(error.to_string().contains("sizing preview requires"));
        let (mut request, _, limits) = fixture(true);
        request["destinationAsset"] = json!("nep141:other");
        assert!(
            client
                .sizing_preview(request, &limits, 2_000_000_000)
                .await
                .is_err()
        );
    }

    #[test]
    fn provider_usd_metadata_does_not_gate_quotes_or_saved_work() {
        let client = NearClient::new(None).unwrap();
        for metadata in [
            Some(json!(
                "100000000000000000000000000000000000000000.1234567890123456789"
            )),
            Some(json!("unavailable report")),
            Some(json!({"unknown":"valuation representation"})),
            Some(Value::Null),
            None,
        ] {
            for dry in [true, false] {
                let (request, mut response, limits) = fixture(dry);
                let output = response["quote"].as_object_mut().unwrap();
                output.remove("amountInUsd");
                if let Some(value) = &metadata {
                    output.insert("amountInUsd".into(), value.clone());
                }
                let quote =
                    validate_quote(request, response.clone(), &limits, 2_000_000_000).unwrap();
                assert_eq!(quote.response, response);
            }
            let (mut quote, limits) = input_fixture();
            for response in [
                &mut quote.response,
                &mut quote.sizing_preview.as_mut().unwrap().response,
            ] {
                let output = response["quote"].as_object_mut().unwrap();
                output.remove("amountInUsd");
                if let Some(value) = &metadata {
                    output.insert("amountInUsd".into(), value.clone());
                }
            }
            let saved: Quote =
                serde_json::from_slice(&serde_json::to_vec(&quote).unwrap()).unwrap();
            let checked = client
                .validate_saved_quote(&saved, &limits, 2_000_000_000)
                .unwrap();
            assert_eq!(checked.response, quote.response);
            assert_eq!(
                checked.sizing_preview.unwrap().response,
                quote.sizing_preview.unwrap().response
            );
        }
    }

    #[test]
    fn quote_wait_is_checked_at_acceptance_and_preserves_legacy_saved_quotes() {
        let client = NearClient::new(None).unwrap();
        let (mut quote, limits) = input_fixture();
        let now = 2_000_000_000;
        quote.response["quoteRequest"]["quoteWaitingTimeMs"] = json!(3000.0);
        client.validate_saved_quote(&quote, &limits, now).unwrap();
        quote.response["quoteRequest"]["quoteWaitingTimeMs"] = json!(0);
        assert!(client.validate_saved_quote(&quote, &limits, now).is_err());
        assert!(check_echo(&quote.request, &quote.response["quoteRequest"], false).is_ok());

        let preview = quote.sizing_preview.as_mut().unwrap();
        for (request, response) in [
            (&mut quote.request, &mut quote.response),
            (&mut preview.request, &mut preview.response),
        ] {
            request
                .as_object_mut()
                .unwrap()
                .remove("quoteWaitingTimeMs");
            response["quoteRequest"]
                .as_object_mut()
                .unwrap()
                .remove("quoteWaitingTimeMs");
        }
        client.validate_saved_quote(&quote, &limits, now).unwrap();
        quote.request["quoteWaitingTimeMs"] = json!(3000);
        quote.response["quoteRequest"]["quoteWaitingTimeMs"] = json!(3000.0);
        client.validate_saved_quote(&quote, &limits, now).unwrap();
    }

    #[test]
    fn commission_metadata_is_advisory_across_quote_persistence() {
        let client = NearClient::new(None).unwrap();
        for metadata in [
            json!([
                {"recipient":"changed-collector", "fee":0.5, "limitOrderId":"provider-order"},
                {"recipient":"another-collector", "fee":1000000}
            ]),
            json!({"unknown":"fee representation"}),
            json!("unavailable report"),
            Value::Null,
        ] {
            let (mut quote, limits) = input_fixture();
            quote.response["quoteRequest"]["appFees"] = metadata.clone();
            quote.response["quoteRequest"]["rebates"] = metadata.clone();
            quote.response["quoteRequest"]["futureFeeMetadata"] = metadata.clone();
            quote.sizing_preview.as_mut().unwrap().response["quoteRequest"]["appFees"] =
                metadata.clone();
            quote.sizing_preview.as_mut().unwrap().response["quoteRequest"]["rebates"] = metadata;
            validate_quote(
                quote.request.clone(),
                quote.response.clone(),
                &limits,
                2_000_000_000,
            )
            .unwrap();
            let saved: Quote =
                serde_json::from_slice(&serde_json::to_vec(&quote).unwrap()).unwrap();
            let checked = client
                .validate_saved_quote(&saved, &limits, 2_000_000_000)
                .unwrap();
            assert_eq!(checked.response, quote.response);
            for (pointer, value) in [
                ("/quoteRequest/recipient", json!("changed-recipient")),
                ("/quoteRequest/refundTo", json!("changed-refund")),
                ("/quoteRequest/slippageTolerance", json!(1000)),
                ("/quote/amountIn", json!("100001")),
                (
                    "/quoteRequest/virtualChainRecipient",
                    json!("alternate-recipient"),
                ),
                (
                    "/quoteRequest/virtualChainRefundRecipient",
                    json!("alternate-refund"),
                ),
                (
                    "/quoteRequest/customRecipientMsg",
                    json!("alternate-message"),
                ),
            ] {
                let mut changed = saved.clone();
                let (parent, key) = pointer.rsplit_once('/').unwrap();
                changed.response.pointer_mut(parent).unwrap()[key] = value;
                assert!(
                    client
                        .validate_saved_quote(&changed, &limits, 2_000_000_000)
                        .is_err(),
                    "{pointer}"
                );
            }
        }
    }

    #[test]
    fn optional_diagnostics_are_typed_and_cannot_change_quote_authority() {
        let (mut quote, limits) = input_fixture();
        quote.response["correlationId"] = json!("PRIVATE_PROVIDER_TEXT");
        quote.response["timestamp"] = json!("PRIVATE_PROVIDER_TEXT");
        quote.response["quote"]["timeEstimate"] = json!("PRIVATE_PROVIDER_TEXT");
        assert!(
            NearClient::new(None)
                .unwrap()
                .validate_saved_quote(&quote, &limits, 2_000_000_000)
                .is_ok()
        );
        assert!(diagnostic_id(&quote.response["correlationId"]).is_none());
        assert!(diagnostic_time(&quote.response["timestamp"]).is_none());
        assert!(diagnostic_atomic(&json!("PRIVATE_PROVIDER_TEXT")).is_none());
        assert_eq!(
            refund_reason(&json!("PRIVATE_PROVIDER_TEXT")),
            Some("UNKNOWN")
        );
        assert_eq!(refund_reason(&json!("NO_LIQUIDITY")), Some("NO_LIQUIDITY"));
        assert_eq!(refund_reason(&Value::Null), None);
    }

    #[test]
    fn provider_diagnostics_log_safe_refund_codes_without_provider_prose() {
        if crate::test_log_capture::run_in_child(
            "rotation::near::tests::provider_diagnostics_log_safe_refund_codes_without_provider_prose",
        ) {
            return;
        }
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.reopen().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let (mut quote, _) = input_fixture();
            quote.response["correlationId"] = json!("PRIVATE_PROVIDER_TEXT");
            quote.response["timestamp"] = json!("PRIVATE_PROVIDER_TEXT");
            quote.response["quote"]["timeEstimate"] = json!("PRIVATE_PROVIDER_TEXT");
            log_quote(&quote, "acquisition");
            let mut response = json!({"updatedAt":"PRIVATE_PROVIDER_TEXT","swapDetails":{
                "refundReason":"NO_LIQUIDITY","refundedAmount":"321000","depositedAmount":"321000",
                "refundAddress":"PRIVATE_PROVIDER_ADDRESS","refundTx":"PRIVATE_PROVIDER_TEXT"}});
            log_status(&response, SwapStatus::Refunded);
            response["swapDetails"]["refundReason"] = json!("PRIVATE_PROVIDER_TEXT");
            log_status(&response, SwapStatus::Refunded);
        });
        let text = std::fs::read_to_string(logs.path()).unwrap();
        assert!(text.contains("NO_LIQUIDITY"));
        assert!(text.contains("UNKNOWN"));
        assert!(text.contains("321000"));
        assert!(!text.contains("PRIVATE_PROVIDER"));
        assert!(!text.contains("t1XVX"));
        assert!(!text.contains(" WARN ") && !text.contains(" ERROR "));
    }

    #[tokio::test]
    async fn input_quote_sizes_each_offer_from_an_unbuffered_provider_preview() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = seen.clone();
        let app = axum::Router::new().route(
            "/v0/quote",
            axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
                requests.lock().unwrap().push(request.clone());
                async move {
                    let mut response = json!({"quoteRequest":request,"quote":{
                        "amountIn":"321000","amountOut":request["amount"],"amountInUsd":"5.0"}});
                    if request["dry"] == false {
                        response["quote"]["amountOut"] = json!("4990000");
                        response["quote"]["minAmountOut"] = json!("4865250");
                        response["quote"]["depositAddress"] =
                            json!("t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F");
                        response["quote"]["deadline"] = request["deadline"].clone();
                    }
                    axum::Json(response)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client =
            NearClient::test_at(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (request, _, limits) = fixture(false);
        let preview = client
            .sizing_preview(request, &limits, 2_000_000_000)
            .await
            .unwrap();
        let quote = client
            .executable_quote(&preview, &limits, 2_000_000_000, 250)
            .await
            .unwrap();
        assert_eq!(quote.input, 321000);
        assert_eq!(quote.output_atomic().unwrap(), 4990000);
        assert_eq!(quote.sizing_output_atomic().unwrap(), 5000000);
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(request["quoteWaitingTimeMs"], 3000);
        }
        assert_eq!(requests[0]["swapType"], "EXACT_OUTPUT");
        assert_eq!(requests[0]["dry"], true);
        assert_eq!(requests[0]["amount"], "5000000");
        assert_eq!(requests[0]["slippageTolerance"], 0);
        assert_eq!(requests[1]["swapType"], "EXACT_INPUT");
        assert_eq!(requests[1]["dry"], false);
        assert_eq!(requests[1]["amount"], "321000");
        assert_eq!(requests[1]["slippageTolerance"], 250);
        server.abort();
    }

    #[tokio::test]
    async fn input_minimum_rejection_never_reinterprets_zatoshi_as_a_usdc_target() {
        if crate::test_log_capture::run_in_child(
            "rotation::near::tests::input_minimum_rejection_never_reinterprets_zatoshi_as_a_usdc_target",
        ) {
            return;
        }
        use tracing::instrument::WithSubscriber;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = seen.clone();
        let app = axum::Router::new().route(
            "/v0/quote",
            axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
                requests.lock().unwrap().push(request.clone());
                async move {
                    if request["swapType"] == "EXACT_INPUT" {
                        return (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(json!({
                                "message":"Amount is too low for bridge, try at least 400000",
                                "detail":"PRIVATE_PROVIDER_TEXT"
                            })),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({"quoteRequest":request,"quote":{
                            "amountIn":"321000","amountOut":request["amount"],"amountInUsd":"5.0"
                        }})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client =
            NearClient::test_at(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.reopen().unwrap())
            .finish();
        let (request, _, limits) = fixture(false);
        let preview = client
            .sizing_preview(request, &limits, 2_000_000_000)
            .await
            .unwrap();
        let error = client
            .executable_quote(&preview, &limits, 2_000_000_000, 250)
            .with_subscriber(subscriber)
            .await
            .err()
            .unwrap();
        assert_eq!(error.downcast_ref::<BridgeMinimum>().unwrap().0, 400000);
        assert!(!error.to_string().contains("output"));
        let requests = seen.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "a rejected input offer cannot retry with a new USDC amount or allocate another deposit"
        );
        assert_eq!(requests[0]["dry"], true);
        assert_eq!(requests[0]["amount"], "5000000");
        assert_eq!(requests[1]["amount"], "321000");
        assert_eq!(requests[1]["swapType"], "EXACT_INPUT");
        let text = std::fs::read_to_string(logs.path()).unwrap();
        assert!(
            text.contains("EXACT_INPUT") && text.contains("zatoshi") && text.contains("400000")
        );
        assert!(text.contains("no funds submitted"));
        assert!(!text.contains("PRIVATE_PROVIDER_TEXT"));
        assert!(!text.contains(" WARN ") && !text.contains(" ERROR "));
        server.abort();
    }

    #[test]
    fn refund_receivers_preserve_exact_quote_binding_and_transparent_deposits() {
        use zcash_keys::address::{Address, UnifiedAddress};
        use zcash_protocol::consensus::Network::{MainNetwork, TestNetwork};
        let shielded = PUBLIC_REFUND_UA;
        let Address::Unified(ua) = Address::decode(&MainNetwork, shielded).unwrap() else {
            panic!("public unified fixture")
        };
        assert!(ua.orchard().is_some() && ua.sapling().is_some());
        let orchard_only =
            UnifiedAddress::from_receivers(ua.orchard().cloned(), None, None, None, None)
                .unwrap()
                .encode(&MainNetwork);
        let transparent = "t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F";
        let Address::Transparent(t) = Address::decode(&MainNetwork, transparent).unwrap() else {
            panic!("public transparent fixture")
        };
        let mixed_orchard =
            UnifiedAddress::from_receivers(ua.orchard().cloned(), None, Some(t), None, None)
                .unwrap()
                .encode(&MainNetwork);
        let mixed_sapling =
            UnifiedAddress::from_receivers(None, ua.sapling().cloned(), Some(t), None, None)
                .unwrap()
                .encode(&MainNetwork);
        for mixed in [&mixed_orchard, &mixed_sapling] {
            let Address::Unified(decoded) = Address::decode(&MainNetwork, mixed).unwrap() else {
                panic!("mixed unified fixture")
            };
            assert_eq!(
                decoded.transparent(),
                Some(&zcash_keys::address::TransparentReceiver::Legacy(t))
            );
        }
        for refund in [orchard_only.as_str(), shielded] {
            let (mut request, mut response, limits) = fixture(false);
            request["refundTo"] = json!(refund);
            response["quoteRequest"] = request.clone();
            let quote =
                validate_quote(request.clone(), response.clone(), &limits, 2_000_000_000).unwrap();
            assert_eq!(quote.request, request);
            let mut mismatched = response.clone();
            mismatched["quoteRequest"]["refundTo"] = json!("different refund");
            assert!(validate_quote(request.clone(), mismatched, &limits, 2_000_000_000).is_err());
            response["quote"]["depositAddress"] = json!(shielded);
            assert!(validate_quote(request, response, &limits, 2_000_000_000).is_err());
        }
        for refund in [transparent, mixed_orchard.as_str(), mixed_sapling.as_str()] {
            let (mut request, mut response, limits) = fixture(false);
            request["refundTo"] = json!(refund);
            response["quoteRequest"] = request.clone();
            assert!(
                validate_quote(request.clone(), response.clone(), &limits, 2_000_000_000).is_err()
            );
            let stored = Quote {
                request,
                response,
                sizing_preview: None,
                input: 100_000,
                deadline: 2_000_001_000,
                deposit: Some(transparent.into()),
            };
            let decoded: Quote =
                serde_json::from_slice(&serde_json::to_vec(&stored).unwrap()).unwrap();
            assert_eq!(decoded.request["refundTo"], refund);
        }
        let sapling_only =
            UnifiedAddress::from_receivers(None, ua.sapling().cloned(), None, None, None)
                .unwrap()
                .encode(&MainNetwork);
        for unsupported in [
            ua.encode(&TestNetwork),
            Address::Sapling(Box::new(ua.sapling().cloned().unwrap())).encode(&MainNetwork),
            sapling_only,
            "invalid".into(),
        ] {
            let (mut request, mut response, limits) = fixture(false);
            request["refundTo"] = json!(unsupported);
            response["quoteRequest"] = request.clone();
            assert!(validate_quote(request, response, &limits, 2_000_000_000).is_err());
        }
    }
    #[tokio::test]
    async fn transparent_refunds_fail_before_new_quote_http() {
        let client = NearClient::test_at("http://127.0.0.1:1").unwrap();
        let (mut request, _, limits) = fixture(false);
        request["refundTo"] = json!("t1XVXWCvpMgBvUaed4XDqWtgQgJSu1Ghz7F");
        assert!(
            client
                .quote(request, &limits, 2_000_000_000)
                .await
                .err()
                .expect("transparent refund must fail before HTTP")
                .to_string()
                .contains("shielded-only")
        );
    }

    #[test]
    fn quotes_fail_closed_on_route_and_binding_changes() {
        for dry in [true, false] {
            let (request, response, limits) = fixture(dry);
            let quote =
                validate_quote(request.clone(), response.clone(), &limits, 2_000_000_000).unwrap();
            assert_eq!(quote.input, 100000);
            for (pointer, value) in [
                ("/quoteRequest/confidentiality", json!("none")),
                (
                    "/quoteRequest/recipient",
                    json!("0x0000000000000000000000000000000000000002"),
                ),
                ("/quoteRequest/refundTo", json!("other")),
                ("/quote/amountOut", json!("4999999")),
            ] {
                let mut bad = response.clone();
                *bad.pointer_mut(pointer).unwrap() = value;
                assert!(
                    validate_quote(request.clone(), bad, &limits, 2_000_000_000).is_err(),
                    "{pointer}"
                );
            }
            let mut bad = response.clone();
            bad["quote"]["depositMemo"] = json!("1");
            assert!(validate_quote(request.clone(), bad, &limits, 2_000_000_000).is_err());
            assert!(validate_quote(request, response, &limits, 2_000_001_000).is_err());
        }
    }
    #[test]
    fn captured_public_quote_accepts_normalization_but_preserves_policy() {
        let response: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/near/public-quote.json"))
                .unwrap();
        let assets = Assets {
            origin: ZEC.into(),
            destination: USDC.into(),
        };
        let echo = &response["quoteRequest"];
        let deadline = timestamp(&echo["deadline"]).unwrap();
        let mut req = request(
            &assets,
            echo["recipient"].as_str().unwrap(),
            echo["refundTo"].as_str().unwrap(),
            "5000000",
            "public",
            100,
            deadline,
            false,
        )
        .unwrap();
        req.as_object_mut().unwrap().remove("quoteWaitingTimeMs");
        assert!(req.get("appFees").is_none());
        let limits = Limits {
            max_output: u64::MAX,
        };
        let quote =
            validate_quote(req.clone(), response.clone(), &limits, deadline - 1800).unwrap();
        assert_eq!(
            quote.deadline,
            timestamp(&response["quote"]["deadline"]).unwrap()
        );
        assert!(quote.deadline > deadline); // Returned preference may be longer.
        assert_eq!(quote.input, 369795);
        for (pointer, value) in [
            ("/quoteRequest/confidentiality", json!("basic")),
            ("/quoteRequest/deadline", json!("2099-01-01T00:00:00Z")),
        ] {
            let mut bad = response.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert!(
                validate_quote(req.clone(), bad, &limits, deadline - 1800).is_err(),
                "{pointer}"
            );
        }
        let mut confidential = req.clone();
        confidential["confidentiality"] = json!("basic");
        assert!(validate_quote(confidential, response, &limits, deadline - 1800).is_err());
    }
    #[tokio::test]
    async fn auth_errors_are_sanitized_and_redirects_are_not_followed() {
        let app = axum::Router::new()
            .route(
                "/v0/quote",
                axum::routing::post(|| async {
                    (
                        axum::http::StatusCode::UNAUTHORIZED,
                        "DUMMY_NEAR_KEY DUMMY_NEAR_SESSION DUMMY_UPSTREAM_DETAIL",
                    )
                }),
            )
            .route(
                "/v0/tokens",
                axum::routing::get(|| async {
                    axum::response::Redirect::temporary("http://127.0.0.1:1/credential-leak")
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = NearClient::at(
            &format!("http://{}", listener.local_addr().unwrap()),
            Some("DUMMY_NEAR_KEY"),
            Some("DUMMY_NEAR_SESSION"),
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (request, _, limits) = fixture(true);
        assert_eq!(
            client
                .quote(request, &limits, 2_000_000_000)
                .await
                .err()
                .unwrap()
                .to_string(),
            "near_http_401"
        );
        assert_eq!(
            client
                .assets("0x0000000000000000000000000000000000000001")
                .await
                .err()
                .unwrap()
                .to_string(),
            "near_http_307"
        );
        server.abort();
    }
    #[test]
    fn ambiguous_bridge_responses_cannot_set_quote_terms() {
        for response in [
            r#"{"quote":{"depositAddress":"a","depositAddress":"b"}}"#,
            r#"{"quoteWaitingTimeMs":3000.00000000000000001}"#,
        ] {
            assert!(NearClient::decode_response(200, response.as_bytes()).is_err());
        }
        let failure = NearClient::decode_response(
            400,
            br#"{"message":"","message":"Amount is too low for bridge, try at least 2100000"}"#,
        )
        .unwrap_err();
        assert!(failure.is::<HttpStatus>());
    }

    #[test]
    fn bridge_minimum_parser_accepts_only_positive_atomic_decimal_messages() {
        for text in [
            "0",
            "-1",
            "1.2",
            "+1",
            "1 trailing",
            "18446744073709551616",
            "",
        ] {
            assert_eq!(
                bridge_minimum(
                    &json!({"message":format!("Amount is too low for bridge, try at least {text}")})
                ),
                None
            );
        }
        assert_eq!(
            bridge_minimum(
                &json!({"message":"Amount is too low for bridge, try at least 2100000"})
            ),
            Some(2100000)
        );
    }
    #[tokio::test]
    async fn sizing_preview_surfaces_a_bridge_minimum_without_retrying() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let app = axum::Router::new().route(
            "/v0/quote",
            axum::routing::post(move |axum::Json(_req): axum::Json<Value>| {
                seen.fetch_add(1, Ordering::SeqCst);
                async move {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({
                            "message":"Amount is too low for bridge, try at least 6000000"
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = NearClient::at(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (request, _, limits) = fixture(true);
        let error = client
            .sizing_preview(request, &limits, 2_000_000_000)
            .await
            .err()
            .unwrap();
        assert_eq!(error.downcast_ref::<BridgeMinimum>().unwrap().0, 6_000_000);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn partial_content_and_content_range_responses_are_rejected() {
        let valid_tokens = json!([
            {"assetId":"nep141:zec.omft.near","decimals":8,"blockchain":"zec","symbol":"ZEC"},
            {"assetId":"nep141:base-0x833589fcd6edb6e08f4c7c32d4f71b54bda02913.omft.near","decimals":6,"blockchain":"base","symbol":"USDC","contractAddress":"0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"}
        ]);
        let app = axum::Router::new()
            .route(
                "/partial/v0/tokens",
                axum::routing::get({
                    let valid_tokens = valid_tokens.clone();
                    move || {
                        let valid_tokens = valid_tokens.clone();
                        async move {
                            (
                                axum::http::StatusCode::PARTIAL_CONTENT,
                                axum::Json(valid_tokens),
                            )
                        }
                    }
                }),
            )
            .route(
                "/range/v0/tokens",
                axum::routing::get({
                    let valid_tokens = valid_tokens.clone();
                    move || {
                        let valid_tokens = valid_tokens.clone();
                        async move {
                            (
                                axum::http::StatusCode::OK,
                                [(axum::http::header::CONTENT_RANGE, "bytes 0-10/20")],
                                axum::Json(valid_tokens),
                            )
                        }
                    }
                }),
            )
            .route(
                "/range400/v0/tokens",
                axum::routing::get(move || {
                    let valid_tokens = valid_tokens.clone();
                    async move {
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            [(axum::http::header::CONTENT_RANGE, "bytes 0-10/20")],
                            axum::Json(valid_tokens),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let recipient = format!("0x{:040x}", 1);
        for (prefix, expected_status) in
            [("partial", 206u16), ("range", 200u16), ("range400", 400u16)]
        {
            let client = NearClient::at(&format!("http://{addr}/{prefix}"), None, None).unwrap();
            let err = client.assets(&recipient).await.err().unwrap();
            assert!(
                err.downcast_ref::<HttpStatus>().is_none(),
                "partial responses must not downcast to HttpStatus (prevents 400 sizing fallback): {err}"
            );
            assert!(
                err.to_string()
                    .contains(&format!("near_partial_response: HTTP {expected_status}")),
                "{err}"
            );
        }
        server.abort();
    }
    mod boundaries {
        include!("../../tests/support/near_boundaries.rs");
    }
}
