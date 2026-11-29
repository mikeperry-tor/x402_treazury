//! Restartable funding coordinator. Bound NEAR fulfillment closes swap work;
//! destination credit independently publishes a wallet's readiness.
use super::{
    base::now,
    near::{Quote, SwapStatus},
    store::{StoreHandle, funding::FundingJob},
};
use anyhow::{Context, Result, ensure};
use std::future::Future;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

pub(crate) mod scheduler;
use scheduler::Observation;

/// An acquisition may supply its existing owner schedule instead of asking the
/// operation scheduler to impose another network backoff.
pub struct CreditObservation {
    pub result: Result<()>,
    pub next_due: Option<tokio::time::Instant>,
}

pub trait FundingObservations: Clone + Send + Sync + 'static {
    type QuoteRequest: Clone + Send + Sync + 'static;
    fn quote(&self, request: Self::QuoteRequest) -> impl Future<Output = Result<Quote>> + Send;
    fn status(&self, quote: Quote) -> impl Future<Output = Result<SwapStatus>> + Send;
    fn status_observation(
        &self,
        quote: Quote,
    ) -> impl Future<Output = Result<super::near::StatusObservation>> + Send {
        async move { self.status(quote).await.map(Into::into) }
    }
    fn credit(&self, job: FundingJob) -> impl Future<Output = Result<()>> + Send;
    fn credit_observation(
        &self,
        job: FundingJob,
    ) -> impl Future<Output = CreditObservation> + Send {
        async move {
            CreditObservation {
                result: self.credit(job).await,
                next_due: None,
            }
        }
    }
    /// Observe the destination for an accepted source, or check a quote before
    /// preparation. Backends with an advisory destination reader override the
    /// preparation check. Other backends can proceed after local claim checks.
    fn credit_observation_until(
        &self,
        job: FundingJob,
        preparing: bool,
        stop: CancellationToken,
    ) -> impl Future<Output = Option<CreditObservation>> + Send {
        async move {
            if preparing {
                return Some(CreditObservation {
                    result: Ok(()),
                    next_due: None,
                });
            }
            tokio::select! {
                biased;
                _ = stop.cancelled() => None,
                observed = self.credit_observation(job) => Some(observed),
            }
        }
    }
}

pub trait FundingBackend: Send + 'static {
    type Observations: FundingObservations;
    fn observations(&self) -> Self::Observations;
    /// Explicit configured groups whose vacancies may be filled ahead of demand.
    fn allocation_groups(&self) -> Vec<String> {
        Vec::new()
    }
    /// Reports whether recovery attempted the ordinary source observation.
    /// The worker reconciles remaining pending work only when it did not.
    fn recover(
        &mut self,
        _job: &FundingJob,
    ) -> impl Future<Output = Result<Option<crate::treasury::recovery::RecoveryObservation>>> + Send
    {
        async { Ok(None) }
    }

    fn recover_with_policy(
        &mut self,
        job: &FundingJob,
        allow_new_attempt: bool,
    ) -> impl Future<Output = Result<Option<crate::treasury::recovery::RecoveryObservation>>> + Send
    {
        async move {
            if allow_new_attempt {
                self.recover(job).await
            } else {
                Ok(None)
            }
        }
    }

    fn swap_timeout_seconds(&self) -> u64 {
        1800
    }
    fn max_unresolved_stalled_swaps(&self) -> u32 {
        1
    }
    fn quote_prerequisite(
        &mut self,
        job: &FundingJob,
    ) -> impl Future<Output = Result<<Self::Observations as FundingObservations>::QuoteRequest>> + Send;
    #[cfg(test)]
    fn quote(&mut self, job: &FundingJob) -> impl Future<Output = Result<Quote>> + Send {
        async move {
            let request = self.quote_prerequisite(job).await?;
            self.observations().quote(request).await
        }
    }
    fn prepare(
        &mut self,
        job: &FundingJob,
        quote: &Quote,
    ) -> impl Future<Output = Result<()>> + Send;
    fn submit(&mut self, job: &FundingJob) -> impl Future<Output = Result<()>> + Send;
    fn reconcile(&mut self, job: &FundingJob) -> impl Future<Output = Result<bool>> + Send;
    #[cfg(test)]
    fn status(&mut self, quote: &Quote) -> impl Future<Output = Result<SwapStatus>> + Send {
        let reader = self.observations();
        let quote = quote.clone();
        async move { reader.status(quote).await }
    }
    #[cfg(test)]
    fn credit(&mut self, job: &FundingJob) -> impl Future<Output = Result<()>> + Send {
        let reader = self.observations();
        let job = job.clone();
        async move { reader.credit(job).await }
    }
}
// Scheduling tests supply an epoch; elapsed work advances that same clock.
// Every authority decision reads it again after awaited work.
#[derive(Clone, Copy)]
struct TickClock {
    epoch: u64,
    started: tokio::time::Instant,
}
impl TickClock {
    fn now(&self) -> u64 {
        self.epoch.saturating_add(self.started.elapsed().as_secs())
    }
    fn after_poll(&self, seconds: u64) -> u64 {
        self.ceil_epoch(tokio::time::Instant::now())
            .saturating_add(seconds)
    }
    fn ceil_epoch(&self, due: tokio::time::Instant) -> u64 {
        let elapsed = due.saturating_duration_since(self.started);
        self.epoch
            .saturating_add(elapsed.as_secs())
            .saturating_add(u64::from(elapsed.subsec_nanos() != 0))
    }
}

/// Report only typed, value-free causes; storage and upstream prose may contain secrets.
fn report_owner_failure(error: &anyhow::Error) {
    let sqlite = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<rusqlite::Error>());
    let sqlite_code = match sqlite {
        Some(rusqlite::Error::SqliteFailure(code, _)) => Some(code),
        _ => None,
    };
    let io = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>());
    let json = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<serde_json::Error>());
    let category = if sqlite.is_some() {
        "sqlite_failure"
    } else if io.is_some() {
        "io_failure"
    } else if json.is_some() {
        "json_failure"
    } else {
        "internal_failure"
    };
    tracing::error!(
        category,
        sqlite_code = sqlite_code.map(|code| format!("{:?}", code.code)),
        sqlite_extended_code = sqlite_code.map(|code| code.extended_code),
        io_kind = io.map(|error| format!("{:?}", error.kind())),
        json_category = json.map(|error| format!("{:?}", error.classify())),
        "Automatic wallet funding stopped after an internal failure; accepted financial work remains recorded, and this service lifecycle will not restart funding automatically"
    );
}

