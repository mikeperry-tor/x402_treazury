//! Stable admission categories, rendered as ordinary MCP tool errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionError {
    PayerChanged,
    UnsupportedPayment(&'static str),
    PriceLimit(&'static str),
    PaymentPending(&'static str),
    WalletNotReady(&'static str),
    FundingUnavailable(&'static str),
    FundingRestricted,
    FundingPermitDenied,
    OutcomeUnknown(&'static str),
    ChainRecoveryRequired(&'static str),
}
impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (code, detail): (&str, &str) = match self {
            Self::PayerChanged => (
                "payer_changed_before_payment",
                "bound payer identity changed before this authorization could be journaled",
            ),
            Self::UnsupportedPayment(s) => ("unsupported_payment", s),
            Self::PriceLimit(s) => ("price_limit", s),
            Self::PaymentPending(s) => ("payment_pending", s),
            Self::WalletNotReady(s) => ("wallet_not_ready", s),
            Self::FundingUnavailable(s) => ("funding_unavailable", s),
            Self::FundingRestricted => (
                "qualification_funding_denied",
                "new funding limit is zero; no replacement wallet or ZEC spend authorized; adequately funded active-wallet calls remain available",
            ),
            Self::FundingPermitDenied => (
                "qualification_funding_denied",
                "funding permit missing, exhausted, changed, or unavailable; inspect the qualification registry; existing funded active-wallet calls remain available",
            ),
            Self::OutcomeUnknown(s) => ("payment_outcome_unknown", s),
            Self::ChainRecoveryRequired(s) => ("chain_recovery_required", s),
        };
        write!(f, "{code}: {detail}")
    }
}
impl std::error::Error for AdmissionError {}

/// Damage to a wallet's own key record found before authorization admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalletSignerFailure {
    InvalidCiphertextType,
    Unseal,
    InvalidKey,
    AddressMismatch,
}
impl WalletSignerFailure {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::InvalidCiphertextType => "the encrypted wallet key has the wrong storage type",
            Self::Unseal => "the encrypted wallet key could not be opened",
            Self::InvalidKey => "the stored wallet key is invalid",
            Self::AddressMismatch => "the stored wallet key belongs to a different address",
        }
    }
}
impl std::fmt::Display for WalletSignerFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}
impl std::error::Error for WalletSignerFailure {}

/// Current-operation observations used for startup assessment. These are not
/// durable spending authority and are never reconstructed from diagnostic prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FundingCondition {
    Disabled,
    QualificationDenied,
    CostLimit,
    AmountLimit,
    AuthenticationRequired,
    InsufficientFunds,
    Confirming,
    SourceFence(Option<uuid::Uuid>),
    EvidenceInvalid,
}
impl std::fmt::Display for FundingCondition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disabled => "funding_disabled",
            Self::QualificationDenied => "qualification_funding_denied",
            Self::CostLimit => "funding_cost_limit_exceeded",
            Self::AmountLimit => "funding_amount_limit_exceeded",
            Self::AuthenticationRequired => "near_authentication_required",
            Self::InsufficientFunds => "treasury_insufficient_spendable_funds",
            Self::Confirming => "treasury_confirmations_pending",
            Self::SourceFence(_) => "treasury_input_manifest_unreadable",
            Self::EvidenceInvalid => "funding_integrity_conflict",
        })
    }
}
impl std::error::Error for FundingCondition {}

#[derive(Debug)]
pub(crate) struct SourceFenceOwner(pub uuid::Uuid);

impl std::fmt::Display for SourceFenceOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unreadable outgoing input manifest")
    }
}

impl std::error::Error for SourceFenceOwner {}

/// Explains an SDK rejection and distinguishes a bootstrap capital obstruction
/// from recoverable waiting. Never spending or retry authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreasuryFunds {
    Waiting,
    Shortfall,
    Unavailable,
}
impl TreasuryFunds {
    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        error
            .downcast_ref::<Self>()
            .copied()
            .unwrap_or(Self::Unavailable)
    }
}
impl std::fmt::Display for TreasuryFunds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Waiting => "existing ZEC is not yet spendable",
            Self::Shortfall => "observed ZEC is insufficient",
            Self::Unavailable => "ZEC funding assessment unavailable",
        })
    }
}
impl std::error::Error for TreasuryFunds {}
