//! Safe observations only; these fields never grant payment or retry authority.
use super::SubmissionProgress;
#[cfg(test)]
use anyhow::Result;
use std::{cell::Cell, future::Future};
mod http;
pub(super) use http::payment_response_error;
use http::{HeaderFacts, OmittedExtensions};
#[cfg(test)]
mod http_tests;

/// Provider-reported categories are diagnostic claims, never replay authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProviderFailure {
    PaymentSettlementFailed,
    InvalidRequestBody,
    TemporarilyUnavailable,
    InlineRefreshFailed,
}

impl ProviderFailure {
    #[cfg(test)]
    pub(super) fn from_body(body: &[u8]) -> Option<Self> {
        let body: serde_json::Value = crate::strict_json::value(body).ok()?;
        Self::from_json(&body)
    }

    fn from_json(body: &serde_json::Value) -> Option<Self> {
        match body
            .pointer("/error/code")
            .and_then(serde_json::Value::as_str)
        {
            Some("payment_settlement_failed") => Some(Self::PaymentSettlementFailed),
            Some("temporarily_unavailable") => Some(Self::TemporarilyUnavailable),
            _ if body.get("tag").and_then(serde_json::Value::as_str)
                == Some("INVALID_REQUEST_BODY") =>
            {
                Some(Self::InvalidRequestBody)
            }
            _ if body.get("status").and_then(serde_json::Value::as_str) == Some("unavailable")
                && body.get("reason").and_then(serde_json::Value::as_str)
                    == Some("inline-refresh-failed") =>
            {
                Some(Self::InlineRefreshFailed)
            }
            _ => None,
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::PaymentSettlementFailed => "payment_settlement_failed",
            Self::InvalidRequestBody => "INVALID_REQUEST_BODY",
            Self::TemporarilyUnavailable => "temporarily_unavailable",
            Self::InlineRefreshFailed => "inline-refresh-failed",
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::PaymentSettlementFailed => {
                "The provider reported payment settlement failure; the result remains unverified"
            }
            Self::InvalidRequestBody => {
                "The provider rejected the request body as invalid; check the tool arguments. This does not establish whether payment settled"
            }
            Self::TemporarilyUnavailable => {
                "The provider reported that the lookup is temporarily unavailable; this does not establish whether payment settled"
            }
            Self::InlineRefreshFailed => {
                "The provider could not refresh the requested data; any reported billing status remains unverified"
            }
        }
    }
}

/// Admission errors can include configuration detail: emit only fixed categories.
pub(super) fn cover_admission(error: &anyhow::Error) -> (tracing::Level, &'static str) {
    match error.to_string().as_str() {
        "cover_owner_limit" => (tracing::Level::WARN, "cover_owner_limit"),
        "cover_active_episode_limit" => (tracing::Level::WARN, "cover_active_episode_limit"),
        "cover_owner_draining" => (tracing::Level::DEBUG, "cover_owner_draining"),
        "cover_shutdown" => (tracing::Level::DEBUG, "cover_shutdown"),
        _ => (tracing::Level::INFO, "cover_configuration_unavailable"),
    }
}

#[derive(Clone, Copy)]
struct Observation {
    stage: &'static str,
    last_http_status: Option<u16>,
    unsigned_attempt: Option<usize>,
    max_unsigned_attempts: Option<usize>,
    payment_required: HeaderFacts,
    payment_response: HeaderFacts,
    response_body_kind: Option<&'static str>,
    omitted_extensions: Option<OmittedExtensions>,
    signer_wallet_id: Option<uuid::Uuid>,
}
tokio::task_local! {
    static OBSERVATION: Cell<Observation>;
}

/// Scope inside retained work so cancellation of its waiter cannot lose context.
pub(crate) async fn scope<T>(work: impl Future<Output = T>) -> T {
    OBSERVATION
        .scope(
            Cell::new(Observation {
                stage: "preparation",
                last_http_status: None,
                unsigned_attempt: None,
                max_unsigned_attempts: None,
                payment_required: HeaderFacts::default(),
                payment_response: HeaderFacts::default(),
                response_body_kind: None,
                omitted_extensions: None,
                signer_wallet_id: None,
            }),
            work,
        )
        .await
}

