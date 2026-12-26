//! Agent presentation uses typed facts; diagnostic chains remain internal.
use super::error::{Cause, ExchangeError};
use super::{HttpFailure, diagnostics::ProviderFailure};
use reqwest::StatusCode;

/// Facts from one exchange, including explicitly attributed relay destinations.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ResponseFacts {
    /// Positively attributed to an unsigned target exchange, independent of relay fees.
    pub unsigned_target: bool,
    pub destination_rejected: bool,
    pub provider: Option<StatusCode>,
    pub destination: Option<StatusCode>,
    pub insufficient_funds: bool,
    pub failure: Option<ProviderFailure>,
}
impl ResponseFacts {
    pub(crate) fn attach(self, error: anyhow::Error) -> anyhow::Error {
        if let Some(limit) = error
            .downcast_ref::<crate::limits::DownloadLimit>()
            .copied()
        {
            return error.context(self).context(limit);
        }
        let correction = error
            .downcast_ref::<crate::catalog::diagnostics::Problem>()
            .map(|problem| problem.0);
        let error = error.context(self);
        match correction {
            Some(message) => error.context(crate::catalog::diagnostics::Problem(message)),
            None => error,
        }
    }
    pub fn provider(status: StatusCode) -> Self {
        Self {
            unsigned_target: false,
            destination_rejected: false,
            provider: Some(status),
            destination: None,
            insufficient_funds: false,
            failure: None,
        }
    }
    pub fn from_error(error: &anyhow::Error) -> Option<Self> {
        let mut facts = Self::find_in_chain(error)?;
        if let Some(http) = Self::find_http(error) {
            facts.failure = http.provider_failure;
        }
        Some(facts)
    }

    fn find_in_chain(error: &anyhow::Error) -> Option<Self> {
        error
            .downcast_ref::<Self>()
            .copied()
            .or_else(|| ExchangeError::find(error)?.response)
            .or_else(|| {
                error
                    .downcast_ref::<HttpFailure>()
                    .map(|http| Self::provider(http.status))
            })
            .or_else(|| {
                error.chain().find_map(|cause| {
                    cause
                        .downcast_ref::<crate::network::acquisition::Failure>()
                        .and_then(|failure| Self::find_in_chain(&failure.error))
                })
            })
    }

    fn find_http(error: &anyhow::Error) -> Option<&HttpFailure> {
        error.downcast_ref::<HttpFailure>().or_else(|| {
            error.chain().find_map(|cause| {
                cause
                    .downcast_ref::<crate::network::acquisition::Failure>()
                    .and_then(|failure| Self::find_http(&failure.error))
            })
        })
    }
}
impl std::fmt::Display for ResponseFacts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("API response facts retained")
    }
}
impl std::error::Error for ResponseFacts {}

pub(crate) const RETRY_GUIDANCE: &str =
    "Avoid repeating this exact call; try adjusted arguments or another tool.";

/// Only API failures use this path; local argument/management errors keep their corrections.
pub(crate) fn present(error: &anyhow::Error) -> Option<String> {
    let exchange = ExchangeError::capture(error);
    let mut text = describe(error, exchange)?;
    if exchange.may_have_charged {
        text.push_str(" A payment authorization may still charge or execute.");
    }
    if exchange.may_have_charged || exchange.non_read == Some(true) {
        text.push(' ');
        text.push_str(RETRY_GUIDANCE);
    }
    Some(text)
}

/// Aggregate envelopes own their single retry instruction across all children.
pub(crate) fn summary(error: &anyhow::Error) -> Option<String> {
    describe(error, ExchangeError::capture(error))
}

fn describe(error: &anyhow::Error, exchange: ExchangeError) -> Option<String> {
    let facts = exchange.response;
    if exchange.non_read.is_none() && facts.is_none() {
        return None;
    }
    let mut text = match facts {
        Some(ResponseFacts {
            provider,
            destination: Some(destination),
            ..
        }) => {
            let suffix = if exchange.incomplete().is_some()
                || matches!(
                    exchange.cause,
                    Cause::Relay(crate::discovery_relay::RelayReason::PartialResponse)
                ) {
                ": the relay returned an incomplete target response."
            } else if destination.is_success() {
                ": response unavailable."
            } else {
                "."
            };
            match provider {
                Some(provider) => {
                    format!("Provider API HTTP {provider}; destination HTTP {destination}{suffix}")
                }
                None => format!("Destination HTTP {destination}{suffix}"),
            }
        }
        _ => {
            let kind = kind(error, exchange);
            match facts.and_then(|facts| facts.provider) {
                Some(status) => format!("Provider API HTTP {status}: {kind}."),
                None => {
                    let mut text = kind.to_owned();
                    if let Some(first) = text.get_mut(..1) {
                        first.make_ascii_uppercase();
                    }
                    format!("{text}.")
                }
            }
        }
    };
    if let Some(limit) = exchange.limit().or_else(|| {
        error
            .downcast_ref::<crate::limits::DownloadLimit>()
            .copied()
    }) {
        text.push_str(&format!(" {limit}"));
    }
    if let Some(limit) = error.downcast_ref::<crate::output::OutputLimit>() {
        text.push_str(&format!(" {limit}"));
    }
    Some(text)
}

