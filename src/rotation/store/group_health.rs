//! Health reporting from the Store's current observations. These reads never
//! change payment eligibility, allocate a wallet, or advance a funding job.
use super::super::{error::FundingCondition, restriction::FundingRestriction};
use super::{bootstrap::StartupDisposition, *};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FundingService {
    #[default]
    Available,
    BaseUnavailable,
    NearUnavailable,
    TreasuryUnavailable,
    SnapshotUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HealthTrigger {
    Refill,
    Exhausted,
    DamagedSigner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Blocker {
    BaseUnavailable,
    NearUnavailable,
    TreasuryUnavailable,
    SnapshotUnavailable,
    WorkerStopped,
    Paused,
    GroupDisabled,
    IronwoodShortfall,
    NearAuthentication,
    CostLimit,
    AmountLimit,
    SourceFence,
    SourcePublication,
    FundingEvidence,
    UnsettledReserve,
    ReleaseBound,
    DamagedSigner,
    NoEligibleReserve,
}

impl Blocker {
    fn category(self) -> &'static str {
        match self {
            Self::BaseUnavailable => "base_unavailable",
            Self::NearUnavailable => "near_unavailable",
            Self::TreasuryUnavailable => "treasury_unavailable",
            Self::SnapshotUnavailable => "treasury_snapshot_unavailable",
            Self::WorkerStopped => "funding_worker_stopped",
            Self::Paused => "funding_paused",
            Self::GroupDisabled => "funding_group_disabled",
            Self::IronwoodShortfall => "ironwood_shortfall",
            Self::NearAuthentication => "near_authentication_rejected",
            Self::CostLimit => "funding_cost_limit",
            Self::AmountLimit => "funding_amount_limit",
            Self::SourceFence => "unreadable_source_inputs",
            Self::SourcePublication => "source_publication_blocked",
            Self::FundingEvidence => "funding_evidence_unavailable",
            Self::UnsettledReserve => "unsettled_reserve",
            Self::ReleaseBound => "reserve_release_bound",
            Self::DamagedSigner => "damaged_wallet_signer",
            Self::NoEligibleReserve => "no_eligible_reserve",
        }
    }

    fn remedy(self) -> &'static str {
        match self {
            Self::BaseUnavailable => "Correct the Base RPC configuration and restart serving",
            Self::NearUnavailable => "Correct the NEAR funding configuration and restart serving",
            Self::TreasuryUnavailable => "Correct the treasury configuration and restart serving",
            Self::SnapshotUnavailable => {
                "Restore access to the treasury wallet snapshot and restart serving"
            }
            Self::WorkerStopped => {
                "Inspect the funding worker's exit diagnostic and restart serving"
            }
            Self::Paused => "Enable funding.auto_fund and restart serving to resume new funding",
            Self::GroupDisabled => {
                "Correct the wallet group's funding configuration and restart serving"
            }
            Self::IronwoodShortfall => {
                "Use wallet status --config FILE to find the treasury's Ironwood receiver and add ZEC"
            }
            Self::NearAuthentication => "Correct the configured NEAR credentials",
            Self::CostLimit => "Review the configured funding cost limit and the quoted cost",
            Self::AmountLimit => {
                "Review the configured reserve sizing and the provider's minimum amount"
            }
            Self::SourceFence => {
                "Inspect the saved source operations and complete SDK reconciliation"
            }
            Self::SourcePublication => {
                "Restore writable wallet storage while serving can still save the original signed transaction"
            }
            Self::FundingEvidence => {
                "Inspect the funding and source records and restore readable evidence"
            }
            Self::UnsettledReserve => {
                "Inspect the saved swap and its source settlement before replacing the reserve"
            }
            Self::ReleaseBound => {
                "Stop serving and release the reserve slot held by the saved operation"
            }
            Self::DamagedSigner => {
                "Inspect the saved wallet and restore its matching key from a trusted backup"
            }
            Self::NoEligibleReserve => {
                "Inspect the group's saved reserve slots and funding configuration"
            }
        }
    }
}

