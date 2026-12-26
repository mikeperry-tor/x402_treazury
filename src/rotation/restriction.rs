//! Process-local funding restrictions. Never grants authority.
use super::error::AdmissionError;
use anyhow::Result;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FundingRestriction {
    #[default]
    Ordinary,
    /// Ordinary auto_fund=false: reconcile accepted work without new funding.
    Paused,
    /// Existing payments/reconciliation remain possible; no new allocation or ZEC spend.
    DenyNewFunding,
}
impl FundingRestriction {
    pub(crate) fn require_new_funding(self, action: &'static str) -> Result<()> {
        if self == Self::DenyNewFunding {
            tracing::warn!(
                action,
                code = "qualification_funding_denied",
                "New wallet funding denied by the current owner restriction; existing active-wallet calls and reconciliation remain available"
            );
            anyhow::bail!(AdmissionError::FundingRestricted);
        }
        if self == Self::Paused {
            anyhow::bail!(super::error::FundingCondition::Disabled);
        }
        Ok(())
    }
}

/// Allocation/preparation restriction installed before managed pool setup by a
/// supervised owner. Implementations must durably reserve the complete batch
/// before returning, and reuse job IDs for the same treasury/pool/sequence.
/// A permit never bypasses ordinary payment, quote, or treasury checks.
pub trait FundingPermits: Send + Sync {
    fn validate_treasury(&self, treasury: &str) -> Result<()>;
    /// Called by the exclusive store owner before installing the restriction.
    /// The registry implementation also atomically reserves every missing pool's
    /// enabled reserve claims before any allocation, retaining orphan
    /// permits on restart. These permits do not authorize automatic retirement.
    fn validate_state(&self, state: &crate::qualification::state::QualificationState)
    -> Result<()>;
    fn reserve_allocations(
        &self,
        treasury: &str,
        pool_name: &str,
        sequences: &[i64],
    ) -> Result<Vec<String>>;
    fn check_preparation(&self, treasury: &str, job: &str) -> Result<()>;
    /// Called only before the Store has accepted an immutable preparation intent.
    /// Bind operation/job ownership; input_with_fee is a first proposal observation,
    /// which may differ on a proven unstarted retry and grants no monetary authority.
    fn reserve_preparation(
        &self,
        treasury: &str,
        job: &str,
        operation: &str,
        input_with_fee: u64,
    ) -> Result<()>;
    fn retire_unprepared(&self, treasury: &str, job: &str, operation: &str) -> Result<()>;
}

pub(crate) fn permit_result<T>(result: Result<T>, action: &'static str) -> Result<T> {
    result.map_err(|error| {
        tracing::warn!(action, code = "qualification_funding_denied",
            "funding permit unavailable; no new funding authorized; inspect qualification registry; existing funded active-wallet calls remain available");
        error.context(AdmissionError::FundingPermitDenied)
    })
}