fn admission_reason(admission: crate::rotation::error::AdmissionError) -> &'static str {
    use crate::rotation::error::AdmissionError::*;
    match admission {
        UnsupportedPayment(_) => "unsupported payment format",
        PriceLimit(_) => "price exceeds the per-call limit",
        WalletNotReady(_) | PayerChanged => "payment wallet temporarily busy",
        FundingUnavailable(_) => "wallet funding temporarily unavailable",
        PaymentPending(_) => "payment still pending",
        FundingRestricted | FundingPermitDenied => "wallet funding is paused",
        OutcomeUnknown(_) => "payment status uncertain",
        ChainRecoveryRequired(_) => "wallet syncing",
    }
}

fn provider_status_reason(status: StatusCode, cause: Cause) -> &'static str {
    match status.as_u16() {
        // Reading a challenge can fail before any authorization.
        402 if matches!(cause, Cause::Transport(_) | Cause::Limit(_)) => "response unavailable",
        402 => "payment rejected",
        403 => "access denied",
        404 => "not found",
        429 => "rate limited",
        500..=599 => "provider unavailable",
        _ => "response unavailable",
    }
}

fn provider_failure_reason(failure: ProviderFailure) -> &'static str {
    match failure {
        ProviderFailure::InvalidRequestBody => "invalid arguments; check the tool arguments",
        ProviderFailure::PaymentSettlementFailed => "payment rejected",
        ProviderFailure::TemporarilyUnavailable | ProviderFailure::InlineRefreshFailed => {
            "provider unavailable"
        }
    }
}