impl FundingService {
    fn blocker(self) -> Option<Blocker> {
        Some(match self {
            Self::Available => return None,
            Self::BaseUnavailable => Blocker::BaseUnavailable,
            Self::NearUnavailable => Blocker::NearUnavailable,
            Self::TreasuryUnavailable => Blocker::TreasuryUnavailable,
            Self::SnapshotUnavailable => Blocker::SnapshotUnavailable,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Incident {
    blocker: Blocker,
    operation: Option<Uuid>,
}

impl Incident {
    fn new(blocker: Blocker, operation: Option<&str>) -> Self {
        Self {
            blocker,
            operation: operation.and_then(|value| Uuid::parse_str(value).ok()),
        }
    }

    fn remedy(self) -> String {
        let remedy = self.blocker.remedy();
        match (self.blocker, self.operation) {
            (Blocker::ReleaseBound, Some(operation)) => format!(
                "{remedy}. Run wallet recover --config FILE --replace-reserve --operation-id {operation}"
            ),
            (Blocker::SourceFence, Some(operation)) => format!(
                "Stop serving and run wallet recover --config FILE --quarantine-source --operation-id {operation}"
            ),
            _ => remedy.to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefillHealth {
    Advancing,
    Inconclusive,
    Blocked(Incident),
}

#[derive(Debug, Default)]
pub(super) struct Payers {
    pub(super) viable: bool,
    unknown: bool,
    healthy_active_or_ready: bool,
    damaged_signer: bool,
}

#[derive(Debug)]
pub(super) struct GroupHealth {
    group: String,
    payers: Payers,
    refill: RefillHealth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Severity {
    Warn,
    Error,
}

#[derive(Default)]
pub(super) struct HealthReports {
    service: FundingService,
    unpublished_source: Option<Uuid>,
    worker: Option<CancellationToken>,
    emitted: BTreeMap<String, BTreeMap<(Blocker, Option<Uuid>), Severity>>,
}

struct RefillScan {
    candidate: bool,
    confirming: bool,
    blocker: Option<Incident>,
    source_fence: Option<Incident>,
}

fn is_damaged_claim_inventory(error: &anyhow::Error) -> bool {
    error.is::<bootstrap::StartupInventoryError>()
        || error
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|error| matches!(error, rusqlite::Error::InvalidColumnType(..)))
}

fn obstructed_blocker(
    condition: Option<FundingCondition>,
    reason: bootstrap::StartupObstruction,
) -> Blocker {
    match condition {
        Some(FundingCondition::InsufficientFunds) => Blocker::IronwoodShortfall,
        Some(FundingCondition::AuthenticationRequired) => Blocker::NearAuthentication,
        Some(FundingCondition::CostLimit) => Blocker::CostLimit,
        Some(FundingCondition::AmountLimit) => Blocker::AmountLimit,
        Some(FundingCondition::Disabled) => Blocker::Paused,
        Some(FundingCondition::QualificationDenied) => Blocker::GroupDisabled,
        _ if reason == bootstrap::StartupObstruction::OutcomeRequiresReview => {
            Blocker::UnsettledReserve
        }
        _ => Blocker::FundingEvidence,
    }
}

fn classify_refill_path(
    path: &bootstrap::StartupPath,
    ordinary: bool,
    unpublished: Option<Uuid>,
    scan: &mut RefillScan,
) -> bool {
    match path.disposition() {
        StartupDisposition::DestinationReady => {}
        StartupDisposition::Waiting if path.condition == Some(FundingCondition::Confirming) => {
            scan.candidate |= ordinary;
            scan.confirming |= ordinary;
        }
        StartupDisposition::Waiting
            if unpublished.is_none()
                || path.facts.claim_fulfilled
                || path.facts.archived_credit_pending
                || path.facts.source_attempts > 0 =>
        {
            return true;
        }
        StartupDisposition::Waiting => {}
        StartupDisposition::Actionable => scan.candidate |= ordinary,
        StartupDisposition::Obstructed(reason) => {
            if let Some(FundingCondition::SourceFence(operation)) = path.condition {
                if scan
                    .source_fence
                    .is_none_or(|incident| incident.operation.is_none())
                {
                    scan.source_fence = Some(Incident {
                        blocker: Blocker::SourceFence,
                        operation,
                    });
                }
                return false;
            }
            let category = obstructed_blocker(path.condition, reason);
            scan.blocker
                .get_or_insert(Incident::new(category, Some(&path.job.operation_id)));
        }
    }
    false
}

impl Store {
    pub(crate) fn set_source_publication_blocked(&mut self, operation: Option<Uuid>) {
        self.group_health.unpublished_source = operation;
        self.funding_changes.notify_one();
        self.notify_all_capacity_changed();
    }

    pub(crate) fn set_funding_service(&mut self, service: FundingService) {
        self.group_health.service = service;
    }

    pub(crate) fn set_funding_worker(&mut self, worker: CancellationToken) {
        self.group_health.worker = Some(worker);
    }

    pub(crate) fn report_group_health(
        &mut self,
        pool: &str,
        rejected: &[String],
        trigger: HealthTrigger,
    ) -> Result<()> {
        self.report_group_health_at(pool, rejected, trigger, super::super::base::now()?)
    }

    pub(crate) fn report_group_health_at(
        &mut self,
        pool: &str,
        rejected: &[String],
        trigger: HealthTrigger,
        now: u64,
    ) -> Result<()> {
        if trigger == HealthTrigger::DamagedSigner {
            self.funding_changes.notify_one();
        }
        let health = self.group_health_snapshot(pool, rejected, now)?;
        if health.refill == RefillHealth::Advancing || health.payers.healthy_active_or_ready {
            self.group_health.emitted.remove(pool);
            return Ok(());
        }
        if health.payers.viable
            && let Some(seen) = self.group_health.emitted.get_mut(pool)
        {
            seen.retain(|_, severity| *severity < Severity::Error);
        }
        let RefillHealth::Blocked(incident) = health.refill else {
            return Ok(());
        };
        let severity = match trigger {
            HealthTrigger::Refill => Severity::Warn,
            _ if !health.payers.viable && !health.payers.unknown => Severity::Error,
            _ => return Ok(()),
        };
        let seen = self
            .group_health
            .emitted
            .entry(pool.to_owned())
            .or_default();
        let key = (incident.blocker, incident.operation);
        if seen.get(&key).is_some_and(|previous| *previous >= severity) {
            return Ok(());
        }
        seen.insert(key, severity);

        let group = health.group;
        let blocker = incident.blocker.category();
        let operation = incident.operation.map(|id| id.to_string());
        let remedy = incident.remedy();
        match severity {
            Severity::Warn => tracing::warn!(
                service = "managed_wallet",
                group,
                blocker,
                operation,
                remedy,
                impact = "refill_blocked",
                "Managed wallet refill is blocked for group {group}. Paid API calls may run out of available wallets. {remedy}"
            ),
            Severity::Error => tracing::error!(
                service = "managed_wallet",
                group,
                blocker,
                operation,
                remedy,
                impact = "payment_unavailable",
                "Group {group} has no available wallet for paid API calls and its refill is blocked. {remedy}"
            ),
        }
        Ok(())
    }

    pub(super) fn has_group_health_incident(&self, pool: &str) -> bool {
        self.group_health
            .emitted
            .get(pool)
            .is_some_and(|incidents| !incidents.is_empty())
    }

    /// Diagnostics follow the committed role and balance. A damaged key or a
    /// new, pending refresh cannot clear an outage.
    pub(super) fn note_restored_payer(&mut self, pool: &str, wallet: &str) {
        if !self.has_group_health_incident(pool)
            || self.group_health.service == FundingService::BaseUnavailable
        {
            return;
        }
        match self.committed_payer_restoration(pool, wallet) {
            Ok(Some(true)) => {
                self.group_health.emitted.remove(pool);
            }
            Ok(Some(false)) => {
                if let Some(seen) = self.group_health.emitted.get_mut(pool) {
                    seen.retain(|_, severity| *severity < Severity::Error);
                }
            }
            Ok(None) => {}
            Err(_) => tracing::debug!(
                category = "group_health_recovery_read",
                "Could not read restored payment capacity after the balance was saved"
            ),
        }
    }

    fn wallet_viability(
        &self,
        pool: &str,
        wallet: &str,
        address: Option<&str>,
        balance: Option<U256>,
        low: bool,
        payers: &mut Payers,
    ) -> Result<bool> {
        if !self.usable_managed_signer(pool, wallet, address)? {
            payers.damaged_signer = true;
            return Ok(false);
        }
        payers.unknown |= balance.is_none();
        if !balance.is_some_and(|value| value > U256::ZERO) {
            return Ok(false);
        }
        // An estimate awaiting refresh cannot establish that a
        // wallet rejected by an earlier call still has funds.
        if low || self.deferred_balance_refreshes.contains(wallet) {
            payers.unknown = true;
            return Ok(false);
        }
        Ok(true)
    }

    /// Returns `Some(true)` when the wallet restores a healthy ACTIVE or READY
    /// payer, `Some(false)` when it restores a viable RETAINED or low ACTIVE
    /// payer, and `None` when it is not viable.
    fn committed_payer_restoration(&self, pool: &str, wallet: &str) -> Result<Option<bool>> {
        if capacity::payment_ownership(&self.db, pool, wallet)?.is_none() {
            return Ok(None);
        }
        let (role, address, balance, low) = self.db.query_row(
            "SELECT role,address,balance,low_balance FROM wallets WHERE id=?1 AND pool_id=?2",
            params![wallet, pool],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get_ref(1)?.as_str().ok().map(str::to_owned),
                    balances::advisory_balance(row, 2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )?;
        let mut payers = Payers::default();
        if !self.wallet_viability(pool, wallet, address.as_deref(), balance, low, &mut payers)? {
            return Ok(None);
        }
        let healthy = role == "READY"
            || role == "ACTIVE"
                && self
                    .active_wallet_health(pool)?
                    .is_some_and(|active| self.healthy_active(pool, &active));
        Ok(Some(healthy))
    }

    /// The caller supplies the effective payer group captured before dispatch.
    /// The rejected wallets belong to this call, including when SQLite could
    /// not persist its low-balance observations.
    pub(super) fn group_health_snapshot(
        &self,
        pool: &str,
        rejected: &[String],
        now: u64,
    ) -> Result<GroupHealth> {
        let (group, enabled): (String, bool) = self.db.query_row(
            "SELECT name,enabled=1 AND payment_limit IS NOT NULL FROM pools WHERE id=?1",
            [pool],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let service = self.group_health.service;
        let payers = if enabled && service != FundingService::BaseUnavailable {
            self.group_payers(pool, rejected)?
        } else {
            Payers::default()
        };
        let refill = if !enabled {
            RefillHealth::Blocked(Incident::new(Blocker::GroupDisabled, None))
        } else if let Some(blocker) = service.blocker().or_else(|| {
            self.group_health
                .worker
                .as_ref()
                .filter(|worker| worker.is_cancelled())
                .map(|_| Blocker::WorkerStopped)
        }) {
            RefillHealth::Blocked(Incident::new(blocker, None))
        } else if payers.healthy_active_or_ready {
            // Refill facts cannot change this report while the group has a
            // usable reserve or its active wallet is above the threshold.
            RefillHealth::Inconclusive
        } else {
            self.group_refill(pool, &payers, now)?
        };
        Ok(GroupHealth {
            group,
            payers,
            refill,
        })
    }

    pub(super) fn group_payers(&self, pool: &str, rejected: &[String]) -> Result<Payers> {
        let mut query = self.db.prepare(
            "SELECT id,address,balance,low_balance FROM wallets
             WHERE pool_id=?1 AND role=?2 ORDER BY sequence",
        )?;
        let mut payers = Payers::default();
        for role in ["ACTIVE", "READY", "RETAINED"] {
            let mut rows = query.query(params![pool, role])?;
            while let Some(row) = rows.next()? {
                let Some(wallet) = row.get_ref(0)?.as_str().ok() else {
                    continue;
                };
                if rejected.iter().any(|rejected| rejected == wallet)
                    || capacity::payment_ownership(&self.db, pool, wallet)?.is_none()
                {
                    continue;
                }
                let balance = balances::advisory_balance(row, 2)?;
                if !self.wallet_viability(
                    pool,
                    wallet,
                    row.get_ref(1)?.as_str().ok(),
                    balance,
                    row.get::<_, bool>(3)?,
                    &mut payers,
                )? {
                    continue;
                }
                payers.viable = true;
                payers.healthy_active_or_ready = role == "READY"
                    || role == "ACTIVE"
                        && self
                            .active_wallet_health(pool)?
                            .is_some_and(|active| self.healthy_active(pool, &active));
                if role != "ACTIVE" || payers.healthy_active_or_ready {
                    return Ok(payers);
                }
            }
        }
        Ok(payers)
    }

    fn refill_stall_health(
        &self,
        pool: &str,
        ordinary: bool,
        stalls: &[reserve_replacement::ReserveStall],
        blocker: &mut Option<Incident>,
    ) -> Result<bool> {
        let mut urgent = None;
        for stall in stalls {
            if ordinary && stall.release_available {
                let is_urgent = match urgent {
                    Some(value) => value,
                    None => {
                        *urgent.insert(self.refill_wallet_health(pool)?.0 == RefillTier::Urgent)
                    }
                };
                if is_urgent {
                    return Ok(true);
                }
            }
            if stall.aged {
                let category = if stall.release_available {
                    Blocker::UnsettledReserve
                } else {
                    Blocker::ReleaseBound
                };
                blocker.get_or_insert(Incident::new(category, Some(&stall.operation)));
            }
        }
        Ok(false)
    }

    fn scan_refill_claims(
        &self,
        pool: &str,
        ordinary: bool,
        unpublished: Option<Uuid>,
        stalls: &[reserve_replacement::ReserveStall],
        scan: &mut RefillScan,
    ) -> Result<bool> {
        let claims = match self.startup_claims(pool) {
            Ok(claims) => claims,
            Err(error) if is_damaged_claim_inventory(&error) => {
                scan.blocker
                    .get_or_insert(Incident::new(Blocker::FundingEvidence, None));
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        for claim in claims {
            let paths = match self.startup_claim_paths(pool, std::slice::from_ref(&claim)) {
                Ok(paths) => paths,
                Err(error) => match error.downcast_ref::<scheduling::MalformedFunding>() {
                    Some(damaged) => {
                        scan.blocker.get_or_insert(Incident::new(
                            Blocker::FundingEvidence,
                            Some(&damaged.operation),
                        ));
                        continue;
                    }
                    None if is_damaged_claim_inventory(&error) => {
                        scan.blocker
                            .get_or_insert(Incident::new(Blocker::FundingEvidence, None));
                        continue;
                    }
                    None => return Err(error),
                },
            };
            for path in paths {
                if stalls
                    .iter()
                    .any(|stall| stall.aged && stall.job == path.job.id)
                {
                    continue;
                }
                if classify_refill_path(&path, ordinary, unpublished, scan) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn group_refill(&self, pool: &str, payers: &Payers, now: u64) -> Result<RefillHealth> {
        let restriction = self.funding_restriction;
        let unpublished = self.group_health.unpublished_source;
        let ordinary = unpublished.is_none()
            && restriction == FundingRestriction::Ordinary
            && self.funding_permits.is_none();
        let mut scan = RefillScan {
            candidate: ordinary && self.has_refill_vacancy(pool)?,
            confirming: false,
            blocker: None,
            source_fence: None,
        };
        let stalls = self.reserve_stalls(pool, now)?;
        if self.refill_stall_health(pool, ordinary, &stalls, &mut scan.blocker)?
            || self.scan_refill_claims(pool, ordinary, unpublished, &stalls, &mut scan)?
        {
            return Ok(RefillHealth::Advancing);
        }
        if let Some(operation) = unpublished {
            return Ok(RefillHealth::Blocked(Incident {
                blocker: Blocker::SourcePublication,
                operation: Some(operation),
            }));
        }
        if let Some(incident) = scan.source_fence {
            return Ok(RefillHealth::Blocked(incident));
        }
        if self.source_input_reconciliation_pending() && scan.candidate {
            return Ok(RefillHealth::Inconclusive);
        }
        if scan.candidate {
            if scan.confirming || self.saved_spendable_ironwood()? {
                return Ok(RefillHealth::Advancing);
            }
            if scan.blocker.is_none() {
                // No quote-sized SDK assessment or positive spendability has
                // been saved. A free slot alone cannot establish group health.
                return Ok(RefillHealth::Inconclusive);
            }
        }
        let fallback = match restriction {
            FundingRestriction::Paused => Blocker::Paused,
            FundingRestriction::DenyNewFunding => Blocker::GroupDisabled,
            FundingRestriction::Ordinary if payers.damaged_signer => Blocker::DamagedSigner,
            FundingRestriction::Ordinary => Blocker::NoEligibleReserve,
        };
        Ok(RefillHealth::Blocked(
            scan.blocker
                .unwrap_or_else(|| Incident::new(fallback, None)),
        ))
    }

    fn saved_spendable_ironwood(&self) -> Result<bool> {
        let state = self.treasury_sync_state()?;
        Ok(state.sync.is_some_and(|sync| {
            sync.phase == SyncPhase::Ready
                && sync.snapshot_revision == state.snapshot_revision
                && sync.spendable_shielded_zatoshis > 0
                && sync
                    .confirmed_pool_balances_zatoshis
                    .as_ref()
                    .and_then(|pools| pools.ironwood)
                    .is_some()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotation::{near::SwapStatus, store::funding::FundingJob};

    fn fixture() -> Result<(tempfile::TempDir, Store, FundingJob)> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )?;
        let pool = store.ensure_capacity_group(
            "pool",
            &test_support::reserves("2"),
            Some(U256::from(1_000_000)),
            0,
        )?;
        let id = store
            .allocate_capacity_kind(&pool, AllocationKind::Small, true)?
            .context("fixture allocation missing")?;
        let job = store.funding_job(&id)?.context("fixture job missing")?;
        Ok((dir, store, job))
    }

    fn stop_worker(store: &mut Store) {
        let worker = CancellationToken::new();
        store.set_funding_worker(worker.clone());
        worker.cancel();
    }

    #[test]
    fn input_fence_remedy_names_only_the_exact_quarantine_owner() -> Result<()> {
        let (_dir, mut store, job) = fixture()?;
        let owner = Uuid::new_v4();
        store.observe_funding_condition(
            &job.id,
            &job.operation_id,
            Some(FundingCondition::SourceFence(Some(owner))),
        )?;
        let health = store.group_health_snapshot(&job.pool_id, &[], 0)?;
        let RefillHealth::Blocked(incident) = health.refill else {
            anyhow::bail!("fixture did not diagnose the input fence");
        };
        assert_eq!(incident.operation, Some(owner));
        assert!(incident.remedy().contains(&format!(
            "wallet recover --config FILE --quarantine-source --operation-id {owner}"
        )));
        assert!(!incident.remedy().contains(&job.operation_id));
        Ok(())
    }

    #[test]
    fn payer_assessment_excludes_rejected_estimates_and_uses_current_sibling() -> Result<()> {
        let (_dir, mut store, job) = fixture()?;
        let pool = &job.pool_id;
        store.finish_balance(pool, &job.wallet_id, Some(U256::from(10)))?;
        stop_worker(&mut store);
        let rejected = std::slice::from_ref(&job.wallet_id);
        store.report_group_health(pool, rejected, HealthTrigger::Exhausted)?;
        assert_eq!(
            store.group_health.emitted[pool][&(Blocker::WorkerStopped, None)],
            Severity::Error
        );

        // The sibling arrives after the paid call captures its fallback inventory.
        store.configure_capacity_group(
            pool,
            Some(U256::from(1_000_000)),
            0,
            &crate::rotation::test_capacity::two_reserves("2"),
        )?;
        let id = store
            .allocate_capacity_kind(pool, AllocationKind::Large, true)?
            .context("sibling allocation missing")?;
        let sibling = store.funding_job(&id)?.context("sibling job missing")?;
        store.finish_balance(pool, &sibling.wallet_id, Some(U256::ONE))?;
        store.report_group_health(pool, rejected, HealthTrigger::Exhausted)?;
        assert!(!store.group_health.emitted.contains_key(pool));

        store.db.execute(
            "UPDATE wallets SET balance='unknown' WHERE id=?1",
            [&sibling.wallet_id],
        )?;
        let snapshot = store.group_health_snapshot(pool, rejected, 0)?;
        assert!(!snapshot.payers.viable && snapshot.payers.unknown);
        store.report_group_health(pool, rejected, HealthTrigger::Exhausted)?;
        assert!(!store.group_health.emitted.contains_key(pool));

        store.finish_balance(pool, &sibling.wallet_id, Some(U256::ZERO))?;
        store.report_group_health(pool, rejected, HealthTrigger::Exhausted)?;
        assert_eq!(
            store.group_health.emitted[pool][&(Blocker::WorkerStopped, None)],
            Severity::Error
        );
        Ok(())
    }

    #[test]
    fn refill_assessment_uses_current_facts_and_typed_blockers() -> Result<()> {
        let (_dir, mut store, job) = fixture()?;
        let pool = &job.pool_id;
        let refill = |store: &Store| {
            Ok::<_, anyhow::Error>(store.group_health_snapshot(pool, &[], 0)?.refill)
        };
        assert_eq!(refill(&store)?, RefillHealth::Inconclusive);

        for (condition, blocker) in [
            (
                FundingCondition::InsufficientFunds,
                Blocker::IronwoodShortfall,
            ),
            (
                FundingCondition::AuthenticationRequired,
                Blocker::NearAuthentication,
            ),
            (FundingCondition::CostLimit, Blocker::CostLimit),
            (FundingCondition::AmountLimit, Blocker::AmountLimit),
        ] {
            store.observe_funding_condition(&job.id, &job.operation_id, Some(condition))?;
            assert_eq!(
                refill(&store)?,
                RefillHealth::Blocked(Incident::new(blocker, Some(&job.operation_id)))
            );
        }

        store.report_group_health(pool, &[], HealthTrigger::Refill)?;
        assert_eq!(store.group_health.emitted[pool].len(), 1);
        store.observe_funding_condition(
            &job.id,
            &job.operation_id,
            Some(FundingCondition::Confirming),
        )?;
        assert_eq!(refill(&store)?, RefillHealth::Advancing);
        store.report_group_health(pool, &[], HealthTrigger::Exhausted)?;
        assert!(!store.group_health.emitted.contains_key(pool));

        store.pause_new_funding();
        assert_eq!(
            refill(&store)?,
            RefillHealth::Blocked(Incident::new(Blocker::Paused, Some(&job.operation_id)))
        );
        stop_worker(&mut store);
        assert_eq!(
            refill(&store)?,
            RefillHealth::Blocked(Incident::new(Blocker::WorkerStopped, None))
        );
        store.set_funding_service(FundingService::NearUnavailable);
        assert_eq!(
            refill(&store)?,
            RefillHealth::Blocked(Incident::new(Blocker::NearUnavailable, None))
        );
        Ok(())
    }

    #[test]
    fn restored_payer_clears_dedup_at_commit_with_worker_stopped() -> Result<()> {
        use crate::rotation::base::{Anchor, ChainView};

        let (_dir, mut store, job) = fixture()?;
        let (pool, wallet) = (&job.pool_id, &job.wallet_id);
        let rejected = std::slice::from_ref(wallet);
        let positive = Some(U256::ONE);
        stop_worker(&mut store);

        store.report_group_health(pool, rejected, HealthTrigger::Exhausted)?;
        assert!(store.has_group_health_incident(pool));
        store.finish_balance(pool, wallet, positive)?;
        assert!(!store.has_group_health_incident(pool));
        store.report_group_health(pool, rejected, HealthTrigger::Exhausted)?;
        assert_eq!(
            store.group_health.emitted[pool][&(Blocker::WorkerStopped, None)],
            Severity::Error
        );

        // Usable retained wallets clear an exhausted payer, but can leave
        // a refill warning active. Routine observations keep it deduplicated.
        store
            .db
            .execute("UPDATE wallets SET role='RETAINED' WHERE id=?1", [wallet])?;
        store.report_group_health(pool, &[], HealthTrigger::Refill)?;
        assert_eq!(
            store.group_health.emitted[pool][&(Blocker::WorkerStopped, None)],
            Severity::Warn
        );
        store.finish_balance(pool, wallet, positive)?;
        assert_eq!(
            store.group_health.emitted[pool][&(Blocker::WorkerStopped, None)],
            Severity::Warn
        );
        store.finish_balance(pool, wallet, Some(U256::ZERO))?;
        store.report_group_health(pool, &[], HealthTrigger::Exhausted)?;
        assert_eq!(
            store.group_health.emitted[pool][&(Blocker::WorkerStopped, None)],
            Severity::Error
        );
        store.publish_scoped_evidence(
            pool,
            ChainView {
                anchor: Anchor {
                    height: 1,
                    hash: format!("0x{:064x}", 1),
                },
                balances: BTreeMap::from([(wallet.clone(), U256::ONE)]),
                observations: BTreeMap::new(),
                balance_certificates: BTreeMap::new(),
                resolution_certificates: BTreeMap::new(),
                released: Vec::new(),
                resolutions: BTreeMap::new(),
            },
        )?;
        assert!(!store.has_group_health_incident(pool));
        store.report_group_health(pool, rejected, HealthTrigger::Exhausted)?;
        assert_eq!(
            store.group_health.emitted[pool][&(Blocker::WorkerStopped, None)],
            Severity::Error
        );
        Ok(())
    }

    #[test]
    fn exhausted_payer_escalates_stalled_reserve_once_with_the_offline_remedy() -> Result<()> {
        if crate::test_log_capture::run_in_child(
            "rotation::store::group_health::tests::exhausted_payer_escalates_stalled_reserve_once_with_the_offline_remedy",
        ) {
            return Ok(());
        }
        let (_dir, mut store, job) = fixture()?;
        let pool = &job.pool_id;
        let quote = serde_json::to_vec(&serde_json::json!({
            "request": {"amount":job.target,"recipient":job.recipient},
            "response":{}, "input":50, "deadline":1_000,
        }))?;
        store.save_funding_quote(&job.id, &quote)?;
        store.accept_preparation(&job.operation_id, Some(pool), 60, None)?;
        let revision = store.snapshot()?.0;
        store.prepare_with_facts(
            &job.operation_id,
            revision,
            b"next",
            test_support::transaction_raw(100).as_slice(),
            Some(TransactionFacts {
                txid: test_support::transaction_txid(100),
                expiry_height: 100,
                amount_zatoshis: 50,
                fee_zatoshis: 10,
                deadline: Some(1_000),
            }),
        )?;
        store.request_broadcast(&job.operation_id, 1, 1, false)?;
        store.confirm_spend(&job.operation_id)?;
        store.record_provider_outcome(&job.id, &job.operation_id, &SwapStatus::Processing, 2)?;
        let policy = ReserveRecoveryPolicy {
            timeout: 5,
            max_unresolved: 0,
        };
        assert_eq!(
            store
                .reconcile_refill_with_recovery("pool", 5, policy)?
                .stall_due,
            Some(6)
        );
        store.report_group_health_at(pool, &[], HealthTrigger::Exhausted, 5)?;
        assert!(!store.has_group_health_incident(pool));

        let log = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(log.reopen()?)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        for trigger in [
            HealthTrigger::Refill,
            HealthTrigger::Exhausted,
            HealthTrigger::Refill,
            HealthTrigger::Exhausted,
        ] {
            store.report_group_health_at(pool, &[], trigger, 6)?;
        }

        let logs = std::fs::read_to_string(log.path())?;
        assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
        assert_eq!(logs.matches("ERROR").count(), 1, "{logs}");
        for field in [
            "service=\"managed_wallet\"",
            "group=\"pool\"",
            "blocker=\"reserve_release_bound\"",
            "impact=\"refill_blocked\"",
            "impact=\"payment_unavailable\"",
            "Stop serving",
        ] {
            assert!(logs.contains(field), "{field}: {logs}");
        }
        assert!(logs.contains(&format!("operation=\"{}\"", job.operation_id)));
        assert!(logs.contains(&format!(
            "wallet recover --config FILE --replace-reserve --operation-id {}",
            job.operation_id
        )));
        assert!(!logs.contains(&job.recipient));
        assert!(!logs.contains(&job.target));
        assert!(store.status()?.reserve_releases.is_empty());
        assert_eq!(store.operation(&job.operation_id)?.attempts, 1);
        Ok(())
    }
}