pub struct FundingWorker<B> {
    pub store: StoreHandle,
    pub backend: std::sync::Arc<tokio::sync::Mutex<B>>,
    pub poll_seconds: u64,
    refill_delays: super::config::RefillDelays,
    bootstrap_participants: std::collections::BTreeSet<String>,
    bootstrap_policy: Option<super::assignment::BootstrapPolicy>,
    allocation_selection: Option<std::collections::BTreeSet<String>>,
    #[cfg(test)]
    inventory_test_hook: Option<std::sync::Arc<scheduler::InventoryTestHook>>,
}
impl<B> Clone for FundingWorker<B> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            backend: self.backend.clone(),
            poll_seconds: self.poll_seconds,
            refill_delays: self.refill_delays.clone(),
            bootstrap_participants: self.bootstrap_participants.clone(),
            bootstrap_policy: self.bootstrap_policy.clone(),
            allocation_selection: self.allocation_selection.clone(),
            #[cfg(test)]
            inventory_test_hook: self.inventory_test_hook.clone(),
        }
    }
}
impl<B: FundingBackend> FundingWorker<B> {
    pub fn new(store: StoreHandle, backend: B, poll_seconds: u64) -> Self {
        Self {
            store,
            backend: std::sync::Arc::new(tokio::sync::Mutex::new(backend)),
            poll_seconds,
            refill_delays: Default::default(),
            bootstrap_participants: Default::default(),
            bootstrap_policy: None,
            allocation_selection: None,
            #[cfg(test)]
            inventory_test_hook: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn with_bootstrap_participants(
        mut self,
        groups: std::collections::BTreeSet<String>,
    ) -> Self {
        self.bootstrap_participants = groups;
        self
    }
    #[cfg(test)]
    pub(crate) fn with_refill_delays(mut self, delays: super::config::RefillDelays) -> Self {
        self.refill_delays = delays;
        self
    }

    pub(crate) fn with_bootstrap_policy(
        mut self,
        policy: Option<super::assignment::BootstrapPolicy>,
    ) -> Self {
        self.bootstrap_participants = policy
            .as_ref()
            .map(|policy| policy.deferred_groups.iter().cloned().collect())
            .unwrap_or_default();
        self.bootstrap_policy = policy;
        self
    }
    /// Restrict new funding attempts while observing existing source work.
    pub(crate) fn with_allocation_selection(
        mut self,
        groups: std::collections::BTreeSet<String>,
    ) -> Self {
        self.allocation_selection = Some(groups);
        self
    }
    fn new_funding_selected(&self, group: &str) -> bool {
        self.allocation_selection
            .as_ref()
            .is_none_or(|groups| groups.contains(group))
    }
    pub async fn run(self, stop: CancellationToken) -> Result<()> {
        self.run_mode(
            stop,
            if crate::qualification::active() {
                scheduler::Mode::Explicit
            } else {
                scheduler::Mode::Serving
            },
        )
        .await
    }
    /// The bootstrap monitor allocates captured vacancies. The worker processes
    /// eligible funding and accepted source or destination observations.
    pub(crate) async fn run_bootstrap(self, stop: CancellationToken) -> Result<()> {
        self.run_mode(stop, scheduler::Mode::Bootstrap).await
    }
    async fn run_mode(self, stop: CancellationToken, mode: scheduler::Mode) -> Result<()> {
        loop {
            if stop.is_cancelled() {
                return Ok(());
            }
            let result = match now() {
                Ok(instant) => self.schedule_mode(instant, stop.clone(), mode).await,
                Err(error) => Err(error),
            };
            match result {
                Err(error)
                    if !error.is::<tokio::task::JoinError>()
                        && !error.is::<scheduler::AlreadyOwned>() =>
                {
                    report_owner_failure(&error);
                    return Err(error);
                }
                result if stop.is_cancelled() => return result,
                Err(error)
                    if error.is::<tokio::task::JoinError>()
                        || error.is::<scheduler::AlreadyOwned>() =>
                {
                    // schedule joins its owner. Accepted source tasks retain the
                    // existing lease and backoff state until their own completion.
                    if error
                        .downcast_ref::<tokio::task::JoinError>()
                        .is_some_and(|error| error.is_panic())
                    {
                        tracing::info!(
                            category = "funding_owner_panic_recovery",
                            "Automatic wallet funding was interrupted by an internal task failure; retrying existing ownership without replaying accepted work"
                        );
                    } else {
                        tracing::debug!(
                            category = "funding_owner_restart_pending",
                            "funding owner exited or remains retained; retrying existing ownership without replay"
                        );
                    }
                }
                result => return result,
            }
            tokio::select! {
                _=stop.cancelled()=>return Ok(()),
                _=tokio::time::sleep(std::time::Duration::from_secs(self.poll_seconds.max(1)))=>{},
            }
        }
    }
    pub async fn tick(&self, instant: u64) -> Result<()> {
        self.schedule(instant, CancellationToken::new(), true).await
    }
    async fn facts(&self, job: &FundingJob) -> Result<super::store::funding::FundingFacts> {
        let id = job.id.clone();
        let operation = job.operation_id.clone();
        self.store
            .call_retrying(move |s| s.funding_facts(&id, &operation))
            .await
    }
    async fn source_step(
        &self,
        job: &FundingJob,
        clock: &TickClock,
        preparation_observed: bool,
    ) -> Result<Observation<<B::Observations as FundingObservations>::QuoteRequest>> {
        use crate::treasury::recovery::RecoveryOutcome;
        // Recovery owns the ordinary submitted-source observation when eligible,
        // including its single canonical expiry proof. Do not sync/lookup twice.
        let (id, operation, pool) = (
            job.id.clone(),
            job.operation_id.clone(),
            job.pool_id.clone(),
        );
        let selected = self.new_funding_selected(&job.pool_name);
        let deferred = self.allocation_selection.is_none()
            && self.bootstrap_participants.contains(&job.pool_name);
        let (original, new_funding_selected, bootstrap_selected) = self
            .store
            .call_retrying(move |s| {
                let facts = s.funding_facts(&id, &operation)?;
                let bootstrap_selected = s.bootstrap_job_selected(&id)?;
                let selected = selected
                    && bootstrap_selected
                    && (!deferred || s.bootstrap_funding_active(&pool)?);
                Ok((facts, selected, bootstrap_selected))
            })
            .await?;
        if original.provider_success
            || (original.refund_reserve_released && !original.source_pending)
            || (original.claim_fulfilled
                && !original.source_pending
                && original.source_submission.is_none())
        {
            return Ok(Observation::None);
        }
        let (unsubmitted_expired, proof_due) =
            if original.source_pending && original.source_submission.is_some() {
                let id = job.operation_id.clone();
                let instant = clock.now();
                self.store
                    .call_retrying(move |s| {
                        let expiry = s.signed_expiry_height(&id)?;
                        let deadline = s.advisory_source_deadline(&id)?;
                        let sync = s.treasury_sync_state()?.sync;
                        Ok((
                            original.source_attempts == 0
                                && deadline.is_some_and(|deadline| deadline <= instant),
                            expiry > 0
                                && sync.is_some_and(|sync| {
                                    sync.height.is_some_and(|height| {
                                        height >= u64::from(expiry) + u64::from(sync.confirmations)
                                    })
                                }),
                        ))
                    })
                    .await?
            } else {
                (false, false)
            };
        let recovery_needed = proof_due
            || if original.source_pending && original.source_attempts == 0 {
                !original.new_funding_allowed
                    || !new_funding_selected
                    || unsubmitted_expired
                    || original.source_submission.is_none()
                    || original.provider_failed
                    || original.provider_refunded
                    || original.provider_incomplete
            } else {
                original.recovery_due()
            };
        let recovery = if original.preparation_accepted || recovery_needed {
            self.backend
                .lock()
                .await
                .recover_with_policy(job, new_funding_selected)
                .await?
        } else {
            None
        };
        let source_observed = recovery
            .as_ref()
            .is_some_and(|result| result.source_observed);
        let mut observation_error = recovery
            .as_ref()
            .and_then(|result| result.confirmation)
            .map(anyhow::Error::new);
        let mut recovery = recovery.map(|result| result.outcome);
        if matches!(recovery, Some(RecoveryOutcome::Recovered)) {
            return Ok(Observation::None);
        }
        let facts = self.facts(job).await?;
        let mut source_reconciled = source_observed;
        // An operator disposition can precede source observation (for example,
        // conflicting evidence or qualification). Retain that liability's normal
        // reconciliation; a source already confirmed by recovery needs no repeat.
        if facts.source_reconciliation_needed() && !source_observed {
            match self.backend.lock().await.reconcile(job).await {
                Ok(_) => source_reconciled = true,
                Err(error) => {
                    if let Some(outcome @ RecoveryOutcome::OperatorRequired(_)) =
                        crate::treasury::recovery::evidence_outcome(&error)
                    {
                        recovery = Some(outcome);
                    }
                    observation_error.get_or_insert(error.context("source_reconciliation_failed"));
                }
            }
        }
        let (id, operation) = (job.id.clone(), job.operation_id.clone());
        let Some((current, facts)) = self
            .store
            .call_retrying(move |s| s.settle_funding_source(&id, &operation))
            .await?
        else {
            return Ok(Observation::None);
        };
        match recovery {
            Some(RecoveryOutcome::OperatorRequired(reason)) => {
                let error = observation_error.map_or_else(
                    || anyhow::anyhow!(RecoveryBlocked(reason)),
                    |error| error.context(RecoveryBlocked(reason)),
                );
                let diagnostic = safe_error(&error, FundingStep::from_job(&current));
                let (id, operation) = (current.id.clone(), current.operation_id.clone());
                self.store
                    .call_retrying(move |s| {
                        s.record_source_operator_requirement(&id, &operation, &diagnostic)
                    })
                    .await?;
                return Err(error);
            }
            Some(RecoveryOutcome::Recovered | RecoveryOutcome::Waiting(_)) => {
                return observation_error.map_or(Ok(Observation::None), Err);
            }
            None => {}
        }
        if facts.source_pending {
            if facts.new_funding_allowed && new_funding_selected {
                let error = anyhow::anyhow!("prepared_quote_window_exhausted");
                let diagnostic = safe_error(&error, FundingStep::from_job(&current));
                let (id, operation) = (current.id.clone(), current.operation_id.clone());
                let instant = clock.now();
                if self
                    .store
                    .call_retrying(move |s| {
                        s.mark_prepared_quote_window_exhausted(
                            &id,
                            &operation,
                            instant,
                            &diagnostic,
                        )
                    })
                    .await?
                {
                    return Err(error);
                }
                let result = self.backend.lock().await.submit(&current).await;
                let id = current.id.clone();
                let operation = current.operation_id.clone();
                self.store
                    .call_retrying(move |s| s.finish_funding_if_proven(&id, &operation).map(|_| ()))
                    .await?;
                result?;
            }
            return observation_error.map_or(Ok(Observation::None), Err);
        }
        if !bootstrap_selected && !source_observed && !source_reconciled {
            return Err(super::store::bootstrap::BootstrapFundingPaused.into());
        }
        let progress = if !facts.new_funding_allowed || !new_funding_selected {
            Observation::None
        } else if !facts.accepted_quote {
            return self
                .backend
                .lock()
                .await
                .quote_prerequisite(&current)
                .await
                .map(Observation::Prerequisite);
        } else if preparation_observed {
            self.prepare_quoted(&current, clock).await?
        } else {
            Observation::None
        };
        if let Some(error) = observation_error {
            return Err(error);
        }
        Ok(progress)
    }
    // Readiness, quote refresh and read-only proposal checks precede input
    // acceptance. Accepted ownership, rather than a display phase, fences retries.
    async fn prepare_quoted(
        &self,
        job: &FundingJob,
        clock: &TickClock,
    ) -> Result<Observation<<B::Observations as FundingObservations>::QuoteRequest>> {
        let quote = self.quote(job).await?;
        let id = job.id.clone();
        let operation = job.operation_id.clone();
        let suitable = self
            .store
            .call_retrying(move |s| {
                s.require_funding_attempt(&id)?;
                s.accepted_quote_suits_current_claim(&id, &operation)
            })
            .await?;
        // Refresh assigns a new operation identity. Its first step is already
        // eligible; the obsolete completion must not accelerate or publish it.
        if !suitable || quote.deadline <= clock.now() {
            let id = job.id.clone();
            let operation = job.operation_id.clone();
            return self
                .store
                .call_retrying(move |s| s.refresh_unprepared_quote_for_operation(&id, &operation))
                .await
                .map(|()| Observation::None);
        }
        // The treasury owner commits PREPARING with selected input ownership
        // after read-only proposal checks and a current-authority recheck.
        let prepared = self.backend.lock().await.prepare(job, &quote).await;
        if let Err(error) = prepared {
            if error.is::<super::transaction::PreparationAlreadyFulfilled>() {
                return Ok(Observation::None);
            }
            return Err(error);
        }
        Ok(Observation::Prepared)
    }

    async fn quote(&self, job: &FundingJob) -> Result<Quote> {
        let id = job.id.clone();
        let operation = job.operation_id.clone();
        self.store
            .call_retrying(move |s| {
                Ok(serde_json::from_slice(
                    &s.funding_quote_for_operation(&id, &operation)?,
                )?)
            })
            .await
    }
}

#[derive(Debug)]
struct RecoveryBlocked(&'static str);
impl std::fmt::Display for RecoveryBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for RecoveryBlocked {}

/// Production adapters are assembled by the owner, never by MCP arguments.
pub struct Backend {
    pub treasury: crate::treasury::actor::TreasuryHandle,
    pub store: StoreHandle,
    pub near: super::near::NearClient,
    pub base: super::base::BaseRpc,
    pub wallets: std::collections::BTreeMap<String, super::config::WalletConfig>,
    pub funding: super::config::FundingConfig,
}
impl Backend {
    fn require_auto_funding(&self) -> Result<()> {
        ensure!(
            self.funding.auto_fund,
            super::error::FundingCondition::Disabled
        );
        Ok(())
    }
    fn configured_reserves(
        &self,
        job: &FundingJob,
    ) -> Result<(&super::config::ReservesConfig, &str)> {
        let Some(super::config::WalletConfig::ZcashRotation {
            reserves,
            max_api_payment_usdc,
            ..
        }) = self.wallets.get(&job.pool_name)
        else {
            anyhow::bail!("funding pool disabled")
        };
        Ok((reserves, max_api_payment_usdc))
    }

    #[cfg(test)]
    async fn sizing_policy(&self, job: &FundingJob) -> Result<super::config::SizingPolicy> {
        let (reserves, cap) = self.configured_reserves(job)?;
        let id = job.id.clone();
        let slot = self.store.call(move |s| s.funding_wallet_type(&id)).await?;
        reserve_sizing(reserves, cap, &slot)
    }
}

fn reserve_sizing(
    reserves: &super::config::ReservesConfig,
    cap: &str,
    slot: &str,
) -> Result<super::config::SizingPolicy> {
    match slot {
        "small" => reserves.small_policy(crate::payment::SpendPolicy::dollars(cap)?.max_atomic),
        "large" => reserves
            .large_policy()?
            .context("funding reserve slot disabled"),
        _ => anyhow::bail!("unknown funding reserve slot"),
    }
}
impl FundingBackend for Backend {
    type Observations = Observations;
    fn allocation_groups(&self) -> Vec<String> {
        if !self.funding.auto_fund {
            return Vec::new();
        }
        self.wallets
            .iter()
            .filter_map(|(name, config)| {
                matches!(config, super::config::WalletConfig::ZcashRotation { .. })
                    .then_some(name.clone())
            })
            .collect()
    }
    fn observations(&self) -> Observations {
        Observations {
            store: self.store.clone(),
            near: self.near.clone(),
            base: self.base.clone(),
        }
    }
    async fn recover(
        &mut self,
        job: &FundingJob,
    ) -> Result<Option<crate::treasury::recovery::RecoveryObservation>> {
        self.recover_with_policy(job, true).await
    }

    async fn recover_with_policy(
        &mut self,
        job: &FundingJob,
        allow_new_attempt: bool,
    ) -> Result<Option<crate::treasury::recovery::RecoveryObservation>> {
        self.treasury
            .recover_funding(
                job.id.clone(),
                allow_new_attempt
                    && self.funding.auto_fund
                    && self.wallets.contains_key(&job.pool_name),
            )
            .await
            .map(Some)
    }

    fn swap_timeout_seconds(&self) -> u64 {
        self.funding.swap_timeout_seconds
    }
    fn max_unresolved_stalled_swaps(&self) -> u32 {
        self.funding.max_unresolved_stalled_swaps
    }
    async fn quote_prerequisite(&mut self, job: &FundingJob) -> Result<QuoteRequest> {
        self.require_auto_funding()?;
        let (reserves, cap) = self.configured_reserves(job)?;
        let (reserves, cap) = (reserves.clone(), cap.to_owned());
        let id = job.id.clone();
        let operation = job.operation_id.clone();
        let (policy, terms) = self
            .store
            .call(move |s| {
                let slot = s.funding_wallet_type(&id)?;
                let policy = reserve_sizing(&reserves, &cap, &slot)?;
                let preferred = policy.draw_from_floor(policy.minimum(), &mut rand::rng());
                let terms =
                    s.select_quote_terms_for_attempt(&id, &operation, &preferred.to_string())?;
                Ok((policy, terms))
            })
            .await?;
        let target = terms.target.to_string();
        let ceiling =
            u64::try_from(terms.ceiling).context("funding output exceeds route amount range")?;
        let limits = super::near::Limits {
            max_output: ceiling,
        };
        let refund = self.treasury.refund_address(job.id.clone()).await?;
        Ok(QuoteRequest {
            job: job.clone(),
            refund,
            target,
            limits,
            sizing: policy,
            confidentiality: self.funding.confidentiality.clone(),
            slippage_bps: self.funding.slippage_bps,
            deadline_seconds: self.funding.quote_deadline_seconds,
        })
    }
    async fn prepare(&mut self, job: &FundingJob, quote: &Quote) -> Result<()> {
        self.require_auto_funding()
            .map_err(|error| error.context(super::transaction::PreparationDeferred))?;
        ensure!(
            self.wallets
                .get(&job.pool_name)
                .is_some_and(super::config::WalletConfig::managed),
            "funding pool disabled"
        );
        let id = job.id.clone();
        let operation = job.operation_id.clone();
        let supplied = serde_json::to_value(quote)?;
        let claim = self
            .store
            .call(move |s| {
                let stored: serde_json::Value =
                    serde_json::from_slice(&s.funding_quote_for_operation(&id, &operation)?)?;
                ensure!(stored == supplied, "persisted funding quote mismatch");
                ensure!(
                    s.accepted_quote_suits_current_claim(&id, &operation)?,
                    "funding quote unsuitable for current claim"
                );
                s.current_funding_claim(&id)
            })
            .await?;
        let limits = super::near::Limits {
            max_output: u64::try_from(claim.maximum_output)
                .context("funding output exceeds route amount range")?,
        };
        // Revalidate actual quote bindings; informational pricing and commissions grant no authority.
        let checked = self
            .near
            .validate_saved_quote(quote, &limits, now()?)
            .map_err(|error| {
                // Quote expiry here precedes the treasury command and input acceptance.
                if error.is::<super::near::QuoteWindowExpired>() {
                    error.context(super::transaction::PreparationDeferred)
                } else {
                    error
                }
            })?;
        ensure!(
            checked.request["recipient"] == job.recipient
                && checked.request["confidentiality"] == self.funding.confidentiality,
            "persisted funding binding mismatch"
        );
        tracing::debug_span!("funding_quote", wallet=%job.pool_name, job_id=%job.id, operation=%job.operation_id)
            .in_scope(|| super::near::log_quote(&checked, "source_preparation"));
        self.treasury
            .prepare(super::transaction::PrepareRequest {
                managed_funding: Some(super::transaction::ManagedFundingAuthority {
                    job_id: job.id.clone(),
                    auto_fund: self.funding.auto_fund,
                }),

                operation_id: job.operation_id.clone(),
                pool_id: Some(job.pool_id.clone()),

                deadline: Some(checked.deadline),
                recipient: checked.deposit.context("missing deposit")?,
                amount_zatoshis: checked.input,
            })
            .await?;
        Ok(())
    }
    async fn submit(&mut self, job: &FundingJob) -> Result<()> {
        self.require_auto_funding()?;
        let job_id = job.id.clone();
        let quote: Quote = self
            .store
            .call(move |s| Ok(serde_json::from_slice(&s.funding_quote(&job_id)?)?))
            .await?;
        ensure!(
            quote.request["confidentiality"] == self.funding.confidentiality,
            "funding mode changed; explicit recovery required"
        );
        tracing::debug_span!("funding_quote", wallet=%job.pool_name, job_id=%job.id, operation=%job.operation_id)
            .in_scope(|| super::near::log_quote(&quote, "source_submission_requested"));
        self.treasury
            .submit(job.operation_id.clone(), false)
            .await?;
        Ok(())
    }
    async fn reconcile(&mut self, job: &FundingJob) -> Result<bool> {
        let id = job.operation_id.clone();
        if self
            .store
            .call(move |s| {
                Ok(!s.operation_pending(&id)?
                    && s.source_observation(&id)?
                        .is_some_and(|(state, _)| state == "CONFIRMED"))
            })
            .await?
        {
            return Ok(true);
        }
        Ok(matches!(
            self.treasury.reconcile(job.operation_id.clone()).await?,
            super::transaction::TransactionPresence::Confirmed { .. }
        ))
    }
}

/// Immutable unsigned input captured after the treasury-owned refund-address
/// prerequisite. It is not a funding permit and cannot authorize preparation.
#[derive(Clone)]
pub struct QuoteRequest {
    job: FundingJob,
    refund: String,
    target: String,
    limits: super::near::Limits,
    sizing: super::config::SizingPolicy,
    confidentiality: String,
    slippage_bps: u32,
    deadline_seconds: u64,
}

#[derive(Clone)]
pub struct Observations {
    store: StoreHandle,
    near: super::near::NearClient,
    base: super::base::BaseRpc,
}
impl Observations {
    const MAX_PREVIEW_REDRAWS: usize = 8;

    async fn quote_with_clock(
        &self,
        request: QuoteRequest,
        clock: impl Fn() -> Result<u64> + Send,
    ) -> Result<Quote> {
        let (job, operation) = (request.job.id.clone(), request.job.operation_id.clone());
        // The Store admits the queued quote against the current operation and
        // funding selection before any network read. Later policy changes gate
        // preparation and first disclosure separately.
        self.store
            .call(move |s| {
                s.require_funding_attempt(&job)?;
                let facts = s.funding_facts(&job, &operation)?;
                ensure!(
                    facts.new_funding_allowed
                        && !facts.accepted_quote
                        && !facts.archived
                        && facts.source_submission.is_none(),
                    "funding quote boundary changed"
                );
                Ok(())
            })
            .await?;
        let assets = self
            .near
            .assets(&request.job.recipient)
            .await
            .context(NearStage("asset catalog"))?;
        let instant = clock()?;
        let deadline = instant
            .checked_add(request.deadline_seconds)
            .context("deadline overflow")?;
        let mut chosen = request
            .target
            .parse::<u64>()
            .context("invalid selected funding target")?;
        let mut ceiling_fallback = false;
        let mut redraws = 0usize;
        let preview = loop {
            let attempt_now = clock()?;
            ensure!(deadline > attempt_now, super::near::QuoteWindowExpired);
            let quote_request = self.near.request(
                &assets,
                &request.job.recipient,
                &request.refund,
                &chosen.to_string(),
                &request.confidentiality,
                0,
                deadline,
                true,
            )?;
            let result = self
                .near
                .sizing_preview(quote_request, &request.limits, attempt_now)
                .await;
            if ceiling_fallback {
                tracing::debug!(
                    wallet = %request.job.pool_name,
                    job_id = %request.job.id,
                    operation = %request.job.operation_id,
                    category = "automatic_small_reserve_ceiling",
                    fallback_atomic = chosen,
                    http_status = 400,
                    ceiling_preview_accepted = result.is_ok(),
                    "1Click rejected automatic small reserve sizing with HTTP 400; funding retried at the reserve ceiling"
                );
            }
            match result {
                Ok(preview) => {
                    if ceiling_fallback {
                        let id = request.job.id.clone();
                        let operation = request.job.operation_id.clone();
                        let ceiling = chosen.to_string();
                        self.store
                            .call(move |s| {
                                s.reselect_quote_terms(&id, &operation, &ceiling, &ceiling)
                            })
                            .await?;
                    }
                    break preview;
                }
                Err(error) => {
                    (chosen, ceiling_fallback) = self
                        .redraw_preview(&request, chosen, error, &mut redraws)
                        .await?
                }
            }
        };
        self.near
            .executable_quote(&preview, &request.limits, clock()?, request.slippage_bps)
            .await
            .context(NearStage("quote"))
    }

    async fn redraw_preview(
        &self,
        request: &QuoteRequest,
        chosen: u64,
        error: anyhow::Error,
        redraws: &mut usize,
    ) -> Result<(u64, bool)> {
        use super::near::{BridgeMinimum, HttpStatus};
        let automatic = matches!(
            request.sizing,
            super::config::SizingPolicy::AutoSmall { .. }
        );
        let maximum = request.limits.max_output;
        let (floor, next) = match error.downcast_ref::<BridgeMinimum>() {
            Some(BridgeMinimum(minimum)) => {
                ensure!(*minimum > chosen, "near_bridge_minimum_not_increasing");
                ensure!(
                    *minimum <= maximum,
                    super::error::FundingCondition::AmountLimit
                );
                ensure!(
                    *redraws < Self::MAX_PREVIEW_REDRAWS,
                    "near_preview_redraw_limit_exceeded"
                );
                *redraws += 1;
                let floor = request.sizing.minimum().max(*minimum);
                (
                    floor,
                    request.sizing.draw_from_floor(floor, &mut rand::rng()),
                )
            }
            None if automatic
                && chosen < maximum
                && error
                    .downcast_ref::<HttpStatus>()
                    .is_some_and(|status| status.0 == 400) =>
            {
                ensure!(
                    *redraws < Self::MAX_PREVIEW_REDRAWS,
                    "near_preview_redraw_limit_exceeded"
                );
                *redraws += 1;
                return Ok((maximum, true));
            }
            None => return Err(error.context(NearStage("quote"))),
        };
        let id = request.job.id.clone();
        let operation = request.job.operation_id.clone();
        let terms = self
            .store
            .call(move |s| {
                s.reselect_quote_terms(&id, &operation, &floor.to_string(), &next.to_string())
            })
            .await?;
        let target =
            u64::try_from(terms.target).context("funding output exceeds route amount range")?;
        let initial_upper = request.sizing.range_for_floor(request.sizing.minimum()).1;
        if floor > initial_upper {
            let (range_min, range_max) = request.sizing.range_for_floor(floor);
            let minimum_usdc = format_usdc_atomic(floor);
            let range_min_usdc = format_usdc_atomic(range_min);
            let range_max_usdc = format_usdc_atomic(range_max);
            if range_min == range_max {
                tracing::info!(
                    wallet = %request.job.pool_name,
                    minimum_usdc = %minimum_usdc,
                    range_min_usdc = %range_min_usdc,
                    range_max_usdc = %range_max_usdc,
                    "Using a ${range_min_usdc} swap target to meet NEAR's ${minimum_usdc} bridge minimum"
                );
            } else {
                tracing::info!(
                    wallet = %request.job.pool_name,
                    minimum_usdc = %minimum_usdc,
                    range_min_usdc = %range_min_usdc,
                    range_max_usdc = %range_max_usdc,
                    "Using a ${range_min_usdc}-${range_max_usdc} swap target range to meet NEAR's ${minimum_usdc} bridge minimum"
                );
            }
        }
        tracing::debug!(
            wallet = %request.job.pool_name,
            job_id = %request.job.id,
            operation = %request.job.operation_id,
            previous_atomic = chosen,
            minimum_atomic = floor,
            "NEAR bridge minimum raised the operation's sizing floor; a fresh sizing choice was persisted"
        );
        Ok((target, false))
    }
}

fn format_usdc_atomic(amount: u64) -> String {
    let whole = amount / 1_000_000;
    let frac = format!("{:06}", amount % 1_000_000);
    let trimmed = frac.trim_end_matches('0');
    let decimals = if trimmed.len() < 2 {
        &frac[..2]
    } else {
        trimmed
    };
    format!("{whole}.{decimals}")
}

impl FundingObservations for Observations {
    type QuoteRequest = QuoteRequest;
    async fn quote(&self, request: QuoteRequest) -> Result<Quote> {
        self.quote_with_clock(request, now).await
    }
    async fn status(&self, quote: Quote) -> Result<SwapStatus> {
        self.near.status(&quote).await
    }
    async fn status_observation(&self, quote: Quote) -> Result<super::near::StatusObservation> {
        self.near.status_observation(&quote).await
    }
    async fn credit(&self, job: FundingJob) -> Result<()> {
        self.credit_observation(job).await.result
    }
    async fn credit_observation(&self, job: FundingJob) -> CreditObservation {
        let observation = self
            .store
            .observe_balance_scheduled(job.pool_id, job.wallet_id, self.base.clone())
            .await;
        funding_credit_observation(observation)
    }
    async fn credit_observation_until(
        &self,
        job: FundingJob,
        _preparing: bool,
        stop: CancellationToken,
    ) -> Option<CreditObservation> {
        self.store
            .observe_managed_balance(job.pool_id, job.wallet_id, self.base.clone(), &stop)
            .await
            .map(funding_credit_observation)
    }
}

fn funding_credit_observation(
    observation: super::store::observation::BalanceObservation,
) -> CreditObservation {
    // Shared acquisition publishes once. Republishing its cached scalar could
    // undo a subsequent authorization's journal debit.
    CreditObservation {
        next_due: observation.next_due,
        result: observation
            .result
            .map_err(|error| {
                if error.is::<super::store::observation::BalanceStoreUnavailable>() {
                    error.context(super::base::VerificationStage("funding credit persistence"))
                } else {
                    error
                }
            })
            .map(|_| ()),
    }
}

#[derive(Debug)]
struct NearStage(&'static str);
impl std::fmt::Display for NearStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NEAR {}", self.0)
    }
}
impl std::error::Error for NearStage {}

fn near_diagnostic(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        let text = cause.to_string();
        if let Some(code) = text.strip_prefix("near_http_")
            && code.len() == 3
            && code.bytes().all(|b| b.is_ascii_digit())
            && let Ok(code @ 100..=599) = code.parse::<u16>()
        {
            return format!("HTTP {code}");
        }
        let category = match text.as_str() {
            "near_unavailable: timeout" => "request timeout",
            "near_unavailable: connect" => "connection failure",
            "near_unavailable: transport" => "request transport failure",
            "near_response_failed: timeout" => "response body timeout",
            "near_response_failed: body transport" => "response body transport failure",
            "invalid NEAR JSON" => "invalid JSON response",
            "near_bridge_minimum_not_increasing" => "invalid bridge minimum",
            _ if text.starts_with("near_bridge_minimum_atomic:") => "bridge minimum below offer",
            "required asset missing or ambiguous" => "required asset missing or ambiguous",
            "invalid token catalog" => "invalid asset catalog",
            "quote output mismatch" => "output target mismatch",
            "missing deposit" => "missing deposit address",
            _ if text.starts_with("near_response_too_large:") => {
                "response rejected: fixed 2000000-byte limit exceeded"
            }
            _ if text.starts_with("quote binding mismatch:") => "quote binding mismatch",
            _ => continue,
        };
        return category.into();
    }
    "validation or internal error; response not accepted".into()
}

// Recognize only explicit local wait conditions, never an entire funding phase:
// sync, RPC, validation and storage failures must remain warnings.
fn funding_condition(error: &anyhow::Error) -> Option<super::error::FundingCondition> {
    use super::error::{AdmissionError, FundingCondition as Condition};
    if let Some(condition) = error.downcast_ref::<Condition>() {
        return Some(*condition);
    }
    if matches!(
        error.downcast_ref::<AdmissionError>(),
        Some(AdmissionError::FundingRestricted | AdmissionError::FundingPermitDenied)
    ) {
        return Some(Condition::QualificationDenied);
    }
    if matches!(
        error.downcast_ref::<super::near::HttpStatus>(),
        Some(super::near::HttpStatus(401 | 403))
    ) {
        return Some(Condition::AuthenticationRequired);
    }
    if error.downcast_ref::<super::base::evidence::EvidenceFailure>()
        == Some(&super::base::evidence::EvidenceFailure::MalformedSupport)
    {
        return Some(Condition::EvidenceInvalid);
    }
    None
}

/// Only an assessed capital shortfall can obstruct bootstrap. SDK selection can
/// also reject funds before a scan completes or while owned funds are pending.
fn startup_funding_condition(error: &anyhow::Error) -> Option<super::error::FundingCondition> {
    use super::error::{FundingCondition, TreasuryFunds};
    if matches!(
        error.downcast_ref::<super::store::preparation::InputFenceError>(),
        Some(super::store::preparation::InputFenceError::UnreadableManifest)
    ) {
        return Some(FundingCondition::SourceFence(
            error
                .downcast_ref::<super::error::SourceFenceOwner>()
                .map(|owner| owner.0),
        ));
    }
    match funding_condition(error)? {
        FundingCondition::InsufficientFunds => match TreasuryFunds::from_error(error) {
            TreasuryFunds::Shortfall => Some(FundingCondition::InsufficientFunds),
            TreasuryFunds::Waiting => Some(FundingCondition::Confirming),
            TreasuryFunds::Unavailable => None,
        },
        condition => Some(condition),
    }
}

fn waiting_reason(error: &anyhow::Error) -> Option<&'static str> {
    if error.downcast_ref::<super::transaction::RecoveryEvidenceError>()
        == Some(&super::transaction::RecoveryEvidenceError::ConfirmationPending)
    {
        return Some("zcash_confirmations_pending");
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FundingStep {
    Quote,
    Prepare,
    Submit,
    Reconcile,
    Status,
    Credit,
}

impl FundingStep {
    pub(super) fn from_job(job: &FundingJob) -> Self {
        match job.source_status.as_deref() {
            Some("PREPARING" | "PREPARED") => Self::Submit,
            Some("BROADCAST_REQUESTED" | "BROADCAST" | "UNKNOWN") => Self::Reconcile,
            Some("CONFIRMED" | "EXPIRED") => Self::Status,
            _ if job.quoted => Self::Prepare,
            _ => Self::Quote,
        }
    }
}

/// Only fixed categories reach status. Never copy upstream bodies, URLs, keys,
/// quote addresses or arbitrary error prose into the public journal.
fn safe_error(error: &anyhow::Error, step: FundingStep) -> String {
    if error.downcast_ref::<super::base::evidence::EvidenceFailure>()
        == Some(&super::base::evidence::EvidenceFailure::MalformedSupport)
    {
        return "funding_integrity_conflict; malformed_durable_evidence_support; inspect this wallet's readiness evidence; original work remains owned".into();
    }
    if let Some(blocked) = error.downcast_ref::<RecoveryBlocked>() {
        let mut diagnostic = format!("funding_recovery_requires_operator; {}", blocked.0);
        if let Some(detail) = crate::treasury::diagnostics::sync_detail(error) {
            diagnostic.push_str(&format!("; treasury: {detail}"));
        }
        return diagnostic;
    }

    if error
        .downcast_ref::<super::base::VerificationStage>()
        .is_some_and(|stage| stage.0 == "funding credit persistence")
    {
        let reason = error.chain().find_map(|cause| match cause.to_string().as_str() {
            "insufficient confirmed credit" => Some("no positive confirmed credit yet; waiting for independent Base credit"),
            "credit verification requires an allocated candidate" => Some("candidate role changed during verification; inspect wallet status for concurrent completion"),
            _ => None,
        }).unwrap_or("local credit state could not be committed; inspect wallet status and local storage");
        return format!(
            "base_credit_unverified; funding credit persistence: {reason}; retaining reservations"
        );
    }
    if error.is::<super::base::RpcFailure>() || error.is::<super::base::VerificationStage>() {
        return format!(
            "base_credit_unverified; {}; check configured Base RPC access and rate limits; retaining reservations",
            super::base::safe_diagnostic(error)
        );
    }
    let category = safe_error_category(error, step);
    if let Some(stage) = error.downcast_ref::<NearStage>() {
        return format!("{category}; NEAR {}: {}", stage.0, near_diagnostic(error));
    }
    if let Some(detail) = crate::treasury::diagnostics::sync_detail(error) {
        return format!("{category}; treasury: {detail}");
    }
    category.into()
}
fn safe_error_category(error: &anyhow::Error, step: FundingStep) -> &'static str {
    if error
        .chain()
        .any(|cause| cause.to_string() == "funding_disabled")
    {
        return "funding_disabled; new funding is paused by current configuration; original work remains owned";
    }
    if error.downcast_ref::<super::error::AdmissionError>()
        == Some(&super::error::AdmissionError::FundingRestricted)
    {
        return "qualification_funding_denied; new funding limit is zero; preparation paused before calculation; existing active-wallet calls remain available";
    }
    if error.downcast_ref::<super::error::AdmissionError>()
        == Some(&super::error::AdmissionError::FundingPermitDenied)
    {
        return "qualification_funding_denied; funding permit missing, exhausted, changed, or unavailable; inspect qualification registry; existing active-wallet calls remain available";
    }
    if error.downcast_ref::<super::error::FundingCondition>()
        == Some(&super::error::FundingCondition::InsufficientFunds)
    {
        use super::error::TreasuryFunds;
        return match TreasuryFunds::from_error(error) {
            TreasuryFunds::Waiting => {
                "treasury_insufficient_spendable_funds; existing ZEC is not yet spendable; pending funds may still be insufficient; inspect saved balances and outgoing transactions with wallet status --config FILE; synchronization and funding retry automatically"
            }
            TreasuryFunds::Shortfall => {
                "treasury_insufficient_spendable_funds; observed ZEC is insufficient for the next deposit and fee; add ZEC to the shielded receive address shown by wallet status --config FILE and allow confirmations; while serve is running, synchronization and funding retry automatically"
            }
            TreasuryFunds::Unavailable => {
                "treasury_insufficient_spendable_funds; treasury funds could not be assessed from a completed current-owner scan; inspect wallet status --config FILE for saved balances and sync progress; synchronization and funding retry automatically"
            }
        };
    }
    if error.is::<super::transaction::PreparationDeferred>() {
        return "treasury_preparation_deferred; transaction preparation could not proceed; existing work retained and checks will retry";
    }
    for cause in error.chain() {
        match cause.to_string().as_str() {
            "funding_amount_limit_exceeded" => {
                return "funding_amount_limit_exceeded; bridge minimum exceeds the configured maximum funding amount; raise max_funding_amount_usdc or change the configured range; no funds submitted; the saved draw is retried with backoff until configuration or external conditions change";
            }
            "near_http_401" | "near_http_403" => {
                return "near_authentication_required; check selected mode and configured credentials";
            }
            "near_bridge_minimum_not_increasing" => {
                return "near_bridge_minimum_not_increasing; provider floor did not rise; no funds submitted";
            }
            _ if cause.to_string().starts_with("near_bridge_minimum_atomic:") => {
                return "near_quote_minimum_atomic; executable EXACT_INPUT offer is below the provider's ZEC minimum; no redraw or funds submitted; review the route minimum";
            }
            "near_http_429" => return "near_rate_limited; backing off",
            "prepared_quote_window_exhausted" => {
                return "prepared_quote_window_exhausted; the returned swap quote deadline expired; no submission attempted; signed bytes retained; automatic recovery will wait for transaction expiry before retrying funding; wallet recover can inspect recovery";
            }
            "quote_refresh_exhausted" => {
                return "quote_refresh_exhausted; automatic recovery can retry after safe source closure; use wallet recover for an assessment";
            }
            "source_reconciliation_failed" => {
                return "source_reconciliation_failed; retain reservation and inspect wallet status";
            }
            "base_credit_unverified" => {
                return "base_credit_unverified; waiting for independent confirmed Base credit";
            }
            _ => {}
        }
    }
    match step {
        FundingStep::Quote => "funding_quote_failed; check route, cost caps and NEAR availability",
        FundingStep::Prepare => {
            "funding_prepare_waiting; check treasury sync, funding limits and operation status"
        }
        FundingStep::Submit => {
            "funding_submission_unresolved; inspect operation; never issue a replacement deposit"
        }
        FundingStep::Reconcile => {
            "source_reconciliation_failed; automatic reconciliation will retry the existing operation"
        }
        FundingStep::Status | FundingStep::Credit => {
            "funding_status_unavailable; continuing bounded reconciliation of the existing swap"
        }
    }
}

#[cfg(test)]
#[path = "../../tests/support/funding_backend.rs"]
mod tests;

#[cfg(test)]
#[path = "funding/credit_tests.rs"]
mod credit_tests;

#[cfg(test)]
#[path = "funding/redraw_tests.rs"]
mod redraw_tests;

#[cfg(test)]
#[path = "funding/owner_diagnostic_tests.rs"]
mod owner_diagnostic_tests;