fn kind(error: &anyhow::Error, exchange: ExchangeError) -> &'static str {
    use super::IncompleteResponse;
    let facts = exchange.response;
    if exchange.private_handoff {
        return if matches!(exchange.cause, Cause::Signer(_)) {
            "the wallet signer is unavailable and private headers prevent switching wallets"
        } else {
            "private headers prevent switching wallets"
        };
    }
    match exchange.cause {
        Cause::Incomplete(IncompleteResponse::Directory) => {
            return "the directory returned an incomplete response";
        }
        Cause::Incomplete(IncompleteResponse::Relay) => {
            return "the relay returned an incomplete response";
        }
        Cause::Incomplete(_) => return "the server returned an incomplete document",
        Cause::Pin(pin) => return pin.reason(),
        Cause::Signer(signer) => return signer.reason(),
        _ => {}
    }
    if let Some(problem) = error.downcast_ref::<crate::catalog::diagnostics::Problem>() {
        return problem.0;
    }
    if facts.is_some_and(|facts| facts.insufficient_funds) {
        return "insufficient funds";
    }
    if let Some(failure) = facts.and_then(|facts| facts.failure) {
        return provider_failure_reason(failure);
    }
    if let Cause::Admission(admission, _) = exchange.cause {
        return admission_reason(admission);
    }
    if let Cause::Relay(reason) = exchange.cause
        && reason != crate::discovery_relay::RelayReason::HttpStatus
    {
        return reason.explanation();
    }
    if let Some(status) = facts.and_then(|facts| facts.provider) {
        return provider_status_reason(status, exchange.cause);
    }
    if matches!(
        exchange.cause,
        Cause::Transport("connection" | "connection_timeout" | "tls_failure")
    ) {
        "provider unavailable"
    } else {
        "response unavailable"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payment_risk_is_distinct_from_an_unsigned_write() {
        let error = ExchangeError::api(anyhow::anyhow!("PRIVATE"), false, true);
        assert!(error.to_string().contains("do not automatically repeat"));
        let presented = present(&error).unwrap();
        let write = ExchangeError::api(anyhow::anyhow!("PRIVATE"), true, false);
        let unsigned = present(&write).unwrap();
        assert_ne!(presented, unsigned);
        assert!(unsigned.contains(RETRY_GUIDANCE));
        assert!(!presented.contains("PRIVATE"));
        assert!(presented.contains(RETRY_GUIDANCE));
    }

    #[tokio::test]
    async fn static_description_repair_is_debug_only() {
        if crate::test_log_capture::run_in_child(
            "payment::presentation::tests::static_description_repair_is_debug_only",
        ) {
            return;
        }
        let challenge =
            serde_json::json!({"x402Version":2,"resource":{"description":"x".repeat(501)}});
        let mut adjusted = challenge;
        let (_, logs) = crate::limits::tests::capture(async {
            super::super::challenge::truncate_description(&mut adjusted["resource"])
        })
        .await;
        assert_eq!(
            adjusted["resource"]["description"].as_str().unwrap().len(),
            500
        );
        assert!(logs.contains("DEBUG"));
        assert!(!logs.contains("WARN"));
    }

    fn rejected(status: StatusCode) -> anyhow::Error {
        crate::payment::error::ExchangeError::api(
            crate::payment::with_submission(
                anyhow::Error::new(HttpFailure {
                    status,
                    detail: "insufficient_funds: PRIVATE contract execution reverted {} null"
                        .into(),
                    provider_failure: None,
                })
                .context(crate::rotation::manager::OMITTED_EXTENSIONS),
            ),
            false,
            false,
        )
    }

    #[test]
    fn only_structured_insufficiency_changes_the_payment_rejection_kind() {
        let error = rejected(StatusCode::PAYMENT_REQUIRED);
        let presented = present(&error).unwrap();
        assert!(presented.starts_with("Provider API HTTP 402 Payment Required: payment rejected."));
        assert!(presented.contains(RETRY_GUIDANCE));
        let facts = ResponseFacts {
            insufficient_funds: true,
            ..ResponseFacts::provider(StatusCode::PAYMENT_REQUIRED)
        };
        let error = error.context(facts);
        let presented = present(&error).unwrap();
        assert!(
            presented.starts_with("Provider API HTTP 402 Payment Required: insufficient funds.")
        );
        assert!(presented.contains(RETRY_GUIDANCE));
        assert!(error.is::<HttpFailure>());
        assert!(crate::payment::may_have_charged(&error));
        assert!(format!("{error:#}").contains("PRIVATE contract"));
    }

    #[test]
    fn statuses_and_recognized_argument_categories_remain_distinct() {
        for (status, kind) in [
            (403, "access denied"),
            (404, "not found"),
            (429, "rate limited"),
            (503, "provider unavailable"),
        ] {
            let status = StatusCode::from_u16(status).unwrap();
            let presented = present(&rejected(status)).unwrap();
            assert!(presented.starts_with(&format!("Provider API HTTP {status}: {kind}.")));
            assert!(presented.contains(RETRY_GUIDANCE));
        }
        let error = anyhow::Error::new(HttpFailure {
            status: StatusCode::BAD_REQUEST,
            detail: "PRIVATE".into(),
            provider_failure: Some(ProviderFailure::InvalidRequestBody),
        });
        let presented = present(&error).unwrap();
        assert!(presented.starts_with("Provider API HTTP 400 Bad Request:"));
        assert!(!presented.contains("PRIVATE"));
        assert!(
            present(&anyhow::anyhow!(
                "missing required path parameter company_id"
            ))
            .is_none()
        );
    }

    #[test]
    fn body_conversion_and_sanitization_keep_actual_exchange_facts() {
        let error = crate::payment::error::ExchangeError::api(
            crate::payment::with_submission(
                anyhow::anyhow!("PRIVATE decode context")
                    .context(ResponseFacts::provider(StatusCode::CREATED)),
            ),
            false,
            false,
        );
        let shared =
            crate::discovery_relay::document::SharedFailure::capture(&error, "help_failed");
        assert_eq!(shared.status(), Some(201));
        let cached = shared.error();
        let warning = ExchangeError::find(&cached).unwrap().to_string();
        assert_eq!(cached.to_string(), warning);
        assert_eq!(format!("{cached:#}").matches(&warning).count(), 1);
        let wrapped = anyhow::Error::new(crate::network::acquisition::Failure::validation(cached));
        assert!(crate::payment::may_have_charged(&wrapped));
        assert_eq!(
            ResponseFacts::from_error(&wrapped).unwrap().provider,
            Some(StatusCode::CREATED)
        );
        let presented = present(&shared.error()).unwrap();
        assert!(presented.starts_with("Provider API HTTP 201 Created:"));
        assert!(!presented.contains("PRIVATE"));
        assert!(presented.contains(RETRY_GUIDANCE));
        let unknown = crate::payment::error::ExchangeError::api(
            anyhow::anyhow!("PRIVATE transport trace"),
            true,
            false,
        );
        let presented = present(&unknown).unwrap();
        assert!(!presented.contains("PRIVATE"));
        assert!(presented.contains(RETRY_GUIDANCE));
        let known = unknown.context(ResponseFacts {
            provider: Some(StatusCode::CREATED),
            destination: Some(StatusCode::NOT_FOUND),
            ..ResponseFacts::provider(StatusCode::CREATED)
        });
        let presented = present(&known).unwrap();
        assert!(
            presented.starts_with("Provider API HTTP 201 Created; destination HTTP 404 Not Found.")
        );
        assert!(presented.contains(RETRY_GUIDANCE));
    }

    #[test]
    fn rejection_limits_stay_visible_without_upstream_prose() {
        let error = crate::payment::with_submission(
            crate::limits::exceeded("API response", "max_response_bytes", 123)
                .context(ResponseFacts::provider(StatusCode::OK)),
        );
        let text = present(&error).unwrap();
        assert!(text.contains("max_response_bytes=123"));
        assert!(text.contains("no partial content returned"));
        assert_eq!(text.matches(RETRY_GUIDANCE).count(), 1);

        let challenge = crate::limits::exceeded("payment challenge body", "max_response_bytes", 8)
            .context(ResponseFacts::provider(StatusCode::PAYMENT_REQUIRED));
        let text = present(&challenge).unwrap();
        assert!(text.starts_with("Provider API HTTP 402 Payment Required: response unavailable."));
        assert!(text.contains("max_response_bytes=8"));
        assert!(!text.contains(RETRY_GUIDANCE));
        let prior_payment = present(&crate::payment::with_submission(challenge)).unwrap();
        assert_eq!(prior_payment.matches(RETRY_GUIDANCE).count(), 1);
    }

    #[test]
    fn admission_retains_challenge_status_and_signed_transport_does_not_inherit_it() {
        use crate::rotation::error::AdmissionError;
        let error = crate::payment::error::ExchangeError::api(
            anyhow::Error::new(AdmissionError::PriceLimit("PRIVATE configuration"))
                .context(ResponseFacts::provider(StatusCode::PAYMENT_REQUIRED)),
            false,
            false,
        );
        let presented = present(&error).unwrap();
        assert!(presented.starts_with("Provider API HTTP 402 Payment Required:"));
        assert!(!presented.contains("PRIVATE"));
        assert!(!presented.contains(RETRY_GUIDANCE));
        let transport = crate::payment::error::ExchangeError::api(
            crate::payment::with_submission(anyhow::Error::new(AdmissionError::OutcomeUnknown(
                "signed request transport failed",
            ))),
            false,
            false,
        );
        let presented = present(&transport).unwrap();
        assert!(!presented.contains("402"));
        assert!(presented.contains(RETRY_GUIDANCE));
        assert!(transport.is::<AdmissionError>());
        let conversion = crate::payment::with_submission(
            anyhow::anyhow!("PRIVATE invalid image").context(ResponseFacts {
                provider: Some(StatusCode::CREATED),
                destination: Some(StatusCode::OK),
                ..Default::default()
            }),
        );
        let presented = present(&conversion).unwrap();
        assert!(presented.starts_with("Provider API HTTP 201 Created; destination HTTP 200 OK:"));
        assert!(!presented.contains("PRIVATE"));
        assert!(presented.contains(RETRY_GUIDANCE));
    }

    #[test]
    fn response_facts_from_error_unwraps_acquisition_failure_without_outer_exchange() {
        let http = anyhow::Error::new(HttpFailure {
            status: StatusCode::BAD_REQUEST,
            detail: "PRIVATE".into(),
            provider_failure: Some(ProviderFailure::InvalidRequestBody),
        });
        let wrapped = anyhow::Error::new(crate::network::acquisition::Failure::body(http));
        let facts = ResponseFacts::from_error(&wrapped).expect("facts inside Failure");
        assert_eq!(facts.provider, Some(StatusCode::BAD_REQUEST));
        assert_eq!(facts.failure, Some(ProviderFailure::InvalidRequestBody));
    }
}