pub(crate) fn span(source: &str, method: &str) -> tracing::Span {
    // Keep correlation on WARN events when the operator filters out INFO.
    // Creating a span does not itself emit an event.
    let method = crate::catalog::diagnostics::method_label(method);
    tracing::warn_span!("payment_call", call_id = %uuid::Uuid::new_v4(), source, method)
}

pub(crate) fn stage(stage: &'static str) {
    let _ = OBSERVATION.try_with(|cell| {
        cell.set(Observation {
            stage,
            ..cell.get()
        })
    });
}

pub(crate) fn signer_wallet(wallet_id: &str) {
    let _ = OBSERVATION.try_with(|cell| {
        cell.set(Observation {
            signer_wallet_id: uuid::Uuid::try_parse(wallet_id).ok(),
            ..cell.get()
        })
    });
}

pub(crate) fn unsigned_attempt(attempt: usize, max_attempts: usize) {
    let _ = OBSERVATION.try_with(|cell| {
        cell.set(Observation {
            unsigned_attempt: Some(attempt),
            max_unsigned_attempts: Some(max_attempts),
            ..cell.get()
        });
    });
}

/// Fixed categories only: error display/source text can contain credentials.
pub(crate) fn transport_reason(error: &reqwest::Error) -> &'static str {
    if crate::network::tls_failure(error) {
        "tls_failure"
    } else if error.is_timeout() && error.is_connect() {
        "connection_timeout"
    } else if error.is_timeout() {
        "read_inactivity"
    } else if error.is_connect() {
        "connection"
    } else if error.is_body() {
        "body"
    } else if error.is_decode() {
        "decode"
    } else if error.is_builder() {
        "request_construction"
    } else {
        "transport"
    }
}

pub(crate) fn response(response: &reqwest::Response) {
    response_parts(response.status(), response.headers());
}

pub(crate) fn response_parts(status: reqwest::StatusCode, headers: &reqwest::header::HeaderMap) {
    let _ = OBSERVATION.try_with(|cell| {
        cell.set(Observation {
            last_http_status: Some(status.as_u16()),
            payment_required: HeaderFacts::read(headers, &["payment-required"], "error"),
            payment_response: HeaderFacts::read(
                headers,
                &["payment-response", "x-payment-response"],
                "errorReason",
            ),
            response_body_kind: None,
            ..cell.get()
        });
    });
}

pub(super) fn response_body(body: &[u8]) -> Option<ProviderFailure> {
    let value = crate::strict_json::value(body).ok();
    let kind = http::body_kind(body, value.as_ref());
    let _ = OBSERVATION.try_with(|cell| {
        cell.set(Observation {
            response_body_kind: Some(kind),
            ..cell.get()
        })
    });
    value.as_ref().and_then(ProviderFailure::from_json)
}

pub(crate) fn omitted_extensions(extensions: &serde_json::Map<String, serde_json::Value>) {
    let _ = OBSERVATION.try_with(|cell| {
        let mut observation = cell.get();
        observation
            .omitted_extensions
            .get_or_insert_default()
            .observe(extensions);
        cell.set(observation);
    });
}

pub(super) fn finish_call<T>(
    result: &super::error::CallResult<T>,
    progress: &SubmissionProgress,
    relay_call: bool,
) {
    finish_exchange(
        result.as_ref().err().map(|e| (e.facts, &e.diagnostic)),
        progress,
        relay_call,
    )
}

#[cfg(test)]
fn finish<T>(result: &Result<T>, progress: &SubmissionProgress, relay_call: bool) {
    finish_exchange(
        result
            .as_ref()
            .err()
            .map(|e| (super::error::ExchangeError::capture(e), e)),
        progress,
        relay_call,
    )
}

fn find_reqwest(error: &anyhow::Error) -> Option<&reqwest::Error> {
    error.downcast_ref::<reqwest::Error>().or_else(|| {
        error.chain().find_map(|cause| {
            cause
                .downcast_ref::<crate::network::acquisition::Failure>()
                .and_then(|failure| find_reqwest(&failure.error))
        })
    })
}

