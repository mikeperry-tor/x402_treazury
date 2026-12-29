//! Exchange facts safe to retain across aliases and shared document requests.
use super::{HttpFailure, IncompleteResponse, PinError, ResponseFacts, WalletSignerFailure};
use crate::{
    discovery_relay::{RelayFailure, RelayReason},
    network::acquisition::Failure,
    rotation::error::AdmissionError,
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Cause {
    Transport(&'static str),
    Http,
    Incomplete(IncompleteResponse),
    Limit(crate::limits::DownloadLimit),
    Complexity,
    Pin(PinError),
    Admission(AdmissionError, Option<&'static str>),
    Signer(WalletSignerFailure),
    Private,
    Authority,
    Draining,
    Relay(RelayReason),
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Attribution {
    Origin,
    RelayService,
    RelayTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Unsigned,
    Signed,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ExchangeError {
    pub attribution: Attribution,
    pub phase: Phase,
    pub definitive: bool,
    pub cause: Cause,
    pub response: Option<ResponseFacts>,
    pub status: Option<u16>,
    pub non_read: Option<bool>,
    pub private_handoff: bool,
    pub may_have_charged: bool,
    pub retry_after: Option<crate::network::RetryAfter>,
    pub advance: bool,
}

// Even a static admission detail may originate outside the payment owner.
fn category(error: &AdmissionError) -> AdmissionError {
    use AdmissionError::*;
    match error {
        UnsupportedPayment(_) => UnsupportedPayment(""),
        PriceLimit(_) => PriceLimit(""),
        PaymentPending(_) => PaymentPending(""),
        WalletNotReady(_) => WalletNotReady(""),
        FundingUnavailable(_) => FundingUnavailable(""),
        OutcomeUnknown(_) => OutcomeUnknown(""),
        ChainRecoveryRequired(_) => ChainRecoveryRequired(""),
        other => *other,
    }
}

impl Cause {
    fn classify(error: &anyhow::Error) -> Self {
        if error.is::<crate::server::work::WorkDraining>() {
            return Self::Draining;
        }
        if error.is::<crate::qualification::RetryAuthorityDenied>() {
            return Self::Authority;
        }
        if let Some(partial) = error.downcast_ref::<IncompleteResponse>() {
            return Self::Incomplete(*partial);
        }
        if let Some(limit) = error.downcast_ref::<crate::limits::DownloadLimit>() {
            return Self::Limit(*limit);
        }
        if let Some(relay) = RelayFailure::retained(error) {
            return relay.cause();
        }
        if let Some(pin) = error.downcast_ref::<PinError>() {
            return Self::Pin(*pin);
        }
        if let Some(signer) = error.downcast_ref::<WalletSignerFailure>() {
            return Self::Signer(*signer);
        }
        if let Some(admission) = error.downcast_ref::<AdmissionError>() {
            return Self::Admission(
                category(admission),
                error
                    .downcast_ref::<reqwest::Error>()
                    .map(super::diagnostics::transport_reason),
            );
        }
        if error.is::<crate::catalog::expansion::ComplexityLimit>() {
            return Self::Complexity;
        }
        if let Some(http) = error.downcast_ref::<reqwest::Error>()
            && !http.is_status()
        {
            return Self::Transport(super::diagnostics::transport_reason(http));
        }
        if error.is::<HttpFailure>()
            || error.is::<reqwest::Error>()
            || error.is::<crate::discovery_relay::document::DocumentStatus>()
        {
            return Self::Http;
        }
        Self::Other
    }

    pub fn transport(self) -> Option<&'static str> {
        match self {
            Self::Transport(code) | Self::Admission(_, Some(code)) => Some(code),
            _ => None,
        }
    }
    pub fn code(self) -> &'static str {
        use AdmissionError::*;
        match self {
            Self::Transport(reason) => reason,
            Self::Http => "http_status",
            Self::Incomplete(_) => "partial_response",
            Self::Limit(_) => "download_limit",
            Self::Complexity => "catalog_complexity",
            Self::Pin(pin) => pin.code(),
            Self::Signer(_) => "damaged_payment_signer",
            Self::Private => "private_payer_handoff",
            Self::Authority => "qualification_authority",
            Self::Draining => "work_draining",
            Self::Relay(reason) => reason.code(),
            Self::Other => "payment_or_response",
            Self::Admission(error, _) => match error {
                PayerChanged => "payer_changed",
                UnsupportedPayment(_) => "unsupported_payment",
                PriceLimit(_) => "price_limit",
                PaymentPending(_) => "payment_pending",
                WalletNotReady(_) => "wallet_not_ready",
                FundingUnavailable(_) => "funding_unavailable",
                FundingRestricted | FundingPermitDenied => "funding_denied",
                OutcomeUnknown(_) => "payment_outcome_unknown",
                ChainRecoveryRequired(_) => "chain_recovery_required",
            },
        }
    }

    pub(crate) fn explanation(self) -> &'static str {
        use AdmissionError::*;
        match self {
            Self::Pin(pin) => pin.reason(),
            Self::Relay(reason) => reason.explanation(),
            Self::Private => "Private headers prevent switching payment wallets",
            Self::Signer(_) => "The wallet signer could not be loaded",
            Self::Http => "The server returned an unsuccessful HTTP status",
            Self::Transport(reason) => match reason {
                "tls_failure" => "The secure connection failed TLS validation or negotiation",
                "connection_timeout" => "The connection to the server or proxy timed out",
                "read_inactivity" => {
                    "The server stopped sending data before the response was complete"
                }
                "connection" => "Could not connect to the server or configured proxy",
                "body" => "The response body could not be read completely",
                "decode" => "The server response could not be decoded",
                "request_construction" => "The HTTP request could not be constructed",
                "transport" => "The HTTP request or response failed during transport",
                _ => {
                    "The requested content could not be retrieved or processed; no further cause information is available"
                }
            },
            Self::Limit(_) => "The response exceeded the configured download limit",
            Self::Incomplete(_) => "The server did not deliver a complete response",
            Self::Complexity => {
                "The relay catalog exceeds structural safety bounds: depth 64, 500000 nodes or 67108864 traversal/copy bytes"
            }
            Self::Authority => "Wallet funding is paused",
            Self::Draining => "The listener or work owner is shutting down",
            Self::Admission(error, _) => match error {
                FundingRestricted | FundingPermitDenied => "Wallet funding is paused",
                PayerChanged | WalletNotReady(_) => "Payment wallet temporarily busy",
                UnsupportedPayment(_) => "Unsupported payment format",
                PriceLimit(_) => "Price exceeds the per-call limit",
                PaymentPending(_) => "Payment still pending",
                FundingUnavailable(_) => "Wallet funding temporarily unavailable",
                OutcomeUnknown(_) => "Payment status uncertain",
                ChainRecoveryRequired(_) => "Wallet syncing",
            },
            Self::Other => {
                "The requested content could not be retrieved or processed; no further cause information is available"
            }
        }
    }
}

pub(super) fn unsigned_failure(error: anyhow::Error, common_transport: bool) -> Failure {
    // After dispatch, even a TLS failure can follow execution of a write.
    let setup = error
        .downcast_ref::<reqwest::Error>()
        .is_some_and(|http| http.is_connect() && crate::network::tls_failure(http));
    let mut failure = match error.downcast_ref::<IncompleteResponse>() {
        Some(IncompleteResponse::Relay) => Failure::relay_envelope(error),
        Some(_) => Failure::validation(error),
        None => Failure::body(error),
    };
    if !common_transport {
        failure.retry &= setup;
        failure.fallback = false;
    }
    failure
}

/// The active caller owns its original diagnostic until the API returns.
/// Only the redacted exchange may pass to another waiter or a relay.
pub(super) struct CallFailure {
    pub facts: ExchangeError,
    pub diagnostic: anyhow::Error,
}
pub(super) type CallResult<T> = Result<T, CallFailure>;

impl From<anyhow::Error> for CallFailure {
    fn from(diagnostic: anyhow::Error) -> Self {
        Self {
            facts: ExchangeError::capture(&diagnostic),
            diagnostic,
        }
    }
}

impl CallFailure {
    pub fn private_handoff(mut self) -> Self {
        self.facts.private_handoff = true;
        if !matches!(self.facts.cause, Cause::Signer(_)) {
            self.facts.cause = Cause::Private;
        }
        self
    }
    pub fn refused(facts: ResponseFacts) -> Self {
        Self::from(anyhow::anyhow!("private headers cannot follow another wallet").context(facts))
            .private_handoff()
    }
    pub fn finish(
        mut self,
        attempt: &super::Attempt,
        method: super::MethodRetryPolicy,
        relay: bool,
    ) -> Self {
        self.facts.non_read = Some(method.non_read);
        self.facts.may_have_charged |= attempt.progress.possible();
        if self.facts.attribution == Attribution::Origin {
            self.facts.phase = attempt.phase;
            if self
                .facts
                .response
                .is_some_and(|facts| facts.destination.is_some())
            {
                self.facts.attribution = Attribution::RelayTarget;
            }
        }
        if relay {
            self.facts = self.facts.service(&self.diagnostic);
        }
        self
    }
    pub fn into_diagnostic(self) -> anyhow::Error {
        // The task owner can refuse new work before an exchange starts.
        if self.facts.non_read.is_none()
            && !self.facts.may_have_charged
            && matches!(self.facts.cause, Cause::Other)
        {
            return self.diagnostic;
        }
        let correction = self
            .diagnostic
            .downcast_ref::<crate::catalog::diagnostics::Problem>()
            .map(|p| p.0);
        let error = self.diagnostic.context(self.facts);
        match correction {
            Some(problem) if !self.facts.may_have_charged => {
                error.context(crate::catalog::diagnostics::Problem(problem))
            }
            _ => error,
        }
    }
}

impl ExchangeError {
    pub(crate) fn api(error: anyhow::Error, non_read: bool, submitted: bool) -> anyhow::Error {
        if let Some(existing) = error.downcast_ref::<Self>()
            && existing.non_read == Some(non_read)
            && (!submitted || existing.may_have_charged)
        {
            return error;
        }
        let mut failure = CallFailure::from(error);
        failure.facts.non_read = Some(non_read);
        failure.facts.may_have_charged |= submitted;
        failure.into_diagnostic()
    }

    pub fn capture(outer: &anyhow::Error) -> Self {
        let mut value = Self::from_source(outer);
        if let Some(facts) = ResponseFacts::from_error(outer) {
            value.response = Some(facts);
            value.status = facts
                .destination
                .or(facts.provider)
                .map(|status| status.as_u16())
                .or(value.status);
        }
        value
    }

    /// Only the relay service can authorize advancement to a distinct entry.
    fn service(self, error: &anyhow::Error) -> Self {
        let mut value = self;
        value.attribution = Attribution::RelayService;
        value.definitive = !value.may_have_charged;
        if let Some(failure) = error.downcast_ref::<Failure>() {
            value.advance = failure.fallback
                || failure.kind == crate::network::acquisition::FailureKind::RelayEnvelope;
            return value;
        }
        value.advance = match value.cause {
            Cause::Http | Cause::Incomplete(IncompleteResponse::Relay) => true,
            Cause::Transport(_) | Cause::Admission(AdmissionError::OutcomeUnknown(_), _) => error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(crate::network::eligible_retry_transport),
            _ => false,
        };
        value
    }

    pub(crate) fn limit(self) -> Option<crate::limits::DownloadLimit> {
        match self.cause {
            Cause::Limit(limit) => Some(limit),
            _ => None,
        }
    }

    pub(crate) fn incomplete(self) -> Option<IncompleteResponse> {
        match self.cause {
            Cause::Incomplete(partial) => Some(partial),
            _ => None,
        }
    }

    pub(crate) fn relay(self) -> Option<RelayFailure> {
        match self.cause {
            Cause::Relay(reason) => Some(RelayFailure::from_reason(reason, self.status)),
            _ => None,
        }
    }

    pub(crate) fn effective_status(self) -> Option<u16> {
        self.response
            .and_then(|facts| facts.destination.or(facts.provider))
            .map(|status| status.as_u16())
            .or(self.status)
    }

    pub(crate) fn find(error: &anyhow::Error) -> Option<Self> {
        // `anyhow::Error::downcast_ref` unwraps `.context(Self)` wrappers, while
        // `error.chain()` reaches concrete `Self` or nested `Failure` wrappers
        // behind an `Error::source()` boundary.
        error
            .downcast_ref::<Self>()
            .copied()
            .or_else(|| crate::discovery_relay::retained_exchange(error))
            .or_else(|| {
                error.chain().find_map(|cause| {
                    cause.downcast_ref::<Self>().copied().or_else(|| {
                        cause
                            .downcast_ref::<Failure>()
                            .and_then(|f| Self::find(&f.error))
                    })
                })
            })
    }

    fn from_source(outer: &anyhow::Error) -> Self {
        if let Some(saved) = Self::find(outer) {
            return saved;
        }
        let acquisition = outer.downcast_ref::<Failure>();
        let error = acquisition.map_or(outer, |failure| &failure.error);
        let cause = Cause::classify(error);
        let response = ResponseFacts::from_error(error);
        let status = match cause {
            Cause::Incomplete(IncompleteResponse::Document(s) | IncompleteResponse::Catalog(s)) => {
                Some(s)
            }
            _ => None,
        }
        .or_else(|| RelayFailure::retained(error).and_then(|relay| relay.status()))
        .or_else(|| {
            error
                .downcast_ref::<crate::discovery_relay::document::DocumentStatus>()
                .map(|s| s.0)
        })
        .or_else(|| {
            error
                .downcast_ref::<reqwest::Error>()
                .and_then(|e| e.status())
                .map(|s| s.as_u16())
        })
        .or_else(|| {
            response
                .and_then(|facts| facts.provider)
                .map(|s| s.as_u16())
        });
        Self {
            attribution: Attribution::Origin,
            phase: Phase::Unsigned,
            definitive: true,
            cause,
            response,
            status,
            private_handoff: false,
            non_read: None,
            may_have_charged: false,
            retry_after: acquisition.and_then(|f| f.retry_after),
            advance: acquisition.is_some_and(|failure| failure.fallback),
        }
    }
}

impl std::fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.may_have_charged {
            return f.write_str("A payment may already have settled or may still charge; do not automatically repeat this call");
        }
        if self.non_read.is_some() {
            return f.write_str("API execution failed");
        }
        f.write_str(self.cause.code())
    }
}
impl std::error::Error for ExchangeError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery_relay::document::SharedFailure;
    use crate::network::RetryAfter;
    use reqwest::StatusCode;

    #[test]
    fn shared_errors_preserve_safe_diagnoses_without_original_details() {
        for (inner, code) in [
            (
                anyhow::Error::new(WalletSignerFailure::Unseal),
                "damaged_payment_signer",
            ),
            (
                anyhow::Error::new(AdmissionError::PriceLimit("PRIVATE")),
                "price_limit",
            ),
            (
                anyhow::Error::new(PinError::DuplicateHeaders),
                PinError::DuplicateHeaders.code(),
            ),
            (
                CallFailure::refused(ResponseFacts::default()).into_diagnostic(),
                "private_payer_handoff",
            ),
            (
                anyhow::Error::new(IncompleteResponse::Relay),
                "partial_response",
            ),
            (
                anyhow::Error::new(IncompleteResponse::Document(206)),
                "partial_response",
            ),
        ] {
            let error =
                crate::payment::error::ExchangeError::api(inner.context("PRIVATE"), false, false);
            let shared = SharedFailure::capture(&error, "unavailable");
            let cached = shared.error();
            assert_eq!(RelayFailure::from_error(&cached).kind(), code);
            assert_eq!(
                crate::payment::present_api_error(&error),
                crate::payment::present_api_error(&cached)
            );
            assert!(!format!("{shared:?} {cached:#}").contains("PRIVATE"));
        }
    }

    #[test]
    fn relay_service_status_cannot_override_a_local_refusal() {
        let http = || {
            anyhow::Error::new(HttpFailure {
                status: StatusCode::PAYMENT_REQUIRED,
                detail: "PRIVATE".into(),
                provider_failure: None,
            })
        };
        for denied in [
            Failure::local(http()),
            Failure::validation(http()),
            Failure::local(http().context(AdmissionError::FundingPermitDenied)),
        ] {
            let error: anyhow::Error = denied.into();
            assert!(!ExchangeError::capture(&error).service(&error).advance);
        }
        let mut service =
            Failure::status(http(), StatusCode::SERVICE_UNAVAILABLE, &Default::default());
        service.retry_after = Some(RetryAfter::BeyondClock);
        let exchange = ExchangeError::capture(&crate::payment::with_submission(
            anyhow::Error::new(service),
        ));
        assert!(exchange.advance && exchange.may_have_charged);
        assert!(matches!(
            exchange.retry_after,
            Some(RetryAfter::BeyondClock)
        ));
        assert!(!format!("{exchange:?}").contains("PRIVATE"));
    }

    #[test]
    fn find_recovers_context_exchange_inside_acquisition_failure() {
        let inner = ExchangeError::api(
            anyhow::Error::new(IncompleteResponse::Relay).context("PRIVATE"),
            true,
            true,
        );
        let wrapped: anyhow::Error = Failure::body(inner).into();
        let found = ExchangeError::find(&wrapped).expect("context ExchangeError inside Failure");
        assert!(found.may_have_charged);
        assert_eq!(found.non_read, Some(true));
        assert!(found.incomplete().is_some());
        let captured = ExchangeError::capture(&wrapped);
        assert!(captured.may_have_charged);
        assert_eq!(captured.non_read, Some(true));
        assert_eq!(captured.cause.code(), found.cause.code());
    }
}
