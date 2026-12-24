//! One retained funding owner; observations never borrow the source backend.
use super::*;
use crate::rotation::store::{RefillTier, ReserveRecoveryPolicy, inventory::read_result};
use crate::rotation::store::{
    funding::FundingFacts,
    scheduling::{FundingStatusRequest, FundingWork, MalformedFunding},
};
use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
};

const CREDIT_READS: usize = 4;
const STATUS_READS: usize = 4;
const QUOTE_READS: usize = 4;
// Base credit and failed observations retain their minute floor. Successful
// source/provider observations follow configured polling; local handoffs stay immediate.
const OBSERVATION_POLL_SECONDS: u64 = 60;
// Bounds only cached scheduling metadata. Expired, inactive records can be
// forgotten; in-flight ownership and an unelapsed backoff cannot be evicted.
const RECORDS: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Serving,
    Bootstrap,
    Explicit,
    Once,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Opportunity {
    tier: RefillTier,
    due: tokio::time::Instant,
}

enum GroupRefill {
    Deferred,
    Admitted {
        timer: Option<Opportunity>,
        participant: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DrawnRefill {
    tier: RefillTier,
    delay: std::time::Duration,
    shortened: bool,
}

fn format_refill_delay(delay: std::time::Duration) -> String {
    let total = delay.as_secs();
    let (hours, rem) = (total / 3600, total % 3600);
    let (minutes, seconds) = (rem / 60, rem % 60);
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn format_usdc_balance(value: Option<alloy_primitives::U256>) -> String {
    value
        .and_then(|amount| alloy_primitives::utils::format_units(amount, 6).ok())
        .unwrap_or_else(|| "unknown".into())
}

impl GroupRefill {
    fn timer(&self) -> Option<Opportunity> {
        match self {
            Self::Admitted { timer, .. } => *timer,
            Self::Deferred => None,
        }
    }

    fn disarm(&mut self) {
        if let Self::Admitted { timer, .. } = self {
            *timer = None;
        }
    }

    fn reconcile(
        &mut self,
        tier: Option<RefillTier>,
        now: tokio::time::Instant,
        draw: impl FnOnce(RefillTier) -> std::time::Duration,
    ) -> Option<DrawnRefill> {
        let Self::Admitted { timer, .. } = self else {
            return None;
        };
        match (tier, timer.as_mut()) {
            (None, _) => {
                *timer = None;
                None
            }
            (Some(tier), None) => {
                let delay = draw(tier);
                *timer = now.checked_add(delay).map(|due| Opportunity { tier, due });
                timer.map(|_| DrawnRefill {
                    tier,
                    delay,
                    shortened: false,
                })
            }
            (Some(tier), Some(opportunity)) => {
                let mut drawn = None;
                if opportunity.tier != RefillTier::Urgent && tier == RefillTier::Urgent {
                    let delay = draw(tier);
                    if let Some(due) = now.checked_add(delay)
                        && due < opportunity.due
                    {
                        opportunity.due = due;
                        drawn = Some(DrawnRefill {
                            tier,
                            delay,
                            shortened: true,
                        });
                    }
                }
                opportunity.tier = tier;
                drawn
            }
        }
    }
}

struct ServingRefills {
    groups: BTreeMap<String, GroupRefill>,
    refresh: bool,
    cursor: Option<String>,
    discover: bool,
    report_startup: bool,
    discovery_retry: Option<tokio::time::Instant>,
    health_retry: Option<tokio::time::Instant>,
    reserve_recovery: (ReserveRecoveryPolicy, TickClock),
}

impl ServingRefills {
    #[cfg(test)]
    fn new(deferred: Vec<String>, admitted: Vec<String>) -> Self {
        Self::with_recovery(
            deferred,
            admitted,
            (
                ReserveRecoveryPolicy {
                    timeout: 1_800,
                    max_unresolved: 1,
                },
                TickClock {
                    epoch: 0,
                    started: tokio::time::Instant::now(),
                },
            ),
        )
    }

    fn with_recovery(
        deferred: Vec<String>,
        admitted: Vec<String>,
        reserve_recovery: (ReserveRecoveryPolicy, TickClock),
    ) -> Self {
        Self {
            groups: deferred
                .into_iter()
                .map(|name| (name, GroupRefill::Deferred))
                .chain(admitted.into_iter().map(|name| {
                    (
                        name,
                        GroupRefill::Admitted {
                            timer: None,
                            participant: false,
                        },
                    )
                }))
                .collect(),
            refresh: true,
            cursor: None,
            discover: false,
            report_startup: true,
            discovery_retry: None,
            health_retry: None,
            reserve_recovery,
        }
    }

    fn next_due(&self) -> Option<tokio::time::Instant> {
        self.groups
            .values()
            .filter_map(GroupRefill::timer)
            .map(|timer| timer.due)
            .chain(self.discovery_retry)
            .chain(self.health_retry)
            .min()
    }

    fn next_due_group(&self, now: tokio::time::Instant) -> Option<String> {
        self.groups
            .iter()
            .filter_map(|(name, group)| group.timer().map(|timer| (timer.due, name)))
            .min()
            .filter(|(due, _)| *due <= now)
            .map(|(_, name)| name.clone())
    }

    async fn refresh(
        &mut self,
        store: &StoreHandle,
        stop: &CancellationToken,
        poll: std::time::Duration,
        draw: impl Fn(RefillTier) -> std::time::Duration,
        first_error: &mut Option<anyhow::Error>,
    ) -> Result<()> {
        if stop.is_cancelled() || self.groups.is_empty() {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        if self.cursor.is_none() {
            let changed = std::mem::take(&mut self.refresh);
            let retry_discovery = self.discovery_retry.is_some_and(|due| due <= now);
            let retry_health = self.health_retry.is_some_and(|due| due <= now);
            if !changed && !retry_discovery && !retry_health {
                return Ok(());
            }
            if retry_discovery {
                self.discovery_retry = None;
            }
            if retry_health {
                self.health_retry = None;
            }
            self.discover = self.discovery_retry.is_none();
        }

        use std::ops::Bound::{Excluded, Unbounded};
        let bound = self.cursor.as_ref().map_or(Unbounded, Excluded);
        let mut groups = self.groups.range::<String, _>((bound, Unbounded));
        let page: Vec<_> = groups
            .by_ref()
            .take(crate::rotation::store::bootstrap::GROUP_PAGE)
            .map(|(name, state)| PageGroup {
                name: name.clone(),
                deferred: matches!(state, GroupRefill::Deferred),
                participant: matches!(
                    state,
                    GroupRefill::Deferred
                        | GroupRefill::Admitted {
                            participant: true,
                            ..
                        }
                ),
            })
            .collect();
        let has_more = groups.next().is_some();
        let discover = self.discover;
        let report_startup = self.report_startup;
        let (policy, clock) = self.reserve_recovery;
        let epoch = clock.now();
        let RefillPage {
            eligible,
            states,
            cursor,
        } = store
            .call(move |s| {
                Ok(read_refill_page(
                    s,
                    page,
                    has_more,
                    discover,
                    report_startup,
                    policy,
                    epoch,
                ))
            })
            .await?;
        self.cursor = cursor;
        self.report_startup &= self.cursor.is_some();
        if let Some(eligible) = read_result(eligible, first_error)? {
            for name in eligible {
                self.groups.insert(
                    name,
                    GroupRefill::Admitted {
                        timer: None,
                        participant: true,
                    },
                );
            }
        } else {
            self.discovery_retry = self
                .discovery_retry
                .or_else(|| tokio::time::Instant::now().checked_add(poll));
        }
        for (name, state) in states {
            self.update_health(name, state, poll, epoch, &draw);
        }
        Ok(())
    }

    fn update_health(
        &mut self,
        name: String,
        state: Result<crate::rotation::store::RefillReconciliation>,
        poll: std::time::Duration,
        epoch: u64,
        draw: impl FnOnce(RefillTier) -> std::time::Duration,
    ) {
        let now = tokio::time::Instant::now();
        let reconciliation = state.and_then(|state| {
            if let Some(due) = state.stall_due
                && let Some(deadline) =
                    now.checked_add(std::time::Duration::from_secs(due.saturating_sub(epoch)))
            {
                self.health_retry =
                    Some(self.health_retry.map_or(deadline, |old| old.min(deadline)));
            }
            if state.opened_vacancy {
                self.groups.get_mut(&name).expect("admitted group").disarm();
            }
            if let Some(error) = state.promotion_error {
                self.retry_health(&name, "reserve_promotion", &error, now, poll);
            }
            let balances = state.balances;
            state.tier.map(|tier| (tier, balances))
        });
        match reconciliation {
            Ok((tier, balances)) => {
                if let Some(drawn) = self
                    .groups
                    .get_mut(&name)
                    .expect("admitted group")
                    .reconcile(tier, now, draw)
                {
                    let tier_name = match drawn.tier {
                        RefillTier::Urgent => "urgent",
                        RefillTier::Bootstrap => "bootstrap",
                        RefillTier::Lazy => "lazy",
                    };
                    let delay = format_refill_delay(drawn.delay);
                    let active_balance_usdc =
                        format_usdc_balance(balances.and_then(|balances| balances.active));
                    let ready_balance_usdc =
                        format_usdc_balance(balances.map(|balances| balances.ready));
                    let retained_balance_usdc =
                        format_usdc_balance(balances.map(|balances| balances.retained));
                    if drawn.shortened {
                        tracing::info!(
                            wallet = %name,
                            tier = tier_name,
                            shortened = true,
                            delay_seconds = drawn.delay.as_secs(),
                            active_balance_usdc = %active_balance_usdc,
                            ready_balance_usdc = %ready_balance_usdc,
                            retained_balance_usdc = %retained_balance_usdc,
                            "Shortened pending reserve refill swap delay to {delay} ({tier_name}); restarting serve will re-schedule pending refill swaps"
                        );
                    } else {
                        tracing::info!(
                            wallet = %name,
                            tier = tier_name,
                            shortened = false,
                            delay_seconds = drawn.delay.as_secs(),
                            active_balance_usdc = %active_balance_usdc,
                            ready_balance_usdc = %ready_balance_usdc,
                            retained_balance_usdc = %retained_balance_usdc,
                            "Scheduled {tier_name} reserve refill swap in {delay}; restarting serve will re-schedule pending refill swaps"
                        );
                    }
                }
            }
            Err(error) => self.retry_health(&name, "refill_eligibility", &error, now, poll),
        }
    }

    fn retry_health(
        &mut self,
        name: &str,
        category: &'static str,
        error: &anyhow::Error,
        now: tokio::time::Instant,
        poll: std::time::Duration,
    ) {
        tracing::debug!(
            wallet = name,
            category,
            busy = crate::rotation::store::inventory::transient_read(error),
            "Reserve reconciliation will retry after the funding poll interval"
        );
        if let Some(deadline) = now.checked_add(poll) {
            self.health_retry = Some(self.health_retry.map_or(deadline, |old| old.min(deadline)));
        }
    }

    async fn fill_due(
        &mut self,
        store: &StoreHandle,
        stop: &CancellationToken,
        poll: std::time::Duration,
    ) -> Result<()> {
        if !stop.is_cancelled()
            && let Some(name) = self.next_due_group(tokio::time::Instant::now())
        {
            let group = name.clone();
            let result = store.call(move |s| Ok(s.fill_due_refill(&group))).await?;
            let now = tokio::time::Instant::now();
            let GroupRefill::Admitted { timer, .. } =
                self.groups.get_mut(&name).expect("due group")
            else {
                unreachable!("due group is admitted")
            };
            *timer = match result {
                Ok(()) => None,
                Err(error) => {
                    tracing::debug!(
                        wallet = name,
                        category = "reserve_refill",
                        busy = crate::rotation::store::inventory::transient_read(&error),
                        "Reserve refill could not complete; existing funding work remains recorded"
                    );
                    let prior = timer.expect("due timer");
                    now.checked_add(poll)
                        .map(|due| Opportunity { due, ..prior })
                }
            };
        }
        Ok(())
    }
}

struct PageGroup {
    name: String,
    deferred: bool,
    participant: bool,
}

struct RefillPage {
    eligible: Result<BTreeSet<String>>,
    states: Vec<(String, Result<crate::rotation::store::RefillReconciliation>)>,
    cursor: Option<String>,
}

fn read_refill_page(
    s: &mut crate::rotation::store::Store,
    page: Vec<PageGroup>,
    has_more: bool,
    discover: bool,
    report_startup: bool,
    policy: ReserveRecoveryPolicy,
    epoch: u64,
) -> RefillPage {
    let deferred: Vec<_> = page
        .iter()
        .filter(|group| discover && group.deferred)
        .map(|group| group.name.clone())
        .collect();
    let eligible = if deferred.is_empty() {
        Ok(BTreeSet::new())
    } else {
        s.bootstrap_allocation_groups(&deferred)
    };
    let mut states = Vec::new();
    let mut cursor = None;
    let mut names = page.into_iter().peekable();
    while let Some(PageGroup {
        name,
        deferred,
        participant,
    }) = names.next()
    {
        if report_startup && s.report_blocked_reserves(&name).is_err() {
            tracing::debug!(wallet = name, "Could not read blocked reserves at startup");
        }
        let more = has_more || names.peek().is_some();
        cursor = more.then(|| name.clone());
        if deferred
            && !eligible
                .as_ref()
                .is_ok_and(|eligible| eligible.contains(&name))
        {
            continue;
        }
        let mut state = s.reconcile_refill_with_recovery(&name, epoch, policy);
        if let Ok(ref mut state) = state
            && let Some(pool) = state.pool.as_deref()
        {
            if participant && matches!(state.tier, Ok(Some(RefillTier::Urgent))) {
                match s.has_initial_credit(pool) {
                    Ok(false) => state.tier = Ok(Some(RefillTier::Bootstrap)),
                    Ok(true) => {}
                    Err(error) => state.tier = Err(error),
                }
            }
            let _ = s.report_group_health_at(
                pool,
                &[],
                crate::rotation::store::HealthTrigger::Refill,
                epoch,
            );
        }
        let busy = match &state {
            Ok(state) => {
                state
                    .promotion_error
                    .as_ref()
                    .is_some_and(crate::rotation::store::database_busy)
                    || state
                        .tier
                        .as_ref()
                        .err()
                        .is_some_and(crate::rotation::store::database_busy)
            }
            Err(error) => crate::rotation::store::database_busy(error),
        };
        states.push((name, state));
        // One contended write has already used the Store's busy
        // wait. Yield this turn before trying another promotion.
        if busy {
            break;
        }
    }
    RefillPage {
        eligible,
        states,
        cursor,
    }
}

/// Inventory polling remains the discovery mechanism for newly committed work.
/// Blocked pages wait for completion/capacity or eligible metadata expiry rather
/// than spinning on their already-elapsed page deadline.
fn next_wake(
    inventory: &[LaneInventory; 4],
    pending: &VecDeque<Pending>,
    retry_due: Option<u64>,
    clock: &TickClock,
    opportunity_due: Option<tokio::time::Instant>,
    once: bool,
    explicit_due: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    let now = clock.now();
    let inventory_due = inventory
        .iter()
        .filter(|lane| !(once && lane.exhausted))
        .filter(|lane| lane.pass_due > now || !pending.iter().any(|item| item.lane() == lane.kind))
        .map(|lane| lane.pass_due);
    inventory_due
        .chain(retry_due)
        .min()
        .into_iter()
        // An epoch beyond the platform's representable monotonic range cannot
        // become due in this owner; it must not panic or hide nearer work.
        .filter_map(|due| {
            clock.started.checked_add(std::time::Duration::from_secs(
                due.saturating_sub(clock.epoch),
            ))
        })
        .chain(opportunity_due)
        .chain(explicit_due)
        .min()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Credit,
    Status,
    Source,
    Quote,
}
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    operation: String,
    kind: Kind,
}
enum RetrySchedule {
    Poll(u64, bool),
    At(u64),
}
struct Record {
    reported_stage: Option<&'static str>,
    reported_status: Option<(SwapStatus, super::super::near::StatusDetails)>,
    due: u64,
    streak: u32,
    error: Option<String>,
    condition: Option<super::super::error::FundingCondition>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TreasuryNotice {
    DegradedShortfall,
    Shortfall,
    Unavailable,
    SyncDeferred,
}
impl TreasuryNotice {
    fn replaces(self, previous: Option<Self>) -> bool {
        match previous {
            None => true,
            Some(prev) if prev == self => false,
            Some(Self::DegradedShortfall) => false,
            Some(Self::Shortfall) => self == Self::DegradedShortfall,
            Some(Self::Unavailable | Self::SyncDeferred) => true,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
enum StageReport {
    Initial,
    Changed,
}
#[derive(Default)]
struct State {
    records: BTreeMap<Key, Record>,
    preparation_credit: BTreeMap<String, (String, String)>,
    treasury_notice: Option<TreasuryNotice>,
}
/// StoreHandle owns this gate. Independent worker handles cannot overlap even
/// after their response waiter disappears or a source command outlives a pass.
#[derive(Default)]
pub(crate) struct Owner {
    state: Mutex<State>,
}
type Lease = Arc<tokio::sync::OwnedMutexGuard<Owner>>;

#[derive(Debug)]
pub struct AlreadyOwned;
impl std::fmt::Display for AlreadyOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("funding_owner_already_running")
    }
}
impl std::error::Error for AlreadyOwned {}

pub(super) enum Observation<Q> {
    None,
    Prepared,
    Credit(CreditObservation, bool),
    Prerequisite(Q),
    Quote(Quote),
}
enum Handoff<Q> {
    Quote(Box<FundingJob>, Q),
    Prepare(String),
    RevisitCredit,
}
struct Completion<Q> {
    job: FundingJob,
    kind: Kind,
    result: Result<Observation<Q>>,
}
enum Completed<Q> {
    Work(Box<Completion<Q>>),
    Status {
        request: FundingStatusRequest,
        result: Result<super::super::near::StatusObservation>,
    },
}
impl<Q> Completed<Q> {
    fn balance_store_error(self) -> Option<anyhow::Error> {
        let Self::Work(work) = self else { return None };
        let Ok(Observation::Credit(observation, _)) = work.result else {
            return None;
        };
        observation.result.err().filter(balance_store_error)
    }

    fn identity(&self) -> (&str, &str, Kind) {
        match self {
            Self::Work(completion) => (
                &completion.job.id,
                &completion.job.operation_id,
                completion.kind,
            ),
            Self::Status { request, .. } => (&request.id, &request.operation_id, Kind::Status),
        }
    }
}
// Scheduling and health reporting evaluate the same current facts. The source
// step includes quote prerequisites; the Quote kind is the subsequent HTTP read.
fn applicable_work(facts: &FundingFacts, new_funding_selected: bool) -> [bool; 4] {
    let new_funding_allowed = facts.new_funding_allowed && new_funding_selected;
    [
        facts.credit_needed(),
        facts.status_needed(),
        !facts.provider_success
            && (facts.source_pending
                || (!facts.refund_reserve_released
                    && !facts.claim_fulfilled
                    && (facts.recovery_due()
                        || new_funding_allowed
                        || facts.initial_credit_recorded))),
        new_funding_allowed && !facts.accepted_quote && !facts.recovery_due(),
    ]
}

pub(super) fn preparation_credit_needed(facts: &FundingFacts, selected: bool) -> bool {
    selected
        && facts.accepted_quote
        && facts.new_funding_allowed
        && !facts.source_pending
        && !facts.recovery_due()
        && facts.source_submission.is_none()
}

fn balance_store_error(error: &anyhow::Error) -> bool {
    error.is::<super::super::store::observation::BalanceStoreUnavailable>()
}

fn preserve_contention<T>(result: Result<T>) -> Result<Result<T>> {
    match result {
        Err(error) if crate::rotation::store::database_busy(&error) => Err(error),
        result => Ok(result),
    }
}

fn report_decode_failure(fault: &MalformedFunding) {
    tracing::warn!(job_id=%fault.id,operation=%fault.operation,category="malformed_funding_inventory",
        "Saved wallet funding data could not be read; the affected operation is retained for inspection");
}

fn treasury_notice(error: &anyhow::Error, degraded: bool) -> Option<TreasuryNotice> {
    if funding_condition(error) == Some(super::super::error::FundingCondition::InsufficientFunds) {
        use super::super::error::TreasuryFunds;
        match TreasuryFunds::from_error(error) {
            TreasuryFunds::Shortfall if degraded => Some(TreasuryNotice::DegradedShortfall),
            TreasuryFunds::Shortfall => Some(TreasuryNotice::Shortfall),
            TreasuryFunds::Unavailable => Some(TreasuryNotice::Unavailable),
            TreasuryFunds::Waiting => None,
        }
    } else if error.is::<super::super::transaction::PreparationDeferred>()
        && crate::treasury::diagnostics::sync_detail(error).is_some()
    {
        Some(TreasuryNotice::SyncDeferred)
    } else {
        None
    }
}

/// Report a new operator requirement once; polling details never change backoff.
#[allow(clippy::too_many_arguments)]
fn report_observation_failure(
    job: &FundingJob,
    wallet_type: &str,
    kind: Kind,
    step: FundingStep,
    error: &anyhow::Error,
    degraded: bool,
    previous_error: Option<&str>,
    previous_treasury_notice: Option<TreasuryNotice>,
) -> String {
    let category = safe_error(error, step);
    let category_code = category.split(';').next().unwrap_or(category.as_str());
    let notice = treasury_notice(error, degraded);
    let new_treasury_notice = notice.is_some_and(|n| n.replaces(previous_treasury_notice));
    // Presentation only: changing height details do not create a new disposition.
    let new_requirement = previous_error.and_then(|s| s.split("; treasury:").next())
        != category.split("; treasury:").next();
    if error.is::<RecoveryBlocked>() && new_requirement {
        tracing::warn!(wallet=%job.pool_name,size=wallet_type,observation=?kind,step=?step,
            operation=%job.operation_id,category,
            "Wallet funding requires operator review; existing work and reservations retained; observation checks continue");
    } else if new_requirement
        && (matches!(
            error.downcast_ref::<super::super::transaction::RecoveryEvidenceError>(),
            Some(super::super::transaction::RecoveryEvidenceError::ConfirmationMismatch)
        ) || error.is::<super::super::transaction::ConfirmationObservation>())
    {
        tracing::info!(wallet=%job.pool_name,size=wallet_type,job_id=%job.id,
            operation=%job.operation_id,category=category_code,
            "Wallet funding observations disagree with current blockchain state; the original work remains owned and canonical resolution will retry automatically");
    } else if funding_condition(error)
        == Some(super::super::error::FundingCondition::InsufficientFunds)
    {
        use super::super::error::TreasuryFunds;
        match TreasuryFunds::from_error(error) {
            TreasuryFunds::Waiting if new_requirement => {
                tracing::debug!(wallet=%job.pool_name,size=wallet_type,observation=?kind,step=?step,category,
                "Wallet funding is waiting for existing ZEC to become spendable; pending funds may still be insufficient; synchronization and funding retry automatically")
            }
            TreasuryFunds::Shortfall if new_treasury_notice => {
                tracing::info!(wallet=%job.pool_name,size=wallet_type,category=category_code,
                    "Observed ZEC is insufficient for the next wallet funding deposit and fee. Run wallet status --config FILE with the serving configuration to find the deposit address, add ZEC, and allow confirmations. Funding retries automatically");
            }
            TreasuryFunds::Unavailable if new_treasury_notice => {
                tracing::info!(wallet=%job.pool_name,size=wallet_type,category="treasury_funds_unavailable",
                "Treasury funds could not be assessed; inspect wallet status --config FILE for saved balances and synchronization progress; synchronization and funding retry automatically")
            }
            TreasuryFunds::Waiting | TreasuryFunds::Shortfall | TreasuryFunds::Unavailable => {
                tracing::debug!(wallet=%job.pool_name,size=wallet_type,observation=?kind,step=?step,
                    operation=%job.operation_id,category,
                    "Wallet funding observation unavailable; existing work retained and checks will retry");
            }
        }
    } else if new_treasury_notice
        && error.is::<super::super::transaction::PreparationDeferred>()
        && let Some(reason) = crate::treasury::diagnostics::sync_detail(error)
    {
        tracing::info!(wallet=%job.pool_name,size=wallet_type,category=category_code,reason,
            "Wallet funding deferred until treasury synchronization succeeds");
    } else {
        tracing::debug!(wallet=%job.pool_name,size=wallet_type,observation=?kind,step=?step,
            operation=%job.operation_id,category,
            "Wallet funding observation unavailable; existing work retained and checks will retry");
    }
    tracing::debug!(job_id=%job.id,pool_id=%job.pool_id,kind=?kind,category,
        "Funding observation failure correlation");
    category
}

enum Pending {
    Credit(FundingJob, bool),
    Source(FundingJob, bool),
    QuotePrerequisite(FundingJob),
    Status(FundingStatusRequest),
}
impl Pending {
    fn lane(&self) -> Kind {
        match self {
            Self::Credit(..) => Kind::Credit,
            Self::Source(..) => Kind::Source,
            Self::QuotePrerequisite(_) => Kind::Quote,
            Self::Status(_) => Kind::Status,
        }
    }
    fn execution_kind(&self) -> Kind {
        match self {
            Self::Credit(..) => Kind::Credit,
            Self::Source(..) | Self::QuotePrerequisite(_) => Kind::Source,
            Self::Status(_) => Kind::Status,
        }
    }
    fn operation(&self) -> &str {
        match self {
            Self::Credit(job, _) | Self::Source(job, _) | Self::QuotePrerequisite(job) => {
                &job.operation_id
            }
            Self::Status(request) => &request.operation_id,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Admission {
    Ready,
    NotDue,
    MetadataFull,
}

/// Each lane retains its own bounded inventory pass while sibling work runs.
struct LaneInventory {
    kind: Kind,
    through: i64,
    cursor: (String, String),
    exhausted: bool,
    pass_due: u64,
    decode_failure: Option<MalformedFunding>,
    read_failure: Option<anyhow::Error>,
}
impl LaneInventory {
    fn new(kind: Kind, through: i64, pass_due: u64) -> Self {
        Self {
            kind,
            through,
            cursor: (String::new(), String::new()),
            exhausted: false,
            pass_due,
            decode_failure: None,
            read_failure: None,
        }
    }
}

/// Accepted reads and their slots, including the source-to-quote handoff.
/// The source task itself retains the lease independently of these read waiters.
struct InFlight<Q> {
    reads: FuturesUnordered<BoxFuture<'static, Completed<Q>>>,
    active: BTreeSet<Key>,
    source_active: bool,
    credit_active: usize,
    status_active: usize,
    quote_active: usize,
    quote_pending: Option<(FundingJob, Q)>,
}
impl<Q> InFlight<Q> {
    fn new() -> Self {
        Self {
            reads: FuturesUnordered::new(),
            active: BTreeSet::new(),
            source_active: false,
            credit_active: 0,
            status_active: 0,
            quote_active: 0,
            quote_pending: None,
        }
    }

    fn release(&mut self, completion: &Completed<Q>) {
        let (_, operation, kind) = completion.identity();
        match kind {
            Kind::Credit => self.credit_active -= 1,
            Kind::Status => self.status_active -= 1,
            Kind::Source => self.source_active = false,
            Kind::Quote => self.quote_active -= 1,
        }
        self.active.remove(&Key {
            operation: operation.to_owned(),
            kind,
        });
    }
}

#[cfg(test)]
pub(super) struct InventoryTestHook {
    lane: Kind,
    barrier: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}
#[cfg(test)]
impl InventoryTestHook {
    async fn captured(&self, lane: Kind) {
        if self.lane != lane {
            return;
        }
        let barrier = self.barrier.lock().unwrap().take();
        if let Some((captured, resume)) = barrier {
            captured.send(()).unwrap();
            resume.await.unwrap();
        }
    }
}

impl<B: FundingBackend + Send + 'static> FundingWorker<B> {
    pub(super) async fn schedule(
        &self,
        instant: u64,
        stop: CancellationToken,
        once: bool,
    ) -> Result<()> {
        self.schedule_mode(instant, stop, if once { Mode::Once } else { Mode::Serving })
            .await
    }

    pub(super) async fn schedule_mode(
        &self,
        instant: u64,
        stop: CancellationToken,
        mode: Mode,
    ) -> Result<()> {
        let lease = Arc::new(
            self.store
                .funding_owner()
                .try_lock_owned()
                .map_err(|_| AlreadyOwned)?,
        );
        let worker = self.clone();
        // The spawn, not its response waiter, owns accepted work and the lease.
        tokio::spawn(async move { worker.schedule_owned(lease, instant, stop, mode).await })
            .await
            .context("funding owner stopped")?
    }

    async fn schedule_owned(
        &self,
        lease: Lease,
        instant: u64,
        stop: CancellationToken,
        mode: Mode,
    ) -> Result<()> {
        let once = mode == Mode::Once;
        let clock = TickClock {
            epoch: instant,
            started: tokio::time::Instant::now(),
        };
        let (reader, health_after, max_unresolved, mut allocation_groups) = {
            let backend = self.backend.lock().await;
            (
                backend.observations(),
                backend.swap_timeout_seconds(),
                backend.max_unresolved_stalled_swaps(),
                backend.allocation_groups(),
            )
        };
        if let Some(selected) = &self.allocation_selection {
            allocation_groups.retain(|name| selected.contains(name));
        }
        let (deferred_groups, ordinary_groups): (Vec<_>, Vec<_>) = if mode == Mode::Serving {
            allocation_groups
                .iter()
                .cloned()
                .partition(|name| self.bootstrap_participants.contains(name))
        } else {
            Default::default()
        };
        let mut refills = ServingRefills::with_recovery(
            deferred_groups,
            ordinary_groups,
            (
                ReserveRecoveryPolicy {
                    timeout: health_after,
                    max_unresolved,
                },
                clock,
            ),
        );
        let draw = |tier| {
            use rand::RngExt;
            let range = match tier {
                RefillTier::Lazy => &self.refill_delays.lazy,
                RefillTier::Bootstrap => &self.refill_delays.bootstrap,
                RefillTier::Urgent => &self.refill_delays.urgent,
            };
            std::time::Duration::from_secs(rand::rng().random_range(range.clone()))
        };
        let poll_interval = std::time::Duration::from_secs(self.poll_seconds.max(1));
        let mut explicit_due =
            (mode == Mode::Explicit).then(|| tokio::time::Instant::now() + poll_interval);
        // Configuration is immutable for this owner. Current store restrictions,
        // group enablement, cap and exact claim are rechecked on every commit.
        for name in allocation_groups
            .iter()
            .filter(|_| matches!(mode, Mode::Once | Mode::Explicit))
        {
            if stop.is_cancelled() {
                return Ok(());
            }
            let name = name.clone();
            if self
                .store
                .call_retrying(move |s| {
                    let allocation = s.fill_funding_vacancies(&name);
                    let report = s.report_blocked_reserves(&name);
                    allocation.and(report)
                })
                .await
                .is_err()
            {
                tracing::debug!("funding vacancy allocation unavailable");
            }
        }
        let mut flight = InFlight::new();
        let mut pending = VecDeque::<Pending>::new();
        // Quote here names the prerequisite inventory lane; its owned step
        // shares Source serialization, then yields an independent Quote read.
        let mut first_error = None;
        let boundary = loop {
            if let Some(boundary) = read_result(
                self.store
                    .call_retrying(|s| s.funding_work_boundary())
                    .await,
                &mut first_error,
            )? {
                break boundary;
            }
            if once {
                return Err(first_error.take().expect("failed inventory read"));
            }
            tokio::select! {
                _=stop.cancelled()=>return Ok(()),
                _=tokio::time::sleep(std::time::Duration::from_secs(self.poll_seconds.max(1)))=>{},
            }
        };
        let pass_due = clock.now();
        let mut inventory = [Kind::Credit, Kind::Status, Kind::Source, Kind::Quote]
            .map(|kind| LaneInventory::new(kind, boundary, pass_due));
        let allocation_changes = self.store.funding_changes();
        let schedules_refills = !refills.groups.is_empty();
        let mut stopping = false;
        let mut shutdown_error = None;
        let mut revisit_credit = false;
        loop {
            stopping |= stop.is_cancelled();
            if !stopping && schedules_refills {
                refills.refresh |= allocation_changes.notified().now_or_never().is_some();
                refills
                    .refresh(&self.store, &stop, poll_interval, draw, &mut first_error)
                    .await?;
                refills.fill_due(&self.store, &stop, poll_interval).await?;
            }
            if !stopping && explicit_due.is_some_and(|due| due <= tokio::time::Instant::now()) {
                explicit_due = Some(tokio::time::Instant::now() + poll_interval);
                for name in &allocation_groups {
                    let name = name.clone();
                    if self
                        .store
                        .call_retrying(move |s| s.fill_funding_vacancies(&name))
                        .await
                        .is_err()
                    {
                        tracing::debug!(
                            "funding opportunity could not complete; existing work remains owned"
                        );
                    }
                }
            }
            stopping |= stop.is_cancelled();
            if !stopping {
                let credit = &mut inventory[Kind::Credit as usize];
                if revisit_credit && credit.exhausted {
                    credit.pass_due = clock.now();
                    revisit_credit = false;
                }
                let credit_exhausted = credit.exhausted;
                self.collect_inventory(
                    &mut inventory,
                    &mut pending,
                    &refills,
                    &clock,
                    health_after,
                    once,
                )
                .await?;
                if !credit_exhausted && inventory[Kind::Credit as usize].exhausted {
                    self.prune_preparation_checks(&lease, &mut first_error)
                        .await?;
                }
                stopping |= stop.is_cancelled();
            }
            if !stopping {
                for lane in &mut inventory {
                    if let Some(error) = lane.decode_failure.take() {
                        first_error.get_or_insert(error.into());
                    }
                    if let Some(error) = lane.read_failure.take() {
                        first_error.get_or_insert(error);
                    }
                }
                // Launch a prepared unsigned quote first: clearing its pending
                // handoff can make the prerequisite page runnable immediately.
                self.dispatch_quote(&mut flight, &reader, &lease, &clock, &stop);
                self.dispatch_pending(&mut pending, &mut flight, &reader, &lease, &clock, &stop);
            }
            if stopping {
                pending.clear();
                // Unsigned reads stop. Admitted Store writes and source work
                // retain their owners until they acknowledge completion.
                if flight.reads.is_empty() {
                    return shutdown_error.map_or(Ok(()), Err);
                }
            }
            if inventory.iter().all(|lane| lane.exhausted)
                && pending.is_empty()
                && once
                && flight.reads.is_empty()
                && flight.quote_pending.is_none()
            {
                return first_error.map_or(Ok(()), Err);
            }
            let needs_page = refills.cursor.is_some()
                || refills.refresh && schedules_refills
                || inventory.iter().any(|lane| {
                    !lane.exhausted
                        && clock.now() >= lane.pass_due
                        && !pending.iter().any(|item| item.lane() == lane.kind)
                });
            let retry_due = if !pending.is_empty() || flight.quote_pending.is_some() {
                lease
                    .state
                    .lock()
                    .expect("funding schedule lock")
                    .records
                    .values()
                    .filter(|record| record.due > clock.now())
                    .map(|record| record.due)
                    .min()
            } else {
                None
            };
            let next_wake = next_wake(
                &inventory,
                &pending,
                retry_due,
                &clock,
                refills.next_due(),
                once,
                explicit_due,
            );
            let completion = if needs_page && !stopping {
                flight.reads.next().now_or_never().flatten()
            } else {
                tokio::select! {
                    completion = flight.reads.next(), if !flight.reads.is_empty() => completion,
                    _ = allocation_changes.notified(), if !stopping && schedules_refills => {
                        refills.refresh = true;
                        None
                    },
                    _ = stop.cancelled(), if !stopping => {
                        stopping = true;
                        None
                    },
                    _ = async {
                        match next_wake {
                            Some(due) => tokio::time::sleep_until(due).await,
                            None => std::future::pending().await,
                        }
                    }, if !stopping => None,
                }
            };
            if let Some(completion) = completion {
                flight.release(&completion);
                stopping |= stop.is_cancelled();
                if stopping && completion.identity().2 != Kind::Source {
                    shutdown_error = shutdown_error.or_else(|| completion.balance_store_error());
                    continue;
                }
                match self
                    .publish_completion(&lease, completion, &clock, once, &mut first_error)
                    .await?
                {
                    Some(Handoff::Quote(job, request)) => {
                        flight.quote_pending = Some((*job, request))
                    }
                    Some(Handoff::Prepare(job)) => {
                        let source = &mut inventory[Kind::Source as usize];
                        if source.exhausted
                            || crate::rotation::store::scheduling::funding_cursor_reached(
                                &source.cursor.0,
                                &job,
                            )?
                        {
                            if once {
                                source.cursor.0.clear();
                                source.exhausted = false;
                            } else {
                                source.exhausted = true;
                            }
                            source.pass_due = clock.now();
                        }
                    }
                    Some(Handoff::RevisitCredit) => revisit_credit |= !once,
                    None => {}
                }
            }
        }
    }

    async fn prune_preparation_checks(
        &self,
        lease: &Lease,
        first_error: &mut Option<anyhow::Error>,
    ) -> Result<()> {
        if lease
            .state
            .lock()
            .expect("funding schedule lock")
            .preparation_credit
            .is_empty()
        {
            return Ok(());
        }
        let pending = self
            .store
            .call_retrying(|s| s.pending_preparation_checks())
            .await;
        if let Some(pending) = read_result(pending, first_error)? {
            lease
                .state
                .lock()
                .expect("funding schedule lock")
                .preparation_credit
                .retain(|job, saved| pending.get(job) == Some(saved));
        }
        Ok(())
    }

    async fn publish_completion(
        &self,
        lease: &Lease,
        completion: Completed<<B::Observations as FundingObservations>::QuoteRequest>,
        clock: &TickClock,
        once: bool,
        first_error: &mut Option<anyhow::Error>,
    ) -> Result<Option<Handoff<<B::Observations as FundingObservations>::QuoteRequest>>> {
        let (id, operation, kind) = completion.identity();
        let (id, operation) = (id.to_owned(), operation.to_owned());
        let published = match completion {
            Completed::Work(completion) => {
                self.publish_observation(lease, *completion, clock).await
            }
            Completed::Status { request, result } => self
                .publish_status(lease, request, result, clock)
                .await
                .map(|()| None),
        };
        let error = match published {
            Ok(ready) => return Ok(ready),
            Err(error) => error,
        };
        if crate::rotation::store::database_busy(&error) {
            let mut state = lease.state.lock().expect("funding schedule lock");
            let key = Key { operation, kind };
            if let Some(record) = state.records.get_mut(&key) {
                record.due = record.due.max(clock.after_poll(self.poll_seconds.max(1)));
            }
            if once {
                first_error.get_or_insert(error);
            }
        } else {
            let scoped = self
                .store
                .call_retrying(move |s| s.scope_funding_completion_failure(&id, &operation, error))
                .await;
            if let Some(Some(fault)) = read_result(scoped, first_error)? {
                report_decode_failure(&fault);
                first_error.get_or_insert(fault.into());
            }
        }
        Ok(None)
    }

    async fn collect_inventory(
        &self,
        inventory: &mut [LaneInventory; 4],
        pending: &mut VecDeque<Pending>,
        refills: &ServingRefills,
        clock: &TickClock,
        health_after: u64,
        once: bool,
    ) -> Result<()> {
        for lane in inventory {
            let kind = lane.kind;
            let waiting = pending.iter().any(|item| item.lane() == kind);
            if clock.now() < lane.pass_due {
                continue;
            }
            if !once && lane.exhausted && !waiting && clock.now() >= lane.pass_due {
                let Some(through) = read_result(
                    self.store
                        .call_retrying(|s| s.funding_work_boundary())
                        .await,
                    &mut lane.read_failure,
                )?
                else {
                    lane.pass_due = clock.after_poll(self.poll_seconds.max(1));
                    continue;
                };
                lane.through = through;
                lane.cursor = (String::new(), String::new());
                lane.exhausted = false;
            }
            if lane.exhausted || waiting {
                continue;
            }
            if kind == Kind::Status {
                let after = lane.cursor.clone();
                let upper = lane.through;
                let page = self
                    .store
                    .call_retrying(move |s| s.funding_status_page(&after, upper))
                    .await;
                let Some(page) = read_result(page, &mut lane.read_failure)? else {
                    lane.pass_due = clock.after_poll(self.poll_seconds.max(1));
                    lane.exhausted |= once;
                    continue;
                };
                if page.is_empty() {
                    lane.exhausted = true;
                    lane.pass_due = clock.after_poll(self.poll_seconds.max(1));
                    continue;
                }
                #[cfg(test)]
                if let Some(hook) = &self.inventory_test_hook {
                    hook.captured(kind).await;
                }
                lane.cursor = page.last().unwrap().0.clone();
                for (_, entry) in page {
                    match entry {
                        Ok(Some(request)) => pending.push_back(Pending::Status(request)),
                        Ok(None) => {}
                        Err(fault) => {
                            report_decode_failure(&fault);
                            lane.decode_failure.get_or_insert(fault);
                        }
                    }
                }
                continue;
            }
            let after = lane.cursor.0.clone();
            let upper = lane.through;
            let page = self
                .store
                .call_retrying(move |s| {
                    s.funding_work_page(&after, upper)?
                        .into_iter()
                        .map(|entry| {
                            let selected = match &entry.1 {
                                Ok(work) if s.bootstrap_group_selected(&work.job.pool_name) => {
                                    s.bootstrap_job_selected(&work.job.id)?
                                }
                                Ok(_) => false,
                                Err(_) => false,
                            };
                            Ok((entry, selected))
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .await;
            let Some(page) = read_result(page, &mut lane.read_failure)? else {
                lane.pass_due = clock.after_poll(self.poll_seconds.max(1));
                lane.exhausted |= once;
                continue;
            };
            if page.is_empty() {
                lane.exhausted = true;
                lane.pass_due = clock.after_poll(self.poll_seconds.max(1));
                continue;
            }
            #[cfg(test)]
            if let Some(hook) = &self.inventory_test_hook {
                hook.captured(kind).await;
            }
            self.queue_funding_page(lane, pending, page, refills, clock, (health_after, once))
                .await?;
        }
        Ok(())
    }

    async fn queue_funding_page(
        &self,
        lane: &mut LaneInventory,
        pending: &mut VecDeque<Pending>,
        page: Vec<(crate::rotation::store::scheduling::FundingEntry, bool)>,
        refills: &ServingRefills,
        clock: &TickClock,
        (health_after, once): (u64, bool),
    ) -> Result<()> {
        let kind = lane.kind;
        for ((id, entry), bootstrap_selected) in page {
            let FundingWork { job, facts } = match entry {
                Ok(work) => work,
                Err(fault) => {
                    lane.cursor.0 = id;
                    report_decode_failure(&fault);
                    lane.decode_failure.get_or_insert(fault);
                    continue;
                }
            };
            let work = if kind == Kind::Credit {
                self.reconcile_inventory_job(
                    job,
                    facts,
                    clock,
                    health_after,
                    &mut lane.read_failure,
                )
                .await?
            } else {
                Some((job, facts))
            };
            if let Some((job, facts)) = work {
                let selected = self.new_funding_selected(&job.pool_name)
                    && bootstrap_selected
                    && !matches!(
                        refills.groups.get(&job.pool_name),
                        Some(GroupRefill::Deferred)
                    );
                let [credit, _, source, quote] = applicable_work(&facts, selected);
                let prepare = preparation_credit_needed(&facts, selected);
                let item = match kind {
                    Kind::Credit if credit || prepare => Some(Pending::Credit(job, prepare)),
                    Kind::Source if source && !quote => Some(Pending::Source(job, prepare)),
                    Kind::Quote if quote => Some(Pending::QuotePrerequisite(job)),
                    _ => None,
                };
                pending.extend(item);
            }
            if lane.read_failure.is_some() && !once {
                lane.pass_due = clock.after_poll(self.poll_seconds.max(1));
                break;
            }
            lane.cursor.0 = id;
            if lane.read_failure.is_some() {
                break;
            }
        }
        Ok(())
    }

    async fn reconcile_inventory_job(
        &self,
        mut job: FundingJob,
        mut facts: FundingFacts,
        clock: &TickClock,
        health_after: u64,
        first_error: &mut Option<anyhow::Error>,
    ) -> Result<Option<(FundingJob, FundingFacts)>> {
        // A credit can commit before completion publication encounters contention.
        // Rediscover the unfinished operation even if no network lane needs it.
        if facts.provider_success && facts.source_pending || facts.credited_source_settlement_due()
        {
            let (id, operation) = (job.id.clone(), job.operation_id.clone());
            let settled = self
                .store
                .call_retrying(move |s| s.settle_funding_source(&id, &operation))
                .await;
            let Some(Some(updated)) = read_result(settled, first_error)? else {
                return Ok(None);
            };
            (job, facts) = updated;
        }
        if !facts.refund_reserve_released
            && job
                .started_at
                .is_some_and(|started| clock.now().saturating_sub(started) >= health_after)
            && !job.timed_out
        {
            let (id, operation) = (job.id.clone(), job.operation_id.clone());
            let marked = self
                .store
                .call_retrying(move |s| s.mark_funding_operation_timeout(&id, &operation))
                .await;
            job.timed_out = read_result(marked, first_error)?.is_some();
        }
        Ok(Some((job, facts)))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_pending_item(
        &self,
        item: Pending,
        kind: Kind,
        preparation_observed: bool,
        flight: &mut InFlight<<B::Observations as FundingObservations>::QuoteRequest>,
        reader: &B::Observations,
        lease: &Lease,
        clock: &TickClock,
        stop: &CancellationToken,
    ) {
        match item {
            Pending::Status(request) => {
                flight.status_active += 1;
                let reader = reader.clone();
                let store = self.store.clone();
                let stop = stop.clone();
                flight.reads.push(
                    async move {
                        let (id, operation) = (request.id.clone(), request.operation_id.clone());
                        let observe = async {
                            let (quote, retained) = store
                                .call_retrying(move |s| {
                                    let (bytes, retained) =
                                        s.funding_status_request(&id, &operation)?;
                                    Ok((crate::strict_json::from_slice::<Quote>(&bytes)?, retained))
                                })
                                .await?;
                            if retained {
                                tracing::debug!(wallet=%request.pool_name,wallet_id=%request.wallet_id,
                                    job_id=%request.id,operation=%request.operation_id,
                                    "Checking an earlier funding request that still awaits a final provider outcome; possible late credit keeps wallet retirement deferred");
                            }
                            reader
                                .status_observation(quote)
                                .instrument(tracing::debug_span!("funding_status", wallet=%request.pool_name,
                                    job_id=%request.id, operation=%request.operation_id))
                                .await
                        };
                        let result = stop
                            .run_until_cancelled(observe)
                            .await
                            .unwrap_or_else(|| {
                                Err(anyhow::anyhow!("funding status observation cancelled"))
                            });
                        Completed::Status { request, result }
                    }
                    .boxed(),
                );
            }
            Pending::Credit(job, preparing) => {
                flight.credit_active += 1;
                let reader = reader.clone();
                let store = self.store.clone();
                let stop = stop.clone();
                let scoped = self.allocation_selection.is_some();
                flight.reads.push(
                    async move {
                        let result = async {
                            if scoped && preparing {
                                let (id, operation) = (job.id.clone(), job.operation_id.clone());
                                let observe = store
                                    .call_retrying(move |s| {
                                        Ok(s.bootstrap_job_selected(&id)?
                                            || s.funding_work_facts(&id, &operation)?
                                                .credit_needed())
                                    })
                                    .await?;
                                if !observe {
                                    return Err(
                                        crate::rotation::store::bootstrap::BootstrapFundingPaused
                                            .into(),
                                    );
                                }
                            }
                            Ok(reader
                                .credit_observation_until(job.clone(), preparing, stop)
                                .await
                                .map_or(Observation::None, |observed| {
                                    Observation::Credit(observed, preparing)
                                }))
                        }
                        .await;
                        Completed::Work(Box::new(Completion { job, kind, result }))
                    }
                    .boxed(),
                );
            }
            Pending::Source(job, _) | Pending::QuotePrerequisite(job) => {
                flight.source_active = true;
                let worker = self.clone();
                let lease = lease.clone();
                let epoch = clock.now();
                // An accepted mutable step owns the lease even
                // if an outer scheduler error drops its waiter.
                let task = tokio::spawn(async move {
                    let _lease = lease;
                    let source_clock = TickClock {
                        epoch,
                        started: tokio::time::Instant::now(),
                    };
                    tracing::debug!(wallet=%job.pool_name,job_id=%job.id,operation=%job.operation_id,stage=job.status_label(),
                        "ZEC funding source step started");
                    let result = worker
                        .source_step(&job, &source_clock, preparation_observed)
                        .await;
                    tracing::debug!(wallet=%job.pool_name,job_id=%job.id,operation=%job.operation_id,stage=job.status_label(),
                        elapsed_seconds=source_clock.started.elapsed().as_secs(),successful=result.is_ok(),
                        "ZEC funding source step finished");
                    Completion { job, kind, result }
                });
                flight.reads.push(
                    async move {
                        Completed::Work(Box::new(
                            task.await.expect("funding source owner panicked"),
                        ))
                    }
                    .boxed(),
                );
            }
        }
    }

    fn dispatch_pending(
        &self,
        pending: &mut VecDeque<Pending>,
        flight: &mut InFlight<<B::Observations as FundingObservations>::QuoteRequest>,
        reader: &B::Observations,
        lease: &Lease,
        clock: &TickClock,
        stop: &CancellationToken,
    ) {
        let mut capacity_deferred = [false; 4];
        let mut metadata_deferred = false;
        for _ in 0..pending.len() {
            let item = pending.pop_front().unwrap();
            let kind = item.execution_kind();
            let preparation_observed = match &item {
                Pending::Credit(job, true) | Pending::Source(job, _) => lease
                    .state
                    .lock()
                    .expect("funding schedule lock")
                    .preparation_observed(job),
                _ => false,
            };
            if matches!(&item, Pending::Credit(_, true)) && preparation_observed
                || matches!(&item, Pending::Source(_, true)) && !preparation_observed
            {
                continue;
            }
            if item.lane() == Kind::Quote
                && (flight.quote_active == QUOTE_READS
                    || flight.quote_pending.is_some()
                    || flight.active.contains(&Key {
                        operation: item.operation().to_owned(),
                        kind: Kind::Quote,
                    }))
            {
                capacity_deferred[Kind::Quote as usize] |=
                    flight.quote_active == QUOTE_READS || flight.quote_pending.is_some();
                // The prerequisite lane keeps its own bounded page;
                // occupied quote HTTP slots cannot hold the source
                // reconciliation cursor behind unrelated allocations.
                pending.push_back(item);
                continue;
            }
            let key = Key {
                operation: item.operation().to_owned(),
                kind,
            };
            if flight.active.contains(&key) {
                continue;
            }
            // Source is one rolling serialized lane. It never parks
            // a page of status/credit behind an occupied treasury.
            if kind == Kind::Source && flight.source_active {
                capacity_deferred[Kind::Source as usize] = true;
                // Retain only this source lane's bounded page. Other
                // lane cursors continue independently while owned work drains.
                pending.push_back(item);
                continue;
            }
            if (kind == Kind::Credit && flight.credit_active == CREDIT_READS)
                || (kind == Kind::Status && flight.status_active == STATUS_READS)
            {
                capacity_deferred[kind as usize] = true;
                pending.push_back(item);
                continue;
            }
            let ready = {
                let mut state = lease.state.lock().expect("funding schedule lock");
                state.admit(
                    &key,
                    matches!(&item, Pending::QuotePrerequisite(_)),
                    clock.now(),
                    &flight.active,
                )
            };
            match ready {
                Admission::NotDue => continue,
                Admission::MetadataFull => {
                    metadata_deferred = true;
                    pending.push_back(item);
                    continue;
                }
                Admission::Ready => {}
            }
            flight.active.insert(key);
            self.spawn_pending_item(
                item,
                kind,
                preparation_observed,
                flight,
                reader,
                lease,
                clock,
                stop,
            );
        }
        if capacity_deferred.into_iter().any(|deferred| deferred) || metadata_deferred {
            tracing::debug!(
                credit_capacity = CREDIT_READS,
                status_capacity = STATUS_READS,
                quote_capacity = QUOTE_READS,
                source_capacity = 1,
                quote_prerequisite_capacity = 1,
                metadata_capacity_per_kind = RECORDS,
                credit_deferred = capacity_deferred[Kind::Credit as usize],
                status_deferred = capacity_deferred[Kind::Status as usize],
                source_deferred = capacity_deferred[Kind::Source as usize],
                source_operation = flight
                    .active
                    .iter()
                    .find(|key| key.kind == Kind::Source)
                    .map(|key| key.operation.as_str()),
                quote_deferred = capacity_deferred[Kind::Quote as usize],
                metadata_deferred,
                "Funding observation capacity reached; pending work retained for a later pass"
            );
        }
    }

    fn dispatch_quote(
        &self,
        flight: &mut InFlight<<B::Observations as FundingObservations>::QuoteRequest>,
        reader: &B::Observations,
        lease: &Lease,
        clock: &TickClock,
        stop: &CancellationToken,
    ) {
        if flight.quote_active == QUOTE_READS && flight.quote_pending.is_some() {
            tracing::debug!(
                limit = QUOTE_READS,
                "Funding quote capacity reached; pending prerequisite retained"
            );
        }
        if flight.quote_active < QUOTE_READS
            && let Some((job, request)) = flight.quote_pending.take()
        {
            let key = Key {
                operation: job.operation_id.clone(),
                kind: Kind::Quote,
            };
            let admitted = lease.state.lock().expect("funding schedule lock").admit(
                &key,
                false,
                clock.now(),
                &flight.active,
            );
            if admitted == Admission::Ready {
                flight.active.insert(key);
                flight.quote_active += 1;
                let reader = reader.clone();
                let stop = stop.clone();
                flight.reads.push(
                    async move {
                        let result = stop
                            .run_until_cancelled(reader.quote(request))
                            .await
                            .map_or(Ok(Observation::None), |result| {
                                result.map(Observation::Quote)
                            });
                        Completed::Work(Box::new(Completion {
                            job,
                            kind: Kind::Quote,
                            result,
                        }))
                    }
                    .boxed(),
                );
            } else {
                if admitted == Admission::MetadataFull {
                    tracing::debug!(
                        limit_records = RECORDS,
                        "Funding scheduling metadata capacity reached; pending quote retained"
                    );
                }
                flight.quote_pending = Some((job, request));
            }
        }
    }

    async fn publish_status(
        &self,
        lease: &Lease,
        request: FundingStatusRequest,
        result: Result<super::super::near::StatusObservation>,
        clock: &TickClock,
    ) -> Result<()> {
        let instant = clock.now();
        let observed = result.as_ref().ok().map(|observation| observation.status);
        let details = result
            .as_ref()
            .ok()
            .map(|observation| observation.details.clone())
            .unwrap_or_default();
        if let Some(status) = observed {
            tracing::debug!(wallet=%request.pool_name,job_id=%request.id,
                operation=%request.operation_id,near_status=?status,
                "NEAR swap status response validated");
        }
        let result = match result {
            Ok(observation) => {
                let status = observation.status;
                let (id, operation) = (request.id.clone(), request.operation_id.clone());
                self.store
                    .call_retrying(move |s| {
                        s.record_provider_outcome(&id, &operation, &status, instant)
                    })
                    .await
            }
            Err(error) => Err(error),
        };
        let result = preserve_contention(result)?;
        // Every accepted request completes its cadence before any current-job
        // reporting. A rollover during publication cannot lose this request's floor.
        let condition = result.as_ref().err().and_then(startup_funding_condition);
        let error = result.as_ref().err().map(|error| {
            let category = safe_error(error, FundingStep::Status);
            tracing::debug!(wallet=%request.pool_name,wallet_id=%request.wallet_id,
                job_id=%request.id,operation=%request.operation_id,category,
                "Wallet funding request observation unavailable; the accepted request is retained and checks will retry");
            category
        });
        let (previously_unavailable, status_changed) = {
            let mut state = lease.state.lock().expect("funding schedule lock");
            let previous = state
                .records
                .get(&Key {
                    operation: request.operation_id.clone(),
                    kind: Kind::Status,
                })
                .is_some_and(|record| record.error.is_some());
            state.complete(
                (&request.id, &request.operation_id),
                Kind::Status,
                clock.ceil_epoch(tokio::time::Instant::now()),
                RetrySchedule::Poll(self.poll_seconds, false),
                error.clone(),
                condition,
            );
            let record = state.records.get_mut(&Key {
                operation: request.operation_id.clone(),
                kind: Kind::Status,
            });
            let changed = if let Some(record) = record {
                let reported = observed.map(|status| (status, details.clone()));
                let changed = reported.is_some() && record.reported_status != reported;
                if error.is_none() {
                    record.reported_status = reported;
                }
                changed
            } else {
                false
            };
            (previous, changed)
        };
        report_status_result(
            &request,
            observed,
            error.as_deref(),
            previously_unavailable,
            status_changed,
            &details,
        );
        let (id, operation) = (request.id.clone(), request.operation_id.clone());
        let selected_pool = self.new_funding_selected(&request.pool_name);
        let deferred_participant = self.bootstrap_participants.contains(&request.pool_name);
        let current = self
            .store
            .call_retrying(move |s| {
                if s.funding_current_operation(&id)?.as_deref() != Some(operation.as_str()) {
                    return Ok(None);
                }
                let job = s.funding_job(&id)?.context("funding job missing")?;
                let facts = s.funding_work_facts(&id, &operation)?;
                let selected = selected_pool
                    && s.bootstrap_job_selected(&id)?
                    && (!deferred_participant || s.bootstrap_funding_active(&job.pool_id)?);
                Ok(Some((job, facts, selected)))
            })
            .await?;
        if let Some((job, facts, selected)) = current {
            self.publish_health(
                lease,
                &job,
                Kind::Status,
                applicable_work(&facts, selected),
                instant,
            )
            .await?;
        }
        Ok(())
    }

    async fn normalize_observation(
        &self,
        job: &FundingJob,
        result: Result<Observation<<B::Observations as FundingObservations>::QuoteRequest>>,
        clock: &TickClock,
    ) -> (
        Result<()>,
        Option<Handoff<<B::Observations as FundingObservations>::QuoteRequest>>,
        Option<u64>,
    ) {
        let mut prerequisite = None;
        let mut credit_due = None;
        let normalized = match result {
            Ok(Observation::Credit(observation, preparing)) => {
                // Round the shared monotonic deadline outward once.
                credit_due = observation.next_due.map(|due| clock.ceil_epoch(due));
                observation.result.or_else(|error| {
                    if !preparing || balance_store_error(&error) {
                        return Err(error);
                    }
                    tracing::debug!(
                        category = "funding_destination_observation_unavailable",
                        "Initial funding destination observation unavailable; continuing with existing claim information"
                    );
                    Ok(())
                })
            }
            Ok(Observation::None | Observation::Prepared) => Ok(()),
            Ok(Observation::Prerequisite(request)) => {
                prerequisite = Some(Handoff::Quote(Box::new(job.clone()), request));
                Ok(())
            }
            Ok(Observation::Quote(quote)) => {
                let (id, operation) = (job.id.clone(), job.operation_id.clone());
                self.store
                    .call_retrying(move |s| {
                        ensure!(quote.deposit.is_some(), "cannot fund from dry quote");
                        let target = quote.output_atomic()?.to_string();
                        s.save_funding_quote_for_operation(
                            &id,
                            &operation,
                            &serde_json::to_vec(&quote)?,
                            &target,
                        )
                    })
                    .await
            }
            Err(error) => Err(error),
        };
        (normalized, prerequisite, credit_due)
    }

    async fn publish_observation(
        &self,
        lease: &Lease,
        completion: Completion<<B::Observations as FundingObservations>::QuoteRequest>,
        clock: &TickClock,
    ) -> Result<Option<Handoff<<B::Observations as FundingObservations>::QuoteRequest>>> {
        let instant = clock.now();
        let Completion { job, kind, result } = completion;
        let prepared = matches!(&result, Ok(Observation::Prepared));
        let preparing = matches!(&result, Ok(Observation::Credit(_, true)));
        let (result, prerequisite, credit_due) =
            self.normalize_observation(&job, result, clock).await;
        if result.as_ref().is_err_and(|error| {
            error.is::<crate::rotation::store::bootstrap::BootstrapFundingPaused>()
        }) {
            lease.state.lock().expect("funding schedule lock").complete(
                (&job.id, &job.operation_id),
                kind,
                clock.ceil_epoch(tokio::time::Instant::now()),
                RetrySchedule::Poll(self.poll_seconds, false),
                None,
                None,
            );
            return Ok(None);
        }
        let step = match kind {
            Kind::Credit if preparing => FundingStep::Prepare,
            Kind::Credit => FundingStep::Credit,
            Kind::Status => FundingStep::Status,
            Kind::Source => FundingStep::from_job(&job),
            Kind::Quote => FundingStep::Quote,
        };
        let result = preserve_contention(result)?;
        let successful = result.is_ok();
        let (id, operation, wallet) = (
            job.id.clone(),
            job.operation_id.clone(),
            job.wallet_id.clone(),
        );
        let new_funding_selected = self.new_funding_selected(&job.pool_name);
        let deferred_participant = self.bootstrap_participants.contains(&job.pool_name);
        let completion = self
            .store
            .call_retrying(move |s| {
                let Some(current) = s.funding_job(&id)? else {
                    return Ok(None);
                };
                if current.operation_id != operation || current.wallet_id != wallet {
                    return Ok(None);
                }
                // The initial-credit claim is a scalar fact. Storage failures
                // belong to this shared serialized owner.
                s.finish_funding_if_proven(&id, &operation)?;
                let current = s.funding_job(&id)?.context("funding job missing")?;
                let facts = s.funding_work_facts(&id, &operation)?;
                let new_funding_selected = new_funding_selected
                    && s.bootstrap_job_selected(&id)?
                    && (!deferred_participant || s.bootstrap_funding_active(&current.pool_id)?);
                let needs_credit = preparation_credit_needed(&facts, new_funding_selected);
                let prepared_for_submission = successful
                    && prepared
                    && facts.source_pending
                    && facts.source_submission.as_deref() == Some("PREPARED");
                Ok(Some((
                    applicable_work(&facts, new_funding_selected),
                    needs_credit,
                    prepared_for_submission,
                    current,
                )))
            })
            .await?;
        let Some((mut applicable, needs_credit, prepared_for_submission, current)) = completion
        else {
            return Ok(None);
        };
        let checked_preparation = preparing && successful && needs_credit;
        let quoted_for_credit = kind == Kind::Quote && successful && needs_credit;
        let failure = result.err();
        let wait = failure.as_ref().and_then(waiting_reason);
        if let Some(reason) = wait {
            tracing::debug!(job_id=%job.id,pool_id=%job.pool_id,step=?step,reason,"funding awaiting chain confirmation; polling automatically");
        }
        let condition = failure.as_ref().and_then(startup_funding_condition);
        let (error, notice) = match failure.filter(|_| wait.is_none()) {
            Some(error) => {
                let (category, notice) = self
                    .report_observation_problem(lease, &job, kind, step, &error)
                    .await?;
                (Some(category), notice)
            }
            None => (None, None),
        };
        {
            let mut state = lease.state.lock().expect("funding schedule lock");
            if let Some(notice) = notice
                && notice.replaces(state.treasury_notice)
            {
                state.treasury_notice = Some(notice);
            } else if kind == Kind::Source && successful && prerequisite.is_none() {
                state.treasury_notice = None;
            }
            let schedule = if checked_preparation || preparing && !needs_credit {
                // A held one-time check must never delay recurring credit
                // after the source has accepted inputs.
                RetrySchedule::At(instant)
            } else {
                credit_due.map_or(
                    RetrySchedule::Poll(self.poll_seconds, job.timed_out),
                    RetrySchedule::At,
                )
            };
            state.complete(
                (&job.id, &job.operation_id),
                kind,
                clock.ceil_epoch(tokio::time::Instant::now()),
                schedule,
                error,
                condition,
            );
            if checked_preparation {
                state.preparation_credit.insert(
                    job.id.clone(),
                    (job.wallet_id.clone(), job.operation_id.clone()),
                );
            } else if !needs_credit {
                state.preparation_credit.remove(&job.id);
            }
            applicable[Kind::Credit as usize] |=
                needs_credit && !state.preparation_observed(&current);
            if prepared_for_submission || checked_preparation || quoted_for_credit {
                state.advance_source(&job.operation_id, instant);
            }
        }
        self.publish_health(lease, &job, kind, applicable, instant)
            .await?;
        if checked_preparation {
            return Ok(Some(Handoff::Prepare(current.id)));
        }
        if quoted_for_credit {
            return Ok(Some(Handoff::RevisitCredit));
        }
        Ok(prerequisite)
    }

    async fn report_observation_problem(
        &self,
        lease: &Lease,
        job: &FundingJob,
        kind: Kind,
        step: FundingStep,
        error: &anyhow::Error,
    ) -> Result<(String, Option<TreasuryNotice>)> {
        let id = job.id.clone();
        let pool_name = job.pool_name.clone();
        let bootstrap = self.bootstrap_policy.clone();
        let check_degraded = funding_condition(error)
            == Some(super::super::error::FundingCondition::InsufficientFunds)
            && matches!(
                super::super::error::TreasuryFunds::from_error(error),
                super::super::error::TreasuryFunds::Shortfall
            );
        let context = self
            .store
            .call_retrying(move |s| {
                let wallet_type = s.funding_wallet_type(&id)?;
                let degraded = if check_degraded {
                    s.pool_shortfall_is_degraded(&pool_name, bootstrap.as_ref())?
                } else {
                    false
                };
                Ok((wallet_type, degraded))
            })
            .await;
        // The original failure still needs its first report. A later read
        // can upgrade a shortfall once wallet degradation is established.
        let (wallet_type, degraded) =
            read_result(context, &mut None)?.unwrap_or_else(|| ("unknown".into(), false));
        let notice = treasury_notice(error, degraded);
        let (previous_error, previous_treasury_notice) = {
            let state = lease.state.lock().expect("funding schedule lock");
            (
                state.records[&Key {
                    operation: job.operation_id.clone(),
                    kind,
                }]
                    .error
                    .clone(),
                state.treasury_notice,
            )
        };
        let category = report_observation_failure(
            job,
            &wallet_type,
            kind,
            step,
            error,
            degraded,
            previous_error.as_deref(),
            previous_treasury_notice,
        );
        Ok((category, notice))
    }

    /// Health is reporting for a current operation. The acquisition has already
    /// completed its own cadence independently of this optional publication.
    async fn publish_health(
        &self,
        lease: &Lease,
        job: &FundingJob,
        kind: Kind,
        applicable: [bool; 4],
        instant: u64,
    ) -> Result<()> {
        let (next, streak, health, condition) = {
            let state = lease.state.lock().expect("funding schedule lock");
            let (next, streak, health) = state.health(&job.operation_id, instant, applicable);
            let condition = state.condition(&job.operation_id, applicable, kind == Kind::Source);
            (next, streak, health, condition)
        };
        let (id, operation) = (job.id.clone(), job.operation_id.clone());
        let stage = self
            .store
            .call_retrying(move |s| {
                if s.funding_current_operation(&id)?.as_deref() != Some(operation.as_str()) {
                    return Ok(None);
                }
                s.record_funding_observation_health(
                    &id,
                    &operation,
                    next,
                    streak,
                    health.as_deref(),
                )?;
                match condition {
                    Some(condition) => s.observe_funding_condition(&id, &operation, condition)?,
                    None => s.clear_non_source_funding_condition(&id, &operation)?,
                }
                let current = s.funding_job(&id)?.context("funding job missing")?;
                Ok(Some((current.status_label(), s.funding_wallet_type(&id)?)))
            })
            .await;
        if let Some(Some((stage, wallet_type))) = read_result(stage, &mut None)? {
            let report = lease
                .state
                .lock()
                .expect("funding schedule lock")
                .report_stage(&job.operation_id, stage);
            if let Some(report) = report {
                // Store emits the single post-commit INFO completion log when
                // completion_outcome transitions from NULL.
                if stage != "complete" {
                    // This is a current-state observation, not a database transition.
                    // Sibling reads may have started with older job snapshots.
                    match report {
                        StageReport::Initial => {
                            tracing::debug!(wallet=%job.pool_name,size=%wallet_type,status=stage,
                            "Current saved funding status; NEAR status is checked separately")
                        }
                        StageReport::Changed => {
                            tracing::info!(wallet=%job.pool_name,size=%wallet_type,status=stage,"Funding progress")
                        }
                    }
                    tracing::debug!(job_id=%job.id,pool_id=%job.pool_id,kind=?kind,observed_stage=stage,"Funding progress correlation");
                }
            }
        }
        Ok(())
    }
}

/// Report observation availability separately from the local workflow phase.
/// Only a successfully saved response can announce recovery or a final outcome.
fn report_status_result(
    request: &FundingStatusRequest,
    observed: Option<SwapStatus>,
    error: Option<&str>,
    previously_unavailable: bool,
    status_changed: bool,
    details: &super::super::near::StatusDetails,
) {
    if let Some(category) = error {
        if !previously_unavailable {
            let stage = if observed.is_some() {
                "publication"
            } else {
                "acquisition"
            };
            tracing::info!(wallet=%request.pool_name,operation=%request.operation_id,stage,category,
                "NEAR swap status check could not complete; the accepted request is retained and checks will retry");
        }
        return;
    }
    if previously_unavailable {
        tracing::info!(wallet=%request.pool_name,operation=%request.operation_id,
            "NEAR swap status checks resumed successfully");
    }
    if !status_changed {
        return;
    }
    let message = match observed {
        Some(SwapStatus::Success) => {
            "NEAR reported swap success; destination credit is verified separately"
        }
        Some(SwapStatus::Refunded) => {
            "NEAR reports REFUNDED; recovery checks the source transaction and the saved refund receiver"
        }
        Some(SwapStatus::Failed) => {
            "NEAR reports FAILED; recovery checks the original source transaction and swap outcome"
        }
        _ => return,
    };
    tracing::info!(wallet=%request.pool_name,operation=%request.operation_id,
        near_status=observed.map(SwapStatus::provider_name), refund_reason=details.refund_reason,
        deposited_zatoshi=details.deposited_zatoshi, refunded_zatoshi=details.refunded_zatoshi,
        "{message}");
}

impl State {
    fn preparation_observed(&self, job: &FundingJob) -> bool {
        self.preparation_credit
            .get(&job.id)
            .is_some_and(|(wallet, operation)| {
                wallet == &job.wallet_id && operation == &job.operation_id
            })
    }

    /// A successful local handoff can advance an earlier successful source step,
    /// never erase a source observation failure or its independent backoff.
    fn advance_source(&mut self, operation: &str, now: u64) {
        if let Some(record) = self.records.get_mut(&Key {
            operation: operation.to_owned(),
            kind: Kind::Source,
        }) && record.error.is_none()
            && record.streak == 0
        {
            record.due = record.due.min(now);
        }
    }
    fn report_stage(&mut self, operation: &str, stage: &'static str) -> Option<StageReport> {
        let previous = self
            .records
            .iter()
            .filter(|(key, _)| key.operation == operation)
            .find_map(|(_, record)| record.reported_stage);
        let report = match previous {
            Some(previous) if previous == stage => None,
            Some(_) => Some(StageReport::Changed),
            None => Some(StageReport::Initial),
        };
        for (key, record) in &mut self.records {
            if key.operation == operation {
                record.reported_stage = Some(stage);
            }
        }
        report
    }

    fn admit(
        &mut self,
        key: &Key,
        quote_prerequisite: bool,
        now: u64,
        active: &BTreeSet<Key>,
    ) -> Admission {
        if quote_prerequisite
            && self
                .records
                .get(&Key {
                    operation: key.operation.clone(),
                    kind: Kind::Quote,
                })
                .is_some_and(|record| record.due > now)
        {
            return Admission::NotDue;
        }
        if let Some(record) = self.records.get(key) {
            return if record.due <= now {
                Admission::Ready
            } else {
                Admission::NotDue
            };
        }
        if self
            .records
            .keys()
            .filter(|other| other.kind == key.kind)
            .count()
            == RECORDS
        {
            let Some(old) = self
                .records
                .iter()
                .filter(|(other, record)| {
                    other.kind == key.kind && record.due <= now && !active.contains(*other)
                })
                .min_by_key(|(_, record)| record.due)
                .map(|(key, _)| key.clone())
            else {
                return Admission::MetadataFull;
            };
            self.records.remove(&old);
            tracing::debug!(limit_records = RECORDS, observation = ?key.kind,
                "Funding scheduling metadata capacity reached; due inactive record evicted");
        }
        // Persisted next_poll is aggregate reporting from older coordinators;
        // it cannot assign one kind's outage to another kind after reopen.
        let due = 0;
        self.records.insert(
            key.clone(),
            Record {
                reported_stage: None,
                reported_status: None,
                due,
                streak: 0,
                error: None,
                condition: None,
            },
        );
        Admission::Ready
    }
    fn complete(
        &mut self,
        identity: (&str, &str),
        kind: Kind,
        now: u64,
        schedule: RetrySchedule,
        error: Option<String>,
        condition: Option<super::super::error::FundingCondition>,
    ) {
        let key = Key {
            operation: identity.1.to_owned(),
            kind,
        };
        let record = self
            .records
            .get_mut(&key)
            .expect("owned observation record");
        record.streak = if error.is_some() {
            record.streak.saturating_add(1)
        } else {
            0
        };
        record.due = match schedule {
            RetrySchedule::At(due) => due,
            RetrySchedule::Poll(poll, timed_out) => {
                let delay = poll
                    .saturating_mul(1u64 << record.streak.min(6))
                    .min(300)
                    .max(
                        if kind == Kind::Credit || (kind != Kind::Quote && error.is_some()) {
                            OBSERVATION_POLL_SECONDS
                        } else if kind == Kind::Quote && timed_out {
                            60
                        } else {
                            1
                        },
                    );
                let jitter =
                    identity.0.bytes().map(u64::from).sum::<u64>() % poll.saturating_add(1).max(1);
                now.saturating_add(delay).saturating_add(jitter)
            }
        };
        record.error = error;
        record.condition = condition;
    }
    /// Returns `Some(condition)` to publish to `Store::observe_funding_condition`,
    /// or `None` to leave `Store`'s current condition unchanged (preventing a
    /// non-Source completion from resurrecting or erasing a Source shortfall).
    fn condition(
        &self,
        operation: &str,
        applicable: [bool; 4],
        source_publication: bool,
    ) -> Option<Option<super::super::error::FundingCondition>> {
        use super::super::error::FundingCondition;
        let mut first = None;
        let mut source_assessment = false;
        for kind in [Kind::Source, Kind::Quote, Kind::Status, Kind::Credit] {
            if !applicable[kind as usize] {
                continue;
            }
            let Some(condition) = self
                .records
                .get(&Key {
                    operation: operation.to_owned(),
                    kind,
                })
                .and_then(|record| record.condition)
            else {
                continue;
            };
            if condition == FundingCondition::EvidenceInvalid {
                return Some(Some(condition));
            }
            if condition == FundingCondition::AuthenticationRequired {
                if kind == Kind::Quote {
                    first = Some(condition);
                }
                continue;
            }
            if !source_publication
                && kind == Kind::Source
                && matches!(
                    condition,
                    FundingCondition::InsufficientFunds
                        | FundingCondition::Confirming
                        | FundingCondition::SourceFence(_)
                )
            {
                source_assessment = true;
                continue;
            }
            first.get_or_insert(condition);
        }
        if first.is_none() && source_assessment {
            None
        } else {
            Some(first)
        }
    }
    fn health(
        &self,
        operation: &str,
        now: u64,
        applicable: [bool; 4],
    ) -> (u64, u32, Option<String>) {
        let entries: Vec<_> = self
            .records
            .iter()
            .filter(|(key, _)| key.operation == operation && applicable[key.kind as usize])
            .collect();
        let due = entries
            .iter()
            .map(|(_, record)| record.due)
            .min()
            .unwrap_or(now)
            .max(now);
        let streak = entries
            .iter()
            .map(|(_, record)| record.streak)
            .max()
            .unwrap_or(0);
        // Diagnostics remain presentation-only. Typed current observations are
        // independently retained in the same bounded scheduling records.
        let integrity = entries.iter().find_map(|(_, record)| {
            record
                .error
                .as_ref()
                .filter(|_| {
                    record.condition == Some(super::super::error::FundingCondition::EvidenceInvalid)
                })
                .cloned()
        });
        let error = integrity.or_else(|| {
            [Kind::Source, Kind::Quote, Kind::Status, Kind::Credit]
                .into_iter()
                .find_map(|kind| {
                    entries
                        .iter()
                        .find(|(key, record)| key.kind == kind && record.error.is_some())
                        .and_then(|(_, record)| record.error.clone())
                })
        });
        (due, streak, error)
    }
}

#[cfg(test)]
#[path = "scheduler_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "opportunity_tests.rs"]
mod opportunity_tests;

#[cfg(test)]
#[path = "bootstrap_opportunity_tests.rs"]
mod bootstrap_opportunity_tests;