fn finish_exchange(
    failure: Option<(super::error::ExchangeError, &anyhow::Error)>,
    progress: &SubmissionProgress,
    relay_call: bool,
) {
    use super::error::Cause;
    let exchange = failure.map(|(facts, _)| facts);
    let provider_failure = exchange.and_then(|e| e.response?.failure);
    let transport = failure.and_then(|(_, e)| find_reqwest(e));
    let (kind,reason) = match exchange.map(|e|e.cause) {
        Some(Cause::Pin(pin)) => (pin.code(),Some(pin.reason())),
        Some(Cause::Signer(signer)) => ("damaged_payment_signer",Some(signer.reason())),
        Some(Cause::Relay(reason)) => (reason.code(), Some(reason.explanation())),
        Some(Cause::Admission(admission,_)) => ("payment_admission_or_dispatch", Some(admission_reason(&admission))),
        Some(Cause::Transport(_)) => ("http_transport_or_body",None),
        Some(Cause::Http) => ("http_status",provider_failure.map(ProviderFailure::reason).or_else(|| {
            (exchange?.status==Some(402)).then_some("The provider rejected payment; the cause and settlement outcome remain unconfirmed")
        })),
        Some(Cause::Other) | None => ("operation",None),
        Some(cause) => (cause.code(),None),
    };
    emit(
        failure.is_none(),
        kind,
        transport,
        exchange.and_then(|e| e.cause.transport()),
        progress,
        relay_call,
        reason,
        provider_failure.map(ProviderFailure::code),
    );
}

/// Only the typed category is safe here; even static error detail can contain
/// provider-authored or credential-bearing text.
fn admission_reason(error: &crate::rotation::error::AdmissionError) -> &'static str {
    use crate::rotation::error::AdmissionError;
    match error {
        AdmissionError::PayerChanged => {
            "The wallet assigned to this payment changed before authorization"
        }
        AdmissionError::UnsupportedPayment(_) => {
            "The server requested an unsupported payment format or requirement"
        }
        AdmissionError::PriceLimit(_) => "The requested payment exceeds the authorized amount",
        AdmissionError::PaymentPending(_) => "A payment is still pending",
        AdmissionError::WalletNotReady(_) => "No eligible wallet is ready for this payment",
        AdmissionError::FundingUnavailable(_) => "Wallet funding is unavailable",
        AdmissionError::FundingRestricted | AdmissionError::FundingPermitDenied => {
            "This operation does not have authority to start new wallet funding"
        }
        AdmissionError::OutcomeUnknown(_) => {
            "The payment outcome is unknown; reconciliation is required"
        }
        AdmissionError::ChainRecoveryRequired(_) => {
            "Blockchain reconciliation is required before this wallet can continue"
        }
    }
}

/// Human explanations complement stable diagnostic codes without exposing errors.
fn failure_reason(kind: &str, transport: Option<&str>) -> &'static str {
    match (kind, transport) {
        (_, Some("tls_failure")) => "The secure connection failed TLS validation or negotiation",
        (_, Some("connection_timeout")) => "The connection to the server or proxy timed out",
        (_, Some("read_inactivity")) => {
            "The server stopped sending data before the response was complete"
        }
        (_, Some("connection")) => "Could not connect to the server or configured proxy",
        (_, Some("body")) => "The response body could not be read completely",
        (_, Some("decode")) => "The server response could not be decoded",
        (_, Some("request_construction")) => "The HTTP request could not be constructed",
        (_, Some(_)) => "The HTTP request or response failed during transport",
        ("http_status", None) => "The server returned an unsuccessful HTTP status",
        ("partial_response", None) => "The server returned an incomplete response",
        ("download_limit", None) => "The response exceeded the configured download limit",
        ("private_payer_handoff", None) => {
            "Private request headers cannot be sent under another wallet; this call has stopped"
        }
        _ => "The operation failed; no further cause information is available",
    }
}

