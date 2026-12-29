//! Read-only RPC recovery stays within one endpoint, owner and exact payload.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{error::Error, io::ErrorKind, time::Duration};
use tokio::time::Instant;

const BACKOFF: Duration = Duration::from_millis(200);

/// Fixed labels and numeric codes only; never display URLs, payloads or causes.
#[derive(Clone, Debug)]
pub(crate) struct RpcFailure {
    method: &'static str,
    category: &'static str,
    http: Option<u16>,
    code: Option<i64>,
    phase: &'static str,
    io_kind: Option<ErrorKind>,
    tls: bool,
    protocol: Option<&'static str>,
}
impl std::fmt::Display for RpcFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Base RPC {}: {}; phase {}",
            self.method, self.category, self.phase
        )?;
        if let Some(status) = self.http {
            write!(f, "; HTTP {status}")?;
        }
        if let Some(code) = self.code {
            write!(f, "; RPC code {code}")?;
        }
        if let Some(kind) = self.io_kind {
            write!(f, "; IO {kind:?}")?;
        }
        if let Some(protocol) = self.protocol {
            write!(f, "; protocol {protocol}")?;
        }
        if self.tls {
            write!(f, "; TLS")?;
        }
        Ok(())
    }
}
impl Error for RpcFailure {}

impl RpcFailure {
    pub(super) fn can_failover(&self) -> bool {
        if self.category == "request construction" || self.protocol == Some("request_error") {
            return false;
        }
        // Failed TLS and malformed new responses establish no accepted facts.
        // A different configured endpoint must still acquire a complete view;
        // neither this predicate nor failover disables TLS verification.
        self.tls
            || self.protocol == Some("invalid_http")
            || matches!(
                self.category,
                "invalid JSON body"
                    | "invalid envelope"
                    | "missing result"
                    | "malformed result"
                    | "partial response"
                    | "response too large"
            )
            || matches!(self.http, Some(403 | 408 | 429 | 500 | 502 | 503 | 504))
            || matches!(self.code, Some(-32005 | -32016 | -32601))
            // RPCs may reject an unsupported finalized block tag as invalid
            // parameters. Another configured reader can supply the full proof.
            || (self.method == "eth_getBlockByNumber" && self.code == Some(-32602))
            || matches!(
                self.category,
                "timeout" | "connect" | "transport" | "body transport"
            )
    }
    pub(super) fn malformed(method: &'static str) -> Self {
        Self::new(method, "malformed result", "result", None)
    }
    fn new(
        method: &'static str,
        category: &'static str,
        phase: &'static str,
        http: Option<u16>,
    ) -> Self {
        Self {
            method,
            category,
            http,
            code: None,
            phase,
            io_kind: None,
            tls: false,
            protocol: None,
        }
    }
    fn transport(
        method: &'static str,
        phase: &'static str,
        http: Option<u16>,
        error: &reqwest::Error,
    ) -> Self {
        let category = if error.is_timeout() {
            "timeout"
        } else if error.is_connect() {
            "connect"
        } else if error.is_body() {
            "body transport"
        } else if error.is_builder() {
            "request construction"
        } else {
            "transport"
        };
        let mut failure = Self::new(method, category, phase, http);
        let mut cause = error.source();
        while let Some(error) = cause {
            if let Some(io) = error.downcast_ref::<std::io::Error>() {
                failure.io_kind = Some(io.kind());
                // io::Error::source may skip its wrapped error itself.
                failure.tls |= io
                    .get_ref()
                    .is_some_and(|inner| inner.is::<rustls::Error>());
            }
            failure.tls |= error.is::<rustls::Error>();
            if let Some(error) = error.downcast_ref::<hyper::Error>() {
                failure.protocol = Some(if error.is_incomplete_message() {
                    "incomplete_message"
                } else if error.is_closed() {
                    "closed"
                } else if error.is_canceled() {
                    "canceled"
                } else if error.is_timeout() {
                    "timeout"
                } else if error.is_parse() {
                    "invalid_http"
                } else if error.is_user() {
                    "request_error"
                } else {
                    "http_transport"
                });
            }
            cause = error
                .downcast_ref::<std::io::Error>()
                .and_then(|io| io.get_ref())
                .map(|inner| inner as &(dyn Error + 'static))
                .or_else(|| error.source());
        }
        if phase == "body" && !error.is_timeout() {
            failure.category = "body transport";
        }
        failure
    }
}

struct AttemptFailure {
    public: RpcFailure,
    retryable: bool,
    isolated_retryable: bool,
    retry_after: Option<crate::network::RetryAfter>,
}
impl From<RpcFailure> for AttemptFailure {
    fn from(public: RpcFailure) -> Self {
        Self {
            public,
            retryable: false,
            isolated_retryable: false,
            retry_after: None,
        }
    }
}
fn transport_failure(
    method: &'static str,
    phase: &'static str,
    http: Option<u16>,
    error: reqwest::Error,
) -> AttemptFailure {
    let public = RpcFailure::transport(method, phase, http, &error);
    let retryable = !error.is_builder()
        && !error.is_redirect()
        && (!error.is_decode() || public.io_kind.is_some() || public.protocol.is_some())
        && !public.tls
        && !matches!(public.protocol, Some("invalid_http" | "request_error"));
    let isolated_retryable = crate::network::eligible_retry_transport(&error);
    AttemptFailure {
        public,
        retryable,
        isolated_retryable,
        retry_after: None,
    }
}

async fn attempt(
    http: &reqwest::Client,
    url: &reqwest::Url,
    method: &'static str,
    payload: &Value,
) -> std::result::Result<Value, AttemptFailure> {
    let response = http
        .post(url.clone())
        .json(payload)
        .send()
        .await
        .map_err(|e| transport_failure(method, "send", None, e))?;
    let status = response.status();
    if !status.is_success() {
        let failure = AttemptFailure {
            public: RpcFailure::new(method, "HTTP rejection", "headers", Some(status.as_u16())),
            retryable: false,
            isolated_retryable: crate::network::eligible_retry_status(status),
            retry_after: crate::network::parse_retry_after(status, response.headers()),
        };
        // No error body supplies RPC evidence or retry authority, even at exhaustion.
        drop(response);
        return Err(failure);
    }
    if status == reqwest::StatusCode::PARTIAL_CONTENT
        || response
            .headers()
            .contains_key(reqwest::header::CONTENT_RANGE)
    {
        let failure = AttemptFailure {
            public: RpcFailure::new(method, "partial response", "headers", Some(status.as_u16())),
            retryable: false,
            isolated_retryable: false,
            retry_after: None,
        };
        drop(response);
        return Err(failure);
    }
    let status = status.as_u16();
    // Read separately so an interrupted body is distinguishable from malformed JSON.
    let body = crate::limits::read(
        response,
        crate::limits::RESPONSE_BYTES,
        "Base RPC response",
        "RPC response byte limit",
    )
    .await
    .map_err(|error| {
        match error.downcast::<reqwest::Error>() {
            Ok(error) => transport_failure(method, "body", Some(status), error),
            Err(_) => {
                // A fixed positive limit leaves only DownloadLimit here. Size
                // rejection allows a complete view from another configured endpoint,
                // never a retry of the oversized response or partial evidence.
                RpcFailure::new(method, "response too large", "body", Some(status)).into()
            }
        }
    })?;
    decode_response(method, status, &body)
}

#[test]
fn duplicate_rpc_results_cannot_supply_evidence() {
    assert!(
        decode_response(
            "eth_call",
            200,
            br#"{"jsonrpc":"2.0","id":1,"result":"0x1","result":"0x2"}"#
        )
        .is_err()
    );
}

fn decode_response(
    method: &'static str,
    status: u16,
    body: &[u8],
) -> std::result::Result<Value, AttemptFailure> {
    let value: Value = crate::strict_json::value(body)
        .map_err(|_| RpcFailure::new(method, "invalid JSON body", "decode", Some(status)))?;
    if value.get("error").is_some() {
        let mut error = RpcFailure::new(method, "RPC rejection", "envelope", Some(status));
        error.code = value["error"]["code"].as_i64();
        return Err(error.into());
    }
    if value["id"] != 1 || value["jsonrpc"] != "2.0" {
        return Err(RpcFailure::new(method, "invalid envelope", "envelope", Some(status)).into());
    }
    value
        .get("result")
        .filter(|v| !v.is_null() || method == "eth_getTransactionReceipt")
        .cloned()
        .ok_or_else(|| RpcFailure::new(method, "missing result", "envelope", Some(status)).into())
}

pub(super) async fn rpc<T>(
    network: &crate::network::NetworkContext,
    selected: std::sync::Arc<crate::network::HttpTransport>,
    url: &reqwest::Url,
    method: &'static str,
    params: Value,
    shutdown: &tokio_util::sync::CancellationToken,
    validate: impl FnOnce(Value) -> Result<(T, bool)>,
) -> Result<T> {
    ensure!(
        matches!(
            method,
            "eth_chainId" | "eth_getBlockByNumber" | "eth_getTransactionReceipt" | "eth_call"
        ),
        "unsupported read-only Base RPC method"
    );
    let _caller = super::resources::rpc_caller()?;
    let payload = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    let started = Instant::now();
    let isolated = network.policy.mode == crate::network::Mode::Tor;
    let max_attempts = if isolated {
        network.max_http_attempts(false)
    } else {
        2
    };
    // One caller owner and one sequence: direct keeps its same-client recovery;
    // Tor replaces that loop with selected -> fresh -> fresh on this endpoint.
    for number in 1..=max_attempts {
        let current = if isolated {
            network.http_attempt(&selected, number)?
        } else {
            selected.clone()
        };
        // Retain accepted caller ownership during delays, but reserve active I/O
        // only until this attempt's response has finished or failed.
        let result = {
            let _active = super::resources::active_rpc().await?;
            attempt(&current.client, url, method, &payload).await
        };
        let failure = match result {
            Ok(value) => {
                // Owning validators determine both the ordinary observation and
                // whether it qualifies this transport for retained selection.
                let (value, promote) = validate(value)?;
                if promote {
                    network.promote_http(&selected, &current);
                }
                return Ok(value);
            }
            Err(failure) => failure,
        };
        let retry = number < max_attempts
            && if isolated {
                failure.isolated_retryable
            } else {
                failure.retryable
            };
        tracing::debug!(stage = "base_rpc", category = %failure.public, attempt = number, max_attempts, retry,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Read-only Base RPC request failed");
        if !retry {
            if failure.public.category == "timeout" {
                tracing::debug!(
                    stage = "base_rpc",
                    method,
                    phase = failure.public.phase,
                    reason = "timeout",
                    attempt = number,
                    max_attempts,
                    "Base RPC timeout; endpoint attempts exhausted"
                );
            }
            return Err(failure.public.into());
        }
        if !isolated {
            tokio::time::sleep(BACKOFF).await;
        } else if !crate::network::sleep_retry_after_or_cancel(failure.retry_after, shutdown).await
        {
            return Err(failure.public.into());
        }
    }
    unreachable!("the final attempt always returns")
}

#[cfg(test)]
mod tests;