#[allow(clippy::too_many_arguments)]
fn emit(
    success: bool,
    failure_kind: &'static str,
    transport: Option<&reqwest::Error>,
    transport_reason: Option<&'static str>,
    progress: &SubmissionProgress,
    relay_call: bool,
    reason: Option<&'static str>,
    provider_failure: Option<&'static str>,
) {
    let observation = OBSERVATION.with(Cell::get);
    let stage = observation.stage;
    let last_http_status = observation.last_http_status;
    let unsigned_attempt = observation.unsigned_attempt;
    let max_unsigned_attempts = observation.max_unsigned_attempts;
    let wallet_id = observation
        .signer_wallet_id
        .filter(|_| failure_kind == "damaged_payment_signer");
    let reason = reason.unwrap_or_else(|| failure_reason(failure_kind, transport_reason));
    let io = transport.and_then(|error| {
        let mut cause = std::error::Error::source(error);
        while let Some(error) = cause {
            if let Some(io) = error.downcast_ref::<std::io::Error>() {
                return Some(io);
            }
            cause = error.source();
        }
        None
    });
    let io_kind = io.map(std::io::Error::kind);
    let os_error = io.and_then(std::io::Error::raw_os_error);
    let authorization_may_charge = progress.possible();
    if success {
        tracing::debug!(
            stage,
            last_http_status,
            authorization_may_charge,
            "Payment call completed; completion does not establish settlement"
        );
    } else if relay_call {
        tracing::debug!(
            stage,
            last_http_status,
            failure_kind,
            wallet_id = wallet_id.map(tracing::field::display),
            provider_failure,
            reason,
            transport_reason,
            io_kind = ?io_kind,
            os_error,
            unsigned_attempt,
            max_unsigned_attempts,
            authorization_may_charge,
            last_payment_required_state = observation.payment_required.state,
            last_payment_required_error = observation.payment_required.error,
            last_payment_response_state = observation.payment_response.state,
            last_payment_response_error = observation.payment_response.error,
            last_seller_success = observation.payment_response.seller_success,
            response_body_kind = observation.response_body_kind,
            omitted_extensions = ?observation.omitted_extensions,
            "Relay payment attempt failed; the owning acquisition retains any payment liability and decides continuation"
        );
    } else {
        tracing::warn!(
            stage,
            last_http_status,
            failure_kind,
            wallet_id = wallet_id.map(tracing::field::display),
            provider_failure,
            reason,
            transport_reason,
            io_kind = ?io_kind,
            os_error,
            unsigned_attempt,
            max_unsigned_attempts,
            authorization_may_charge,
            last_payment_required_state = observation.payment_required.state,
            last_payment_required_error = observation.payment_required.error,
            last_payment_response_state = observation.payment_response.state,
            last_payment_response_error = observation.payment_response.error,
            last_seller_success = observation.payment_response.seller_success,
            response_body_kind = observation.response_body_kind,
            omitted_extensions = ?observation.omitted_extensions,
            "{}. {}.",
            if authorization_may_charge {
                "Payment call failed; do not automatically repeat a call whose authorization may charge"
            } else {
                "Payment call failed before any potentially chargeable authorization"
            },
            reason
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::instrument::WithSubscriber;

    #[test]
    fn provider_failure_requires_an_allowlisted_structured_code() {
        for body in [
            r#"{"error":"payment_settlement_failed"}"#,
            r#"{"error":{"message":"payment_settlement_failed"}}"#,
            r#"{"error":{"code":"unknown_private_code"}}"#,
            r#"{"error":{"code":["payment_settlement_failed"]}}"#,
            r#"{"code":"payment_settlement_failed"}"#,
            "payment_settlement_failed",
            "{}",
        ] {
            assert_eq!(ProviderFailure::from_body(body.as_bytes()), None, "{body}");
        }
        assert_eq!(
            ProviderFailure::from_body(br#"{"error":{"code":"payment_settlement_failed","message":"PRIVATE_PROVIDER_MESSAGE"}}"#),
            Some(ProviderFailure::PaymentSettlementFailed)
        );
    }

    #[tokio::test]
    async fn response_body_category_is_logged_without_provider_prose_or_replay_permission() {
        if crate::test_log_capture::run_in_child(
            "payment::diagnostics::tests::response_body_category_is_logged_without_provider_prose_or_replay_permission",
        ) {
            return;
        }
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        scope(async {
            let response = axum::http::Response::builder()
                .status(reqwest::StatusCode::PAYMENT_REQUIRED)
                .body(r#"{"error":{"code":"payment_settlement_failed","message":"PRIVATE_PROVIDER_MESSAGE","requestId":"PRIVATE_REQUEST_ID"}}"#)
                .unwrap();
            let response = reqwest::Response::from(response);
            self::response(&response);
            let result = super::super::PaidClient::unsigned()
                .response_output(super::super::UnsignedResponse::Streaming(response), true, false)
                .await;
            let error = result.as_ref().unwrap_err();
            assert_eq!(
                error.downcast_ref::<super::super::HttpFailure>().unwrap().provider_failure,
                Some(ProviderFailure::PaymentSettlementFailed)
            );
            let progress = SubmissionProgress::default();
            progress.mark_possible();
            finish(&result, &progress, false);
        })
        .with_subscriber(subscriber)
        .await;
        let logs = std::fs::read_to_string(log.path()).unwrap();
        for expected in [
            "WARN",
            "provider_failure=\"payment_settlement_failed\"",
            "The provider reported payment settlement failure; the result remains unverified",
            "authorization_may_charge=true",
            "do not automatically repeat",
        ] {
            assert!(logs.contains(expected), "{logs}");
        }
        assert!(!logs.contains("PRIVATE_"), "{logs}");
    }

    #[test]
    fn cover_admission_preserves_capacity_warnings_and_scopes_optional_failures() {
        for (code, level) in [
            ("cover_owner_limit", tracing::Level::WARN),
            ("cover_active_episode_limit", tracing::Level::WARN),
            ("cover_owner_draining", tracing::Level::DEBUG),
            ("cover_shutdown", tracing::Level::DEBUG),
        ] {
            assert_eq!(cover_admission(&anyhow::anyhow!(code)), (level, code));
        }
        assert_eq!(
            cover_admission(&anyhow::anyhow!("PRIVATE_CONFIGURATION_DETAIL")),
            (tracing::Level::INFO, "cover_configuration_unavailable")
        );
    }

    #[tokio::test]
    async fn transport_failure_reports_safe_cause_and_preserves_charge_caution() {
        if crate::test_log_capture::run_in_child(
            "payment::diagnostics::tests::transport_failure_reports_safe_cause_and_preserves_charge_caution",
        ) {
            return;
        }
        let address = crate::test_ports::non_ephemeral_address().await;
        let url = format!("http://{address}/private-path?token=private-token");
        let network = crate::network::NetworkContext::new(Default::default()).unwrap();
        let error = network
            .discovery(&url, None)
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap_err();
        assert_eq!(transport_reason(&error), "connection");
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(log.reopen().unwrap())
            .finish();
        scope(async {
            stage("unsigned_request");
            unsigned_attempt(1, 3);
            let result: Result<()> = Err(error.into());
            finish(&result, &SubmissionProgress::default(), false);
            let progress = SubmissionProgress::default();
            progress.mark_possible();
            finish(&result, &progress, false);
            finish(&result, &SubmissionProgress::default(), true);
            finish(&result, &progress, true);
        })
        .with_subscriber(subscriber)
        .await;
        let logs = std::fs::read_to_string(log.path()).unwrap();
        let warnings: Vec<_> = logs.lines().filter(|line| line.contains("WARN")).collect();
        assert_eq!(warnings.len(), 2, "{logs}");
        for expected in [
            "http_transport_or_body",
            "transport_reason=\"connection\"",
            "Could not connect to the server or configured proxy",
            "ConnectionRefused",
            "unsigned_attempt=1",
            "max_unsigned_attempts=3",
            "authorization_may_charge=false",
        ] {
            assert!(warnings[0].contains(expected), "{logs}");
        }
        assert!(
            !warnings[0].contains("do not automatically repeat"),
            "{logs}"
        );
        assert!(
            warnings[1].contains("authorization_may_charge=true"),
            "{logs}"
        );
        assert!(
            warnings[1].contains("do not automatically repeat"),
            "{logs}"
        );
        let relay_details: Vec<_> = logs
            .lines()
            .filter(|line| line.contains("Relay payment attempt failed"))
            .collect();
        assert_eq!(relay_details.len(), 2, "{logs}");
        for (line, charge) in relay_details.iter().zip([false, true]) {
            assert!(line.contains("DEBUG"), "{logs}");
            assert!(
                line.contains(&format!("authorization_may_charge={charge}")),
                "{logs}"
            );
        }
        for private in ["private-path", "private-token", &address.to_string()] {
            assert!(!logs.contains(private), "{logs}");
        }
    }

    #[tokio::test]
    async fn routine_results_are_debug_and_terminal_uncertainty_is_explained_at_warn() {
        if crate::test_log_capture::run_in_child(
            "payment::diagnostics::tests::routine_results_are_debug_and_terminal_uncertainty_is_explained_at_warn",
        ) {
            return;
        }
        for debug in [false, true] {
            let log = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(if debug {
                    tracing::Level::DEBUG
                } else {
                    tracing::Level::INFO
                })
                .with_writer(log.reopen().unwrap())
                .finish();
            scope(async {
                let _span = span("fixture", "PRIVATE_METHOD").entered();
                // A later output/preparation failure must not blame an earlier 402.
                OBSERVATION.with(|cell| {
                    cell.set(Observation {
                        last_http_status: Some(402),
                        ..cell.get()
                    })
                });
                let progress = SubmissionProgress::default();
                let success: Result<()> = Ok(());
                finish(&success, &progress, false);
                let failure: Result<()> = Err(anyhow::anyhow!("PRIVATE_UPSTREAM_PROSE"));
                finish(&failure, &progress, true);
                progress.mark_possible();
                finish(&failure, &progress, true);
                let admission: Result<()> =
                    Err(crate::rotation::error::AdmissionError::OutcomeUnknown(
                        "PRIVATE_ADMISSION_DETAIL",
                    )
                    .into());
                finish(&admission, &progress, false);
            })
            .with_subscriber(subscriber)
            .await;
            let logs = std::fs::read_to_string(log.path()).unwrap();
            assert!(!logs.contains("PRIVATE_METHOD"));
            assert!(logs.contains("[redacted]"));
            assert_eq!(logs.contains("Payment call completed"), debug, "{logs}");
            assert_eq!(
                logs.contains("Relay payment attempt failed"),
                debug,
                "{logs}"
            );
            assert!(!logs.contains("INFO"), "{logs}");
            let warnings: Vec<_> = logs.lines().filter(|line| line.contains("WARN")).collect();
            assert_eq!(warnings.len(), 1, "{logs}");
            assert!(
                warnings[0].contains("The payment outcome is unknown; reconciliation is required"),
                "{logs}"
            );
            let relay_failures: Vec<_> = logs
                .lines()
                .filter(|line| line.contains("Relay payment attempt failed"))
                .collect();
            assert_eq!(relay_failures.len(), if debug { 2 } else { 0 }, "{logs}");
            if debug {
                assert!(relay_failures[0].contains("authorization_may_charge=false"));
                assert!(relay_failures[1].contains("authorization_may_charge=true"));
            }
            for warning in warnings {
                assert!(
                    warning.contains("authorization_may_charge=true")
                        && warning.contains("do not automatically repeat"),
                    "{logs}"
                );
            }
            assert!(!logs.contains("PRIVATE_"), "{logs}");
        }
    }

    #[tokio::test]
    async fn find_reqwest_unwraps_acquisition_failure() {
        let reqwest_error = reqwest::Client::new()
            .get("://invalid")
            .send()
            .await
            .unwrap_err();
        let wrapped = anyhow::Error::new(crate::network::acquisition::Failure::body(
            anyhow::Error::new(reqwest_error),
        ));
        assert!(find_reqwest(&wrapped).is_some());
    }
}
