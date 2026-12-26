//! Ordered paid read relays; static cache/readiness ownership stays with discovery.
#[cfg(test)]
use axum::serve::Listener as _;
mod adapters;
pub(crate) mod api;
pub(crate) mod document;
mod policy;
mod sequence;
use crate::{
    catalog::{Config, RoutedRequest},
    payment::PaidClient,
};
use anyhow::{Context, Result, ensure};
pub use policy::Policy;
pub(crate) use sequence::SearchRelay;
pub use sequence::qualification_bootstrap;
/// Trusted acquisition purpose, never selected by agent arguments or target URLs.
#[derive(Clone, Copy, Default)]
pub(crate) enum Purpose {
    SourceDiscovery,
    #[default]
    ApiRequests,
    ProviderMetadata,
}
use std::{collections::BTreeMap, path::Path, sync::Arc, time::Instant};
/// The stable logical profile, never a current rotating address or listener order.
pub(crate) fn resolve_wallets(
    policy: &Policy,
    config: &crate::deployment::MetaConfig,
    resolution: &crate::rotation::assignment::Resolution,
    selected: impl IntoIterator<Item = String>,
) -> Result<BTreeMap<String, String>> {
    use sha2::{Digest, Sha256};
    if !policy.has_method("GET") {
        return Ok(BTreeMap::new());
    }
    let mut result = BTreeMap::new();
    for source in selected {
        if config.sources[&source].send_tools.is_some()
            && !resolution
                .bindings
                .values()
                .any(|bindings| bindings.contains_key(&source))
        {
            continue;
        }
        if !policy.sources.is_empty() && !policy.sources.contains(&source) {
            continue;
        }
        let wallet = if !crate::qualification::active()
            && !crate::deployment::catalog_evidence::collecting()
            && let Some(bootstrap) = &resolution.bootstrap
        {
            bootstrap.bootstrap_group.clone()
        } else if let Some(wallet) = &policy.wallet {
            wallet.clone()
        } else {
            let mut candidates = std::collections::BTreeSet::new();
            if let Some(wallet) = &config.sources[&source].wallet {
                candidates.insert(wallet.clone());
            }
            for bindings in resolution.bindings.values() {
                if let Some(binding) = bindings.get(&source) {
                    candidates.insert(binding.wallet.clone());
                }
            }
            candidates.into_iter().max_by_key(|wallet| {
                // Length-delimited JSON prevents ambiguous source/profile concatenation.
                (Sha256::digest(serde_json::to_vec(&("discovery-wallet-v1", &source, wallet)).expect("serializable identifiers")).to_vec(), wallet.clone())
            }).with_context(|| format!("source {source}: discovery relay needs an assigned wallet; set sources.{source}.wallet or relay_fallback.wallet"))?
        };
        result.insert(source, wallet);
    }
    Ok(result)
}
pub(crate) type Relays = BTreeMap<String, Arc<Relay>>;
pub(crate) async fn build(
    policy: &Policy,
    path: &Path,
    bindings: &BTreeMap<String, String>,
    clients: &BTreeMap<String, PaidClient>,
) -> Result<Relays> {
    let state = Arc::default();
    let mut wallets = BTreeMap::new();
    let mut relays = BTreeMap::new();
    for (source, wallet) in bindings {
        if let std::collections::btree_map::Entry::Vacant(entry) = wallets.entry(wallet.clone()) {
            let mut scoped = policy.clone();
            scoped.wallet = Some(wallet.clone());
            let relay =
                Relay::new_scoped(&scoped, path, clients[wallet].clone(), Arc::clone(&state))
                    .await?;
            entry.insert(relay);
        }
        relays.insert(source.clone(), wallets[wallet].clone());
    }
    Ok(relays)
}

/// Typed relay-specific failure causes shared across adapters, sequence
/// traversal, and presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayReason {
    HttpStatus,
    PartialResponse,
    IncompleteDelivery,
    ResponseRejected,
    RelayHeaderCapacity,
    InvalidRelayEnvelope,
    CatalogComplexity,
    CatalogParse,
    OriginRequest,
    TargetPaymentRequired,
    UnsolicitedNotModified,
    UnsupportedResponse,
    NoRepresentableRelay,
}

impl RelayReason {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::HttpStatus => "http_status",
            Self::PartialResponse => "partial_response",
            Self::IncompleteDelivery => "incomplete_delivery",
            Self::ResponseRejected => "response_rejected",
            Self::RelayHeaderCapacity => "relay_header_capacity",
            Self::InvalidRelayEnvelope => "invalid_relay_envelope",
            Self::CatalogComplexity => "catalog_complexity",
            Self::CatalogParse => "catalog_parse",
            Self::OriginRequest => "origin_request",
            Self::TargetPaymentRequired => "target_payment_required",
            Self::UnsolicitedNotModified => "unsolicited_not_modified",
            Self::UnsupportedResponse => "unsupported_response",
            Self::NoRepresentableRelay => "no_representable_relay",
        }
    }

    pub(crate) fn explanation(self) -> &'static str {
        match self {
            Self::HttpStatus => "The server returned an unsuccessful HTTP status",
            Self::PartialResponse | Self::IncompleteDelivery => {
                "The server did not deliver a complete response"
            }
            Self::ResponseRejected => {
                "The returned content did not meet the required response contract"
            }
            Self::RelayHeaderCapacity => "The relay response exceeded HTTP header map capacity",
            Self::InvalidRelayEnvelope => "The response did not match the configured relay format",
            Self::CatalogComplexity => {
                "The relay catalog exceeds structural safety bounds: depth 64, 500000 nodes or 67108864 traversal/copy bytes"
            }
            Self::CatalogParse => "The relay returned content that cannot be used as catalog JSON",
            Self::OriginRequest => {
                "The relay could not retrieve the requested content from its source"
            }
            Self::TargetPaymentRequired => {
                "The target service requires a payment that this relay cannot perform"
            }
            Self::UnsolicitedNotModified => {
                "The server returned HTTP 304 when a complete response was required"
            }
            Self::UnsupportedResponse => "The relay cannot preserve the required response format",
            Self::NoRepresentableRelay => "No configured relay can represent this request",
        }
    }
}

/// Deliberately has no source: upstream errors can contain credentials or prose.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RelayFailure {
    cause: Cause,
    status: Option<u16>,
}
impl RelayFailure {
    pub(crate) fn from_reason(reason: RelayReason, status: Option<u16>) -> Self {
        Self {
            cause: Cause::Relay(reason),
            status,
        }
    }

    pub(crate) fn http_status(status: u16) -> Self {
        Self {
            cause: Cause::Http,
            status: Some(status),
        }
    }

    pub(crate) fn rejected_response() -> Self {
        Self::from_reason(RelayReason::ResponseRejected, None)
    }

    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        Self::for_exchange(crate::payment::error::ExchangeError::capture(error))
    }
    pub(crate) fn for_exchange(exchange: ExchangeError) -> Self {
        Self {
            cause: exchange.cause,
            status: exchange.status,
        }
    }
    pub(crate) fn cause(&self) -> Cause {
        self.cause
    }
    pub(crate) fn kind(&self) -> &'static str {
        self.cause.code()
    }
    /// Recognize only existing redacted causes, without classifying arbitrary prose.
    pub(crate) fn retained(error: &anyhow::Error) -> Option<Self> {
        error
            .downcast_ref::<TargetFailure>()
            .map(|failure| Self {
                cause: failure.exchange.cause,
                status: failure.exchange.status.or_else(|| {
                    failure
                        .exchange
                        .response?
                        .provider
                        .map(|status| status.as_u16())
                }),
            })
            .or_else(|| {
                let exchange = ExchangeError::find(error)?;
                matches!(exchange.cause, Cause::Relay(_)).then_some(Self {
                    cause: exchange.cause,
                    status: exchange.status,
                })
            })
            .or_else(|| error.downcast_ref::<Self>().copied())
    }
    pub(crate) fn status(&self) -> Option<u16> {
        self.status
    }
    pub(crate) fn explanation(&self) -> &'static str {
        self.cause.explanation()
    }
}
impl std::fmt::Display for RelayFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "discovery relay request failed: reason={}", self.kind())?;
        if let Some(status) = self.status {
            write!(f, " http_status={status}")?;
        }
        Ok(())
    }
}
impl std::error::Error for RelayFailure {}

#[derive(Default)]
pub(crate) struct State {
    #[cfg(test)]
    dependency_wait: Option<Arc<tokio::sync::Notify>>,
    changes: Arc<tokio::sync::Notify>,
    providers: BTreeMap<String, Arc<tokio::sync::Mutex<()>>>,
    outcomes: BTreeMap<(String, String), std::result::Result<Arc<Response>, TargetFailure>>,
}
use crate::payment::error::{Attribution, Cause, ExchangeError, Phase};

/// The relay position belongs to this traversal. Only exchange facts cross aliases.
#[derive(Clone, Copy, Debug)]
struct TargetFailure {
    exchange: ExchangeError,
    relay: Option<(adapters::Format, usize)>,
    location: &'static str,
}

pub(crate) fn retained_exchange(error: &anyhow::Error) -> Option<ExchangeError> {
    error
        .downcast_ref::<TargetFailure>()
        .map(|f| f.exchange)
        .or_else(|| {
            error
                .downcast_ref::<document::SharedFailure>()
                .map(|f| f.exchange)
        })
        .or_else(|| {
            error.chain().find_map(|cause| {
                cause
                    .downcast_ref::<TargetFailure>()
                    .map(|f| f.exchange)
                    .or_else(|| {
                        cause
                            .downcast_ref::<document::SharedFailure>()
                            .map(|f| f.exchange)
                    })
            })
        })
}
impl TargetFailure {
    fn new(reason: RelayReason, status: Option<u16>, advance: bool) -> Self {
        Self::from_cause(Cause::Relay(reason), status, advance)
    }

    fn from_cause(cause: Cause, status: Option<u16>, advance: bool) -> Self {
        Self::from_exchange(ExchangeError {
            attribution: Attribution::RelayService,
            phase: Phase::Unsigned,
            cause,
            non_read: None,
            response: None,
            status,
            advance,
            retry_after: None,
            private_handoff: false,
            may_have_charged: false,
            definitive: true,
        })
    }
    fn from_exchange(exchange: ExchangeError) -> Self {
        Self {
            exchange,
            relay: None,
            location: "relay selection",
        }
    }

    fn submitted(mut self, phase: Phase, possible: bool, definitive: bool) -> Self {
        self.exchange.definitive = definitive;
        self.exchange.may_have_charged = possible;
        self.exchange.phase = phase;
        self
    }

    fn at_relay(mut self, entry: &sequence::Entry, location: &'static str) -> Self {
        self.relay = Some((entry.format, entry.position + 1));
        self.location = location;
        self
    }
    fn diagnostic(mut self, possible: bool) -> anyhow::Error {
        self.exchange.may_have_charged |= possible;
        match self.exchange.cause {
            Cause::Limit(limit) => anyhow::Error::new(limit).context(self),
            _ => self.into(),
        }
    }
    fn error(self, possible: bool) -> anyhow::Error {
        ExchangeError::api(self.diagnostic(possible), false, false)
    }
}
impl std::fmt::Display for TargetFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "relay target failed: {}", self.exchange.cause.code())?;
        if let Some(status) = self.exchange.status {
            write!(f, "; HTTP {status}")?;
        }
        Ok(())
    }
}
impl std::error::Error for TargetFailure {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryDisposition {
    DependencyWait,
    Terminal,
}
impl RetryDisposition {
    pub fn from_error(error: &anyhow::Error) -> Self {
        error
            .downcast_ref::<Self>()
            .copied()
            .unwrap_or(Self::Terminal)
    }
}
impl std::fmt::Display for RetryDisposition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::DependencyWait => {
                "discovery relay payment identity unavailable; waiting for capacity"
            }
            Self::Terminal => "discovery relay retry unavailable",
        })
    }
}
impl std::error::Error for RetryDisposition {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CatalogDependency {
    pub(crate) operator_required: bool,
    pub(crate) waiting_for_relay_funds: bool,
    pub(crate) relay_funding_blocked_reason: Option<&'static str>,
    pub(crate) relay_wallet: Option<String>,
}
impl CatalogDependency {
    pub(crate) fn is_relay_blocked(&self) -> bool {
        self.operator_required || self.relay_funding_blocked_reason.is_some()
    }

    pub(crate) fn block_category_and_reason(&self) -> Option<(&'static str, &'static str)> {
        if self.relay_funding_blocked_reason == Some("treasury_insufficient_spendable_funds") {
            Some((
                "relay_wallet_insufficient_zec",
                "treasury_insufficient_spendable_funds",
            ))
        } else if self.is_relay_blocked() {
            Some((
                "relay_wallet_unavailable",
                self.relay_funding_blocked_reason
                    .unwrap_or("relay_wallet_unavailable"),
            ))
        } else {
            None
        }
    }

    pub(crate) fn warn_wallet_block(&self) {
        let Some((category, reason)) = self.block_category_and_reason() else {
            return;
        };
        if category == "relay_wallet_insufficient_zec" {
            tracing::warn!(
                category,
                relay_wallet = self.relay_wallet.as_deref(),
                reason,
                "Paid discovery relay wallet has no funded USDC wallets and treasury ZEC is insufficient to fund it; add ZEC to the address shown by 'wallet status --config FILE'"
            );
        } else if self.operator_required {
            tracing::warn!(
                category,
                relay_wallet = self.relay_wallet.as_deref(),
                reason,
                "The catalog needs a relay wallet that cannot be created while managed funding is unavailable; enable managed funding or configure an available relay wallet"
            );
        } else {
            let message = match reason {
                "funding_disabled" => {
                    "Paid discovery relay wallet has no funded USDC wallets and automatic funding is disabled or unavailable; run 'wallet bootstrap --config FILE' or fund the relay wallet and restart"
                }
                "treasury_funding_stopped" => {
                    "Paid discovery relay wallet has no funded USDC wallets and the funding worker stopped; restart the deployment to resume funding"
                }
                "funding_group_disabled" => {
                    "Paid discovery relay wallet group is disabled in configuration; enable the wallet group or configure an available relay wallet and restart"
                }
                "qualification_funding_denied" => {
                    "Paid discovery relay wallet has no funded USDC wallets and automatic funding is denied under current qualification settings; fund the relay wallet or inspect 'wallet status --config FILE'"
                }
                "relay_signer_damaged" => {
                    "Paid discovery relay has no usable signer or replacement funding path; inspect 'wallet status --config FILE' and configure an available relay wallet"
                }
                "relay_payers_exhausted" => {
                    "Paid discovery relay has no available payer or replacement funding path; inspect 'wallet status --config FILE' and fund the relay wallet"
                }
                "funding_policy_requires_review" => {
                    "Paid discovery relay wallet has no funded USDC wallets and automatic funding is blocked by configured funding limits or provider authentication; inspect 'wallet status --config FILE'"
                }
                "funding_outcome_requires_review"
                | "funding_evidence_requires_review"
                | "funding_data_requires_review" => {
                    "Paid discovery relay wallet has no funded USDC wallets and an earlier funding attempt requires operator review; inspect 'wallet status --config FILE'"
                }
                _ => {
                    "Paid discovery relay wallet has no funded USDC wallets and automatic funding is currently blocked; inspect 'wallet status --config FILE' to resolve it"
                }
            };
            tracing::warn!(
                category,
                relay_wallet = self.relay_wallet.as_deref(),
                reason,
                "{message}"
            );
        }
    }
}

pub(crate) struct CatalogReadiness {
    pub(crate) status: Option<tokio::sync::watch::Sender<CatalogDependency>>,
    pub(crate) phase: Option<crate::catalog::CatalogPhase>,
    pub(crate) can_allocate: bool,
    pub(crate) funding_stopped: Option<tokio_util::sync::CancellationToken>,
    /// When false, the caller consumes `status` and owns deduplicated WARN logging.
    pub(crate) log_blocks: bool,
}
impl Default for CatalogReadiness {
    fn default() -> Self {
        Self {
            status: None,
            phase: None,
            can_allocate: false,
            funding_stopped: None,
            log_blocks: true,
        }
    }
}

#[derive(Clone)]
pub struct Relay {
    client: PaidClient,
    sequence: SearchRelay,
    pub key: String,
    wallet_name: Option<String>,
    sources: Vec<String>,
    state: Arc<tokio::sync::Mutex<State>>,
}
impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DiscoveryRelay")
    }
}
#[derive(Clone)]
pub struct Response {
    pub status: u16,
    pub(crate) provider_status: Option<reqwest::StatusCode>,
    pub headers: reqwest::header::HeaderMap,
    pub body: Vec<u8>,
    pub final_url: reqwest::Url,
    pub delay: std::time::Duration,
    received: Instant,
    pub cache_key: String,
    pub via: String,
    pub payment_may_have_occurred: bool,
}
impl Response {
    pub fn catalog_cache_age(&self) -> std::time::Duration {
        self.received.elapsed()
    }
    pub fn cache_delay(&self) -> std::time::Duration {
        self.delay.saturating_add(self.received.elapsed())
    }
}
impl Relay {
    async fn capacity_after_wait(
        &self,
        wait: &anyhow::Error,
    ) -> Result<Vec<Arc<tokio::sync::Notify>>> {
        document::with_payment_context(
            crate::payment::may_have_charged(wait),
            self.client.relay_authority().discovery_changes().await,
        )
    }

    pub async fn new(policy: &Policy, path: &Path, client: PaidClient) -> Result<Arc<Self>> {
        Self::new_scoped(policy, path, client, Arc::default()).await
    }
    async fn new_scoped(
        policy: &Policy,
        path: &Path,
        client: PaidClient,
        state: Arc<tokio::sync::Mutex<State>>,
    ) -> Result<Arc<Self>> {
        let sequence = SearchRelay::load(policy, path).await?;
        Ok(Arc::new(Self {
            client: client.without_bootstrap(),
            sequence,
            key: serde_json::to_string(&policy.wallet)?,
            wallet_name: policy.wallet.clone(),
            sources: policy.sources.clone(),
            state,
        }))
    }
    pub fn allows(&self, source: &str) -> bool {
        self.sources.is_empty() || self.sources.iter().any(|s| s == source)
    }
    pub(crate) fn close_admission(&self) {
        self.client.close_admission();
    }
    pub async fn drain(&self) {
        self.client.drain().await;
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fetch_when_ready_bounded(
        &self,
        url: &str,
        limit: usize,
        setting: &'static str,
        gate: Option<Arc<crate::network::DiscoveryCapacity>>,
        readiness: CatalogReadiness,
        retry_after: Option<crate::network::RetryAfter>,
    ) -> Result<Arc<Response>> {
        let mut capacity: Option<Vec<Arc<tokio::sync::Notify>>> = None;
        let relay_changes = self.state.lock().await.changes.clone();
        let mut reported_standalone_block: Option<&'static str> = None;
        loop {
            let relay_changed = relay_changes.notified();
            tokio::pin!(relay_changed);
            relay_changed.as_mut().enable();
            let mut capacity_notices = futures_util::stream::FuturesUnordered::new();
            for changes in capacity.iter().flatten() {
                let mut notice = Box::pin(Arc::clone(changes).notified_owned());
                notice.as_mut().enable();
                capacity_notices.push(notice);
            }
            let result = self
                .fetch_static(
                    url,
                    limit,
                    setting,
                    gate.iter().cloned().collect(),
                    retry_after,
                    None,
                    readiness.status.clone(),
                    readiness.phase.clone(),
                )
                .await;
            match result {
                Err(error)
                    if RetryDisposition::from_error(&error) == RetryDisposition::DependencyWait =>
                {
                    if let Some(phase) = &readiness.phase {
                        phase.set(crate::catalog::CatalogStage::AwaitingRelayFunds);
                    }
                    // Subscribe after the cache reports a dependency. The next
                    // pass checks it again with all capacity notices armed.
                    if capacity.is_none() {
                        capacity = Some(self.capacity_after_wait(&error).await?);
                        continue;
                    }
                    let running = readiness
                        .funding_stopped
                        .as_ref()
                        .filter(|stop| !stop.is_cancelled());
                    let funding_stopped = readiness.funding_stopped.is_some() && running.is_none();
                    self.report_dependency(
                        &readiness,
                        funding_stopped,
                        &mut reported_standalone_block,
                    )
                    .await;
                    #[cfg(test)]
                    if let Some(signal) = &self.state.lock().await.dependency_wait {
                        signal.notify_one();
                    }
                    let notice = async {
                        use futures_util::StreamExt;
                        if capacity_notices.is_empty() {
                            std::future::pending::<()>().await;
                        } else {
                            capacity_notices.next().await;
                        }
                    };
                    tokio::select! {
                        _ = notice => {},
                        _ = &mut relay_changed => {},
                        _ = async {
                            if let Some(running) = running {
                                running.cancelled().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {},
                    }
                }
                outcome => return outcome,
            }
        }
    }
    async fn report_dependency(
        &self,
        readiness: &CatalogReadiness,
        funding_stopped: bool,
        reported_standalone_block: &mut Option<&'static str>,
    ) {
        // Advisory reporting must not terminate a recoverable capacity wait.
        let client = self.client.relay_authority();
        let relay_funding_blocked_reason = client
            .discovery_funding_obstruction(funding_stopped)
            .await
            .ok()
            .flatten();
        let operator_required = !funding_stopped
            && !readiness.can_allocate
            && client.discovery_requires_creation().await.unwrap_or(false);
        let updated = CatalogDependency {
            operator_required,
            waiting_for_relay_funds: true,
            relay_funding_blocked_reason,
            relay_wallet: self.wallet_name.clone(),
        };
        if let Some(status) = &readiness.status {
            status.send_if_modified(|old| {
                let changed = *old != updated;
                *old = updated.clone();
                changed
            });
        }
        if !readiness.log_blocks {
            return;
        }
        // Standalone callers without a deferred runtime receiver still get one
        // WARN per obstruction transition.
        if let Some((category, _)) = updated.block_category_and_reason()
            && *reported_standalone_block != Some(category)
        {
            updated.warn_wallet_block();
            *reported_standalone_block = Some(category);
        } else if !updated.is_relay_blocked() {
            *reported_standalone_block = None;
        }
    }
    pub async fn fetch(
        &self,
        url: &str,
        limit: usize,
        setting: &'static str,
    ) -> Result<Arc<Response>> {
        self.fetch_with_capacity(url, limit, setting, Vec::new(), None)
            .await
    }
    pub(crate) async fn fetch_with_capacity(
        &self,
        url: &str,
        limit: usize,
        setting: &'static str,
        capacity: Vec<Arc<crate::network::DiscoveryCapacity>>,
        retry_after: Option<crate::network::RetryAfter>,
    ) -> Result<Arc<Response>> {
        self.fetch_static(url, limit, setting, capacity, retry_after, None, None, None)
            .await
    }
    #[cfg(test)]
    pub(crate) async fn fetch_fresh(
        &self,
        url: &str,
        limit: usize,
        setting: &'static str,
        capacity: Vec<Arc<crate::network::DiscoveryCapacity>>,
        retry_after: Option<crate::network::RetryAfter>,
    ) -> Result<Arc<Response>> {
        self.fetch_static(
            url,
            limit,
            setting,
            capacity,
            retry_after,
            Some(Instant::now()),
            None,
            None,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fetch_static(
        &self,
        url: &str,
        limit: usize,
        setting: &'static str,
        capacity: Vec<Arc<crate::network::DiscoveryCapacity>>,
        retry_after: Option<crate::network::RetryAfter>,
        after: Option<Instant>,
        status: Option<tokio::sync::watch::Sender<CatalogDependency>>,
        phase: Option<crate::catalog::CatalogPhase>,
    ) -> Result<Arc<Response>> {
        let target = adapters::TargetRequest {
            method: reqwest::Method::GET,
            url: url.parse()?,
            headers: Default::default(),
            body: None,
            allowed_origins: Vec::new(),
        };
        let request = StaticFetch {
            prepared: self.sequence.prepare(&target, limit)?,
            target,
            limit,
            setting,
            scope: static_scope(&self.key, "catalog"),
            after,
            status,
            phase,
        };
        if after.is_none()
            && let Some(cached) = request
                .prepared
                .cached(
                    self.state.clone(),
                    &request.scope,
                    &request.target,
                    limit,
                    setting,
                )
                .await
        {
            return cached;
        }
        if let Some(phase) = &request.phase {
            phase.set(if retry_after.is_some() {
                crate::catalog::CatalogStage::RetryDelay
            } else {
                crate::catalog::CatalogStage::RelayQueued
            });
        }
        // The origin's handoff delay precedes accepted relay work. Cancellation
        // here cannot abandon a relay authorization or retain serialization.
        anyhow::ensure!(
            crate::network::sleep_retry_after(retry_after).await,
            "work owner is draining; relay handoff cancelled"
        );
        let relay = self.clone();
        let client = self.client.clone();
        self.client
            .run_owned(async move { relay.fetch_owned(request, capacity, client).await })
            .await?
    }
    async fn fetch_owned(
        &self,
        request: StaticFetch,
        capacity: Vec<Arc<crate::network::DiscoveryCapacity>>,
        client: PaidClient,
    ) -> Result<Arc<Response>> {
        request
            .prepared
            .acquire(
                client,
                &sequence::AcquireRequest {
                    target: &request.target,
                    contract: sequence::Contract::Catalog,
                    failure_error: TargetFailure::error,
                    budget: sequence::AcquireBudget {
                        limit: request.limit,
                        setting: request.setting,
                        outer_limit: None,
                        help_limit: crate::limits::HELP_BYTES,
                        timeout: None,
                    },
                    capacity: &capacity,
                    initial_delay: None,
                },
                Some(
                    sequence::StaticRequest::new(
                        self.state.clone(),
                        &request.scope,
                        &request.target,
                    )
                    .since(request.after)
                    .report_to(request.status.as_ref())
                    .with_phase(request.phase.as_ref()),
                ),
            )
            .await
    }
}
struct StaticFetch {
    after: Option<Instant>,
    prepared: sequence::Prepared,
    target: adapters::TargetRequest,
    scope: String,
    limit: usize,
    setting: &'static str,
    status: Option<tokio::sync::watch::Sender<CatalogDependency>>,
    phase: Option<crate::catalog::CatalogPhase>,
}

fn static_scope(wallet: &str, kind: &str) -> String {
    serde_json::to_string(&(wallet, kind)).expect("serializable static request scope")
}
pub(crate) fn slots(
    cfg: &Config,
    url: &str,
    kind: &str,
    limit: usize,
) -> Vec<crate::http_cache::Slot> {
    let Some(relay) = &cfg.relay_fallback else {
        return Vec::new();
    };
    relay
        .sequence
        .cache_keys(&static_scope(&relay.key, kind))
        .iter()
        .filter_map(|key| slot_for(cfg, url, kind, limit, key))
        .collect()
}
pub(crate) fn slot_for(
    cfg: &Config,
    url: &str,
    kind: &str,
    limit: usize,
    key: &str,
) -> Option<crate::http_cache::Slot> {
    crate::http_cache::Slot::new(cfg, url, kind, limit).map(|slot| slot.relay(key))
}
#[cfg(test)]
pub(crate) fn slot(
    cfg: &Config,
    url: &str,
    kind: &str,
    limit: usize,
) -> Option<crate::http_cache::Slot> {
    slots(cfg, url, kind, limit).into_iter().next()
}

pub(crate) fn log_fallback(cfg: &Config, stage: &str, reason: &str, http_status: Option<u16>) {
    tracing::info!(
        source = cfg.diagnostic_source(),
        stage,
        reason,
        http_status,
        connect_timeout_seconds = crate::network::global().policy.connect_timeout().as_secs(),
        read_timeout_seconds = crate::network::global()
            .read_timeout(
                cfg.read_timeout_seconds
                    .map(std::time::Duration::from_secs_f64)
            )
            .as_secs_f64(),
        "Catalog could not be loaded from its source; configured paid relay selected as fallback"
    );
}
pub(crate) fn log_failure(cfg: &Config, stage: &str, error: &anyhow::Error) {
    let failure = RelayFailure::from_error(error);
    let limit = error.downcast_ref::<crate::limits::DownloadLimit>();
    let possible_submission = crate::payment::may_have_charged(error);
    let target_failure = error.downcast_ref::<TargetFailure>();
    tracing::warn!(
        relay_format = target_failure.and_then(|f| f.relay.map(|r| sequence::label(r.0))),
        relay_position = target_failure.and_then(|f| f.relay.map(|r| r.1)),
        failure_location = target_failure.map(|f| f.location),
        fallback_outcome = target_failure.map(|f| if f.exchange.advance {
            "relay list exhausted"
        } else {
            "fallback stopped"
        }),
        source = cfg.diagnostic_source(),
        stage,
        reason = failure.kind(),
        cause = failure.explanation(),
        http_status = failure.status(),
        possible_submission,
        resource = limit.map(|limit| limit.kind),
        setting = limit.map(|limit| limit.setting),
        limit_bytes = limit.map(|limit| limit.limit),
        "Configured paid relay fallback failed; the catalog is unavailable"
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::{
        Router,
        extract::State as AxumState,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
    };
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    pub(super) const TARGET: &str = "https://example.com/openapi.json";
    pub(super) fn envelope(url: &str) -> Value {
        json!({"url":url,"method":"GET","statusCode":200,"headers":{"cache-control":"max-age=600"},"body":"{\"openapi\":\"3.0.0\",\"paths\":{}}","redirectChain":[],"error":null})
    }
    #[derive(Clone)]
    pub(crate) struct Fixture {
        pub(crate) calls: Arc<AtomicUsize>,
        pub(crate) signed: Arc<AtomicUsize>,
        pub(crate) payers: Arc<std::sync::Mutex<Vec<String>>>,
        body: Value,
        reject: bool,
        pub(super) arrived: Arc<tokio::sync::Notify>,
        stall: bool,
    }
    async fn handler(
        AxumState(f): AxumState<Fixture>,
        headers: HeaderMap,
    ) -> axum::response::Response {
        f.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(signature) = headers.get("payment-signature") {
            let payload: Value =
                serde_json::from_slice(&STANDARD.decode(signature.as_bytes()).unwrap()).unwrap();
            f.payers.lock().unwrap().push(
                payload["payload"]["authorization"]["from"]
                    .as_str()
                    .unwrap()
                    .to_ascii_lowercase(),
            );
            f.signed.fetch_add(1, Ordering::SeqCst);
            f.arrived.notify_one();
            if f.stall {
                std::future::pending::<()>().await;
            }
            if f.reject {
                return (StatusCode::BAD_GATEWAY, "PRIVATE_UPSTREAM_DETAIL").into_response();
            }
            return axum::Json(f.body).into_response();
        }
        let challenge = json!({"x402Version":2,"resource":{"url":"https://localhost/curl","description":"fixture","mimeType":"application/json"},"accepts":[{"scheme":"exact","network":"eip155:8453","asset":crate::payment::USDC,"amount":"10000","payTo":"0x0000000000000000000000000000000000000003","maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}}]});
        (
            StatusCode::PAYMENT_REQUIRED,
            [(
                "payment-required",
                STANDARD.encode(serde_json::to_vec(&challenge).unwrap()),
            )],
            "",
        )
            .into_response()
    }
    pub(crate) async fn fixture(
        body: Value,
        reject: bool,
        stall: bool,
    ) -> (Arc<Relay>, Fixture, tokio::task::JoinHandle<()>) {
        let f = Fixture {
            calls: Default::default(),
            signed: Default::default(),
            payers: Default::default(),
            body,
            reject,
            arrived: Default::default(),
            stall,
        };
        let listener = crate::test_tls::listener().await;
        let endpoint = format!("https://{}/curl", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/curl", post(handler))
            .with_state(f.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        // Fixture-only local egress. Production construction always enforces public HTTPS.
        let payer = crate::payment::Payer::new(
            "0000000000000000000000000000000000000000000000000000000000000001",
            crate::payment::SpendPolicy::dollars("0.01").unwrap(),
        )
        .unwrap();
        (
            Arc::new(Relay {
                client: PaidClient::new(payer),
                sequence: SearchRelay::fixture(endpoint, Config::default()),
                key: "fixture".into(),
                wallet_name: Some("fixture".into()),
                sources: vec![],
                state: Default::default(),
            }),
            f,
            task,
        )
    }
    pub(crate) fn set_endpoint(relay: &mut Arc<Relay>, endpoint: String) {
        Arc::get_mut(relay)
            .expect("unshared fixture")
            .sequence
            .entries
            .get_mut("GET")
            .unwrap()[0]
            .endpoint = endpoint;
    }
    pub(crate) fn provider_key(relay: &Relay) -> String {
        relay.sequence.entries["GET"][0].provider_key.clone()
    }
    pub(crate) async fn dependency_wait_signal(relay: &Relay) -> Arc<tokio::sync::Notify> {
        let signal = Arc::new(tokio::sync::Notify::new());
        relay.state.lock().await.dependency_wait = Some(signal.clone());
        signal
    }
    pub(crate) fn search_relay(relay: &Relay) -> Arc<SearchRelay> {
        Arc::new(relay.sequence.clone())
    }
    pub(crate) fn set_client(relay: &mut Arc<Relay>, client: PaidClient) {
        Arc::get_mut(relay)
            .expect("fixture relay is unshared")
            .client = client;
    }
    pub(crate) fn set_wallet(relay: &mut Arc<Relay>, wallet: &str) {
        let inner = Arc::get_mut(relay).expect("unshared fixture");
        inner.sequence.policy.wallet = Some(wallet.into());
        inner.wallet_name = Some(wallet.into());
    }
    pub(crate) fn is_idle(relay: &Relay) -> bool {
        relay
            .state
            .try_lock()
            .is_ok_and(|state| state.providers.values().all(|gate| gate.try_lock().is_ok()))
    }
    pub(crate) fn set_timeout(relay: &mut Arc<Relay>, timeout: std::time::Duration) {
        let inner = Arc::get_mut(relay).expect("fixture relay is unshared");
        inner.client = inner.client.clone().with_timeout(timeout);
        for entry in inner.sequence.entries.values_mut().flatten() {
            entry.cfg.read_timeout_seconds = Some(timeout.as_secs_f64());
        }
    }
    fn second_wallet(first: &Relay) -> Relay {
        let payer = crate::payment::Payer::new(
            "0000000000000000000000000000000000000000000000000000000000000002",
            crate::payment::SpendPolicy::dollars("0.01").unwrap(),
        )
        .unwrap();
        Relay {
            client: PaidClient::new(payer),
            sequence: first.sequence.clone(),
            key: "second-wallet".into(),
            wallet_name: Some("second-wallet".into()),
            sources: vec![],
            state: first.state.clone(),
        }
    }
    #[tokio::test]
    async fn wallet_scopes_do_not_share_paid_results_or_failures() {
        let (first, f, task) = fixture(envelope(TARGET), false, false).await;
        let second = second_wallet(&first);
        first.fetch(TARGET, 4096, "max_spec_bytes").await.unwrap();
        second.fetch(TARGET, 4096, "max_spec_bytes").await.unwrap();
        first.fetch(TARGET, 4096, "max_spec_bytes").await.unwrap();
        assert_eq!(f.signed.load(Ordering::SeqCst), 2);
        let payers = f.payers.lock().unwrap().clone();
        assert_eq!(payers.len(), 2);
        assert_ne!(payers[0], payers[1]);
        task.abort();
        let (first, f, task) = fixture(envelope(TARGET), true, false).await;
        let second = second_wallet(&first);
        let (a, b) = tokio::join!(
            first.fetch(TARGET, 4096, "max_spec_bytes"),
            second.fetch(TARGET, 4096, "max_spec_bytes")
        );
        assert!(a.is_err() && b.is_err());
        assert_eq!(f.signed.load(Ordering::SeqCst), 2);
        task.abort();
    }
    // These tests own a small wallet/source graph; deployment example renames
    // and distribution rules must not replace their ownership assertions.
    fn relay_wallet_fixture() -> crate::deployment::MetaConfig {
        serde_json::from_value(json!({
            "version":1,
            "wallets": {
                "web":{"mode":"zcash_rotation","max_api_payment_usdc":"0.50"},
                "company":{"mode":"zcash_rotation","max_api_payment_usdc":"0.50"}
            },
            "sources": {
                "social_botsmith":{"spec":"unused.json"}, "company_otto":{"spec":"unused.json"},
                "exa":{"spec":"unused.json"}, "googletrends":{"spec":"unused.json"}
            },
            "servers": {
                "company":{"listen":"127.0.0.1:0","wallet":"company","sources":["social_botsmith","company_otto"]},
                "web":{"listen":"127.0.0.1:0","wallet":"web","sources":["exa","googletrends"]}
            },
            "relay_fallback":{"relays":{"GET":["../../providers/curl/provider.toml"]}}
        })).unwrap()
    }
    #[tokio::test]
    async fn built_relays_share_wallet_clients_and_provider_serialization() {
        let mut config = relay_wallet_fixture();
        config.wallet_bootstrap = None;
        let policy = config.relay_fallback.as_ref().unwrap();
        let bindings = resolve_wallets(
            policy,
            &config,
            &crate::rotation::assignment::resolve(&config).unwrap(),
            config.sources.keys().cloned(),
        )
        .unwrap();
        let clients = config
            .wallets
            .keys()
            .map(|w| (w.clone(), PaidClient::unsigned()))
            .collect();
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/deployments/comprehensive.toml");
        let relays = build(policy, &path, &bindings, &clients).await.unwrap();
        assert!(Arc::ptr_eq(
            &relays["social_botsmith"],
            &relays["company_otto"]
        ));
        assert!(Arc::ptr_eq(&relays["exa"], &relays["googletrends"]));
        assert!(!Arc::ptr_eq(
            &relays["social_botsmith"],
            &relays["googletrends"]
        ));
        assert!(Arc::ptr_eq(
            &relays["social_botsmith"].state,
            &relays["googletrends"].state
        ));
        assert_ne!(relays["social_botsmith"].key, relays["googletrends"].key);
    }
    #[test]
    fn absent_get_list_does_not_select_static_discovery_wallets() {
        let config: crate::deployment::MetaConfig =
            toml::from_str(include_str!("../examples/deployments/comprehensive.toml")).unwrap();
        let mut policy = config.relay_fallback.clone().unwrap();
        policy.relays.remove("GET");
        policy
            .relays
            .insert("POST".into(), vec!["unused.toml".into()]);
        assert!(
            resolve_wallets(
                &policy,
                &config,
                &crate::rotation::assignment::resolve(&config).unwrap(),
                config.sources.keys().cloned()
            )
            .unwrap()
            .is_empty()
        );
    }
    #[test]
    fn default_wallet_selection_is_stable_scoped_and_honors_overrides() {
        let mut config = relay_wallet_fixture();
        config.wallet_bootstrap = None;
        let policy = config.relay_fallback.clone().unwrap();
        assert!(
            policy.wallet.is_none()
                && policy.provider_metadata
                && policy.source_discovery
                && !policy.api_requests
        );
        let resolve = |config: &crate::deployment::MetaConfig, policy: &Policy| {
            resolve_wallets(
                policy,
                config,
                &crate::rotation::assignment::resolve(config).unwrap(),
                config.sources.keys().cloned(),
            )
            .unwrap()
        };
        let first = resolve(&config, &policy);
        assert_eq!(first["exa"], "web");
        // The fixture shares social/company identities,
        // while the web listener uses a separate payer and Tor scope.
        assert_eq!(first["social_botsmith"], "company");
        assert_eq!(first["googletrends"], "web");
        let assignment = crate::rotation::assignment::resolve(&config).unwrap();
        for (source, wallet) in &first {
            assert!(assignment.wallets.contains_key(wallet));
            assert!(assignment.bindings.values().any(|bindings| {
                bindings
                    .get(source)
                    .is_some_and(|binding| &binding.wallet == wallet)
            }));
        }
        let web = config.servers.remove("web").unwrap();
        config
            .servers
            .insert("renamed_listener".into(), web.clone());
        config.servers.insert("another_listener".into(), web);
        assert_eq!(first, resolve(&config, &policy));
        // Warming a subset chooses the same wallet as complete serving startup.
        let subset = resolve_wallets(
            &policy,
            &config,
            &crate::rotation::assignment::resolve(&config).unwrap(),
            ["exa".into()],
        )
        .unwrap();
        assert_eq!(subset.len(), 1);
        assert_eq!(subset["exa"], first["exa"]);
        let mut override_policy = policy.clone();
        override_policy.wallet = Some("web".into());
        assert!(
            resolve(&config, &override_policy)
                .values()
                .all(|w| w == "web")
        );
        config.sources.get_mut("exa").unwrap().wallet = Some("missing".into());
        assert!(crate::rotation::assignment::resolve(&config).is_err());
        config.sources.get_mut("exa").unwrap().wallet = Some("web".into());
        assert_eq!(resolve(&config, &policy)["exa"], "web");
        // Automatic assignments select existing generated profiles, not new pools.
        for server in config.servers.values_mut() {
            server.wallet = None;
        }
        for source in config.sources.values_mut() {
            source.wallet = None;
        }
        config
            .wallet_templates
            .insert("template".into(), config.wallets["web"].clone());
        config.wallet_assignment = Some(crate::rotation::assignment::Assignment {
            scope: crate::rotation::assignment::Scope::Binding,
            template: "template".into(),
        });
        let assignment = crate::rotation::assignment::resolve(&config).unwrap();
        let automatic = resolve_wallets(
            &policy,
            &config,
            &assignment,
            config.sources.keys().cloned(),
        )
        .unwrap();
        for (source, wallet) in automatic {
            assert!(assignment.generated.contains_key(&wallet));
            assert!(
                assignment
                    .bindings
                    .values()
                    .any(|b| b.get(&source).is_some_and(|b| b.wallet == wallet))
            );
        }
    }
    #[test]
    fn bootstrap_policy_fixes_metadata_wallet_even_with_legacy_override() {
        let config: crate::deployment::MetaConfig = serde_json::from_value(json!({
            "version": 1,
            "wallets": {
                "bootstrap": {"mode": "zcash_rotation", "max_api_payment_usdc": "0.01"},
                "destination": {"mode": "zcash_rotation", "max_api_payment_usdc": "1"},
                "operator": {"mode": "static", "private_key_env": "UNREAD"}
            },
            "wallet_bootstrap": {"bootstrap_group": "bootstrap", "deferred_groups": ["destination"]},
            "sources": {"api": {"spec": "unused.json"}},
            "servers": {"one": {"listen": "127.0.0.1:0", "wallet": "destination", "sources": ["api"]}}
        })).unwrap();
        let resolution = crate::rotation::assignment::resolve(&config).unwrap();
        for wallet in [
            None,
            Some("operator".to_owned()),
            Some("destination".to_owned()),
        ] {
            let policy = Policy {
                wallet,
                relays: BTreeMap::from([("GET".into(), vec!["unused.toml".into()])]),
                ..Default::default()
            };
            assert_eq!(
                resolve_wallets(&policy, &config, &resolution, ["api".into()]).unwrap()["api"],
                "bootstrap"
            );
        }
    }
    #[tokio::test]
    async fn forced_relay_retries_completed_unpaid_failure_but_retains_uncertainty() {
        let (mut relay, relay_fixture, unused) = fixture(envelope(TARGET), false, false).await;
        let outage = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let hits = Arc::new(AtomicUsize::new(0));
        let (address, server) = crate::test_tls::serve(Router::new().route(
            "/",
            post({
                let outage = outage.clone();
                let hits = hits.clone();
                move |headers: HeaderMap| {
                    let outage = outage.clone();
                    let hits = hits.clone();
                    let fixture = relay_fixture.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if outage.load(Ordering::SeqCst) {
                            StatusCode::SERVICE_UNAVAILABLE.into_response()
                        } else {
                            handler(AxumState(fixture), headers).await
                        }
                    }
                }
            }),
        ))
        .await;
        set_endpoint(&mut relay, format!("https://{address}/"));
        let error = relay
            .fetch_fresh(TARGET, 4096, "max_spec_bytes", vec![], None)
            .await
            .err()
            .unwrap();
        assert!(!crate::payment::may_have_charged(&error));
        outage.store(false, Ordering::SeqCst);
        assert!(
            relay
                .fetch_fresh(TARGET, 4096, "max_spec_bytes", vec![], None)
                .await
                .is_ok()
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        server.abort();
        unused.abort();

        let (relay, fixture, server) = fixture(envelope(TARGET), true, false).await;
        assert!(
            relay
                .fetch_fresh(TARGET, 4096, "max_spec_bytes", vec![], None)
                .await
                .is_err()
        );
        assert!(
            relay
                .fetch_fresh(TARGET, 4096, "max_spec_bytes", vec![], None)
                .await
                .is_err()
        );
        assert_eq!(fixture.signed.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.calls.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn pre_submission_failure_leaves_other_targets_available() {
        let (mut relay, _, task) = fixture(envelope(TARGET), false, false).await;
        set_endpoint(
            &mut relay,
            format!(
                "https://{}/",
                crate::test_ports::non_ephemeral_address().await
            ),
        );
        assert!(relay.fetch(TARGET, 4096, "max_spec_bytes").await.is_err());
        let other_url = "https://other.example.com/spec";
        let (mut other, f, other_task) = fixture(envelope(other_url), false, false).await;
        Arc::get_mut(&mut other).unwrap().state = relay.state.clone();
        assert!(other.fetch(other_url, 4096, "max_spec_bytes").await.is_ok());
        assert_eq!(f.signed.load(Ordering::SeqCst), 1);
        task.abort();
        other_task.abort();
    }

    #[test]
    fn relay_diagnostics_discard_untrusted_causes() {
        let error = anyhow::anyhow!("PRIVATE_UPSTREAM_DETAIL");
        assert_eq!(
            RelayFailure::from_error(&error).to_string(),
            "discovery relay request failed: reason=payment_or_response"
        );
        let error = anyhow::Error::new(crate::rotation::error::AdmissionError::PriceLimit(
            "PRIVATE_UPSTREAM_DETAIL",
        ));
        assert_eq!(
            RelayFailure::from_error(&error).to_string(),
            "discovery relay request failed: reason=price_limit"
        );
    }

    #[test]
    fn terminal_relay_warning_retains_target_cause_and_prior_payment_uncertainty() {
        if crate::test_log_capture::run_in_child(
            "discovery_relay::tests::terminal_relay_warning_retains_target_cause_and_prior_payment_uncertainty",
        ) {
            return;
        }
        for prior_payment in [false, true] {
            let log = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(log.reopen().unwrap())
                .finish();
            let mut failure = TargetFailure::new(RelayReason::HttpStatus, Some(503), false);
            failure.exchange.may_have_charged = !prior_payment;
            let error = if prior_payment {
                failure.error(true)
            } else {
                anyhow::Error::new(failure)
            };
            tracing::subscriber::with_default(subscriber, || {
                log_failure(&Config::default(), "catalog", &error);
            });
            let logs = std::fs::read_to_string(log.path()).unwrap();
            for expected in [
                "WARN",
                "unsuccessful HTTP status",
                "http_status=503",
                "possible_submission=true",
                "catalog is unavailable",
            ] {
                assert!(logs.contains(expected), "missing {expected}: {logs}");
            }
            assert!(!logs.contains("do not automatically repeat"), "{logs}");
            assert!(!logs.contains("restart to retry"), "{logs}");
        }
    }

    #[test]
    fn fallback_selection_is_info_and_does_not_claim_a_paid_request_started() {
        if crate::test_log_capture::run_in_child(
            "discovery_relay::tests::fallback_selection_is_info_and_does_not_claim_a_paid_request_started",
        ) {
            return;
        }
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        let cfg = Config {
            spec: "https://private-token@example.invalid/private-path".into(),
            discovery_source: Some("fixture".into()),
            ..Default::default()
        };
        tracing::subscriber::with_default(subscriber, || {
            log_fallback(&cfg, "catalog", "read_inactivity", None);
        });
        let logs = std::fs::read_to_string(log.path()).unwrap();
        for expected in [
            "INFO",
            "fixture",
            "catalog",
            "read_inactivity",
            "Catalog could not be loaded from its source",
            "configured paid relay selected as fallback",
        ] {
            assert!(logs.contains(expected), "missing {expected}: {logs}");
        }
        for excluded in [
            "WARN",
            "trying",
            "private-token",
            "example.invalid",
            "private-path",
        ] {
            assert!(!logs.contains(excluded), "{logs}");
        }
    }

    #[tokio::test]
    async fn relay_errors_preserve_safe_causes_without_authorizing_paid_retries() {
        if crate::test_log_capture::run_in_child(
            "discovery_relay::tests::relay_errors_preserve_safe_causes_without_authorizing_paid_retries",
        ) {
            return;
        }
        for (reason, reject, stall, limit, expected_status) in [
            ("http_status", true, false, 4096, Some(502)),
            ("read_inactivity", false, true, 4096, None),
            ("download_limit", false, false, 16, Some(200)),
        ] {
            let log = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(log.reopen().unwrap())
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            let (mut relay, f, task) = fixture(envelope(TARGET), reject, stall).await;
            let inner = Arc::get_mut(&mut relay).unwrap();
            inner.client = inner
                .client
                .clone()
                .with_timeout(std::time::Duration::from_millis(200))
                .with_download_limits(limit, 4096);
            for entry in inner.sequence.entries.values_mut().flatten() {
                entry.cfg.max_response_bytes = limit;
                entry.cfg.read_timeout_seconds = Some(0.2);
            }
            let error = relay
                .fetch(TARGET, limit, "max_spec_bytes")
                .await
                .err()
                .unwrap();
            let failure = error.downcast_ref::<TargetFailure>().unwrap();
            assert_eq!(failure.exchange.cause.code(), reason);
            assert_eq!(failure.exchange.status, expected_status);
            log_failure(&Config::default(), "catalog", &error);
            assert!(!format!("{error:#}").contains("PRIVATE_UPSTREAM_DETAIL"));
            assert!(
                relay
                    .fetch("https://example.com/other", limit, "max_spec_bytes")
                    .await
                    .is_err()
            );
            assert_eq!(f.signed.load(Ordering::SeqCst), 2);
            assert_eq!(f.calls.load(Ordering::SeqCst), 4);
            let logs = std::fs::read_to_string(log.path()).unwrap();
            assert!(logs.contains(&format!("reason=\"{reason}\"")), "{logs}");
            assert!(logs.contains("possible_submission=true"), "{logs}");
            assert!(!logs.contains("PRIVATE_UPSTREAM_DETAIL"));
            assert!(!logs.contains(TARGET));
            task.abort();
        }
    }

    #[tokio::test]
    async fn paid_failure_is_scoped_to_each_queued_target_without_replay() {
        let (relay, f, task) = fixture(envelope(TARGET), true, false).await;
        let results = futures_util::future::join_all((0..16).map(|i| {
            let relay = relay.clone();
            async move {
                relay
                    .fetch(&format!("https://example.com/{i}"), 4096, "max_spec_bytes")
                    .await
            }
        }))
        .await;
        assert!(results.iter().all(Result::is_err));
        assert!(results.iter().all(|result| {
            result
                .as_ref()
                .err()
                .unwrap()
                .downcast_ref::<crate::payment::error::ExchangeError>()
                .is_some_and(|e| e.may_have_charged)
        }));
        assert_eq!(f.signed.load(Ordering::SeqCst), 16);
        assert_eq!(f.calls.load(Ordering::SeqCst), 32);
        assert!(
            relay
                .fetch("https://example.com/0", 4096, "max_spec_bytes")
                .await
                .is_err()
        );
        assert_eq!(f.signed.load(Ordering::SeqCst), 16);
        task.abort();
    }
    #[tokio::test]
    async fn aliases_share_paid_success_and_invalid_catalog_is_not_retried() {
        let (relay, f, task) = fixture(envelope(TARGET), false, false).await;
        let (a, b) = tokio::join!(
            relay.fetch(TARGET, 4096, "max_spec_bytes"),
            relay.fetch(TARGET, 4096, "max_spec_bytes")
        );
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
        assert_eq!(f.signed.load(Ordering::SeqCst), 1);
        task.abort();
        let mut invalid = envelope(TARGET);
        invalid["body"] = json!("broken JSON");
        let (relay, f, task) = fixture(invalid, false, false).await;
        assert!(relay.fetch(TARGET, 4096, "max_spec_bytes").await.is_err());
        assert!(relay.fetch(TARGET, 4096, "max_spec_bytes").await.is_err());
        assert_eq!(f.signed.load(Ordering::SeqCst), 1);
        task.abort();
    }
    #[tokio::test]
    async fn target_failures_are_not_retried_and_do_not_disable_other_providers() {
        for expected in [200, 402] {
            for failure in [
                "403",
                "429",
                "503",
                "reset",
                "invalid_content",
                "wrong_target",
            ] {
                let mut body = envelope(TARGET);
                body["statusCode"] = json!(expected);
                match failure {
                    "reset" => {
                        body["statusCode"] = json!(0);
                        body["error"] = json!("connection reset: private upstream details");
                    }
                    "invalid_content" => {
                        body["body"] = json!("invalid JSON");
                    }
                    "wrong_target" => {
                        body["url"] = json!("https://wrong.example/");
                    }
                    code => {
                        body["statusCode"] = json!(code.parse::<u16>().unwrap());
                    }
                }
                let (relay, fixture, task) = fixture(body, false, false).await;
                let results = futures_util::future::join_all(
                    (0..4).map(|_| relay.fetch(TARGET, 4096, "max_spec_bytes")),
                )
                .await;
                assert!(results.iter().all(Result::is_err));
                assert_eq!(fixture.signed.load(Ordering::SeqCst), 1);
                let other_url = "https://other.example.com/spec";
                // Two local handlers model Curl's different responses per target;
                // both relay clients use the same wallet key and shared failure state.
                let (mut other, other_fixture, other_task) =
                    self::fixture(envelope(other_url), false, false).await;
                Arc::get_mut(&mut other).unwrap().state = relay.state.clone();
                let result = other.fetch(other_url, 4096, "max_spec_bytes").await;
                assert!(result.is_ok(), "{expected}/{failure}");
                assert_eq!(other_fixture.signed.load(Ordering::SeqCst), 1);
                task.abort();
                other_task.abort();
            }
        }
    }
    mod ownership_tests;

    #[test]
    fn sharing_a_response_does_not_renew_origin_freshness() {
        let response = Response {
            status: 200,
            provider_status: Some(reqwest::StatusCode::OK),
            headers: reqwest::header::HeaderMap::from_iter([(
                reqwest::header::CACHE_CONTROL,
                "max-age=600".parse().unwrap(),
            )]),
            body: Vec::new(),
            final_url: TARGET.parse().unwrap(),
            delay: Default::default(),
            received: Instant::now() - std::time::Duration::from_secs(601),
            cache_key: "fixture".into(),
            via: "curl".into(),
            payment_may_have_occurred: false,
        };
        assert!(
            !crate::http_cache::Metadata::from_relay_headers(
                &response.headers,
                response.catalog_cache_age(),
                Some(crate::catalog::CacheLifetime::Seconds(600))
            )
            .unwrap()
            .fresh()
        );
        assert!(
            !crate::http_cache::Metadata::from_headers(
                &response.headers,
                response.cache_delay(),
                None
            )
            .unwrap()
            .fresh()
        );
    }
    #[tokio::test]
    async fn blocked_catalog_falls_back_once_and_only_relay_cache_reuses_result() {
        if crate::test_log_capture::run_in_child(
            "discovery_relay::tests::blocked_catalog_falls_back_once_and_only_relay_cache_reuses_result",
        ) {
            return;
        }
        for status in [
            400, 401, 403, 405, 406, 407, 408, 409, 417, 421, 423, 428, 429, 451, 500, 502, 503,
            504, 501, 200, 302, 307,
        ] {
            let log = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .without_time()
                .with_ansi(false)
                .with_writer(log.reopen().unwrap())
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            let origin_calls = Arc::new(AtomicUsize::new(0));
            let followed = Arc::new(AtomicUsize::new(0));
            let count = origin_calls.clone();
            let followed_route = followed.clone();
            let app = Router::new()
                .route(
                    "/spec",
                    axum::routing::get(move || {
                        let count = count.clone();
                        async move {
                            count.fetch_add(1, Ordering::SeqCst);
                            // 200 deliberately returns invalid catalog text.
                            (
                                StatusCode::from_u16(status).unwrap(),
                                [("location", "/must-not-follow")],
                                "invalid catalog",
                            )
                        }
                    }),
                )
                .route(
                    "/must-not-follow",
                    axum::routing::get(move || {
                        followed_route.fetch_add(1, Ordering::SeqCst);
                        async { "{\"openapi\":\"3.0.0\",\"paths\":{}}" }
                    }),
                );
            let (address, origin) = crate::test_tls::serve(app).await;
            let url = "https://api.example.com/spec".to_owned();
            let _socks = crate::test_socks::Socks::start(
                BTreeMap::from([("api.example.com".into(), address)]),
                crate::test_socks::Fault::None,
            )
            .await;
            let context = crate::network::NetworkContext::new(crate::network::NetworkPolicy {
                mode: crate::network::Mode::Tor,
                socks_endpoint: Some(_socks.address.into()),
                ..Default::default()
            })
            .unwrap()
            .with_test_root(crate::test_tls::CA);
            let (relay, f, task) = fixture(envelope(&url), false, false).await;
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = Config {
                spec: url.clone(),
                discovery_source: Some("test_provider".into()),
                relay_fallback: Some(relay),
                http_cache_directory: Some(dir.path().join("http-cache")),
                ..Default::default()
            };
            let expected_attempts =
                if matches!(status, 400 | 403 | 408 | 429 | 500 | 502 | 503 | 504) {
                    3
                } else {
                    1
                };
            let identity = crate::network::IsolationId::discovery(&url).unwrap();
            let selected = context
                .http_participating(&identity, &url, None, false, cfg.transport())
                .unwrap();
            let pending = match crate::catalog::prepare_json_discovery_with(&cfg, &context)
                .await
                .unwrap()
            {
                crate::catalog::CatalogLoad::RelayPending(pending) => pending,
                crate::catalog::CatalogLoad::Ready(_) => panic!("blocked origin must defer relay"),
            };
            assert_eq!(origin_calls.load(Ordering::SeqCst), expected_attempts);
            assert_eq!(followed.load(Ordering::SeqCst), 0);
            assert!(
                Arc::ptr_eq(
                    &selected,
                    &context
                        .http_participating(&identity, &url, None, false, cfg.transport())
                        .unwrap()
                ),
                "invalid origin bodies never promote, including redirects"
            );
            assert_eq!(f.calls.load(Ordering::SeqCst), 0);
            {
                let records = _socks.records.lock().unwrap();
                assert_eq!(records.len(), expected_attempts);
                let passwords: std::collections::BTreeSet<_> =
                    records.iter().map(|r| r.password.clone()).collect();
                assert_eq!(passwords.len(), expected_attempts);
            }
            // The continuation retains its original target/cache/relay after the
            // caller changes its configuration. Concurrent aliases share paid work.
            let original = cfg.clone();
            cfg.spec = "https://other.example.com/spec".into();
            cfg.relay_fallback = None;
            let (a, b) = tokio::join!(pending.resume(), pending.resume());
            let mut accepted = a.unwrap();
            assert_eq!(accepted.document, b.unwrap().document);
            accepted.commit().await;
            cfg = original;
            assert!(matches!(
                crate::catalog::prepare_json_discovery_with(&cfg, &context)
                    .await
                    .unwrap(),
                crate::catalog::CatalogLoad::Ready(_)
            ));
            assert_eq!(origin_calls.load(Ordering::SeqCst), expected_attempts);
            assert_eq!(f.signed.load(Ordering::SeqCst), 1);
            assert!(
                Arc::ptr_eq(
                    &selected,
                    &context
                        .http_participating(&identity, &url, None, false, cfg.transport())
                        .unwrap()
                ),
                "successful paid relay never promotes the origin transport"
            );
            assert!(
                crate::http_cache::Slot::new(&cfg, &url, "catalog", cfg.max_spec_bytes)
                    .unwrap()
                    .read()
                    .await
                    .is_none()
            );
            let without = Config {
                relay_fallback: None,
                ..cfg
            };
            assert!(
                crate::catalog::load_and_commit_json_discovery(&without, &context)
                    .await
                    .is_err()
            );
            assert_eq!(origin_calls.load(Ordering::SeqCst), expected_attempts * 2);
            let logs = std::fs::read_to_string(log.path()).unwrap();
            assert!(logs.contains("source=\"test_provider\""), "{logs}");
            assert!(logs.contains("stage=\"catalog\""), "{logs}");
            let acquisition = logs
                .lines()
                .find(|line| {
                    line.contains("Requesting the target response from a configured paid relay")
                })
                .unwrap();
            assert!(
                acquisition.contains("catalog_relay{source=\"test_provider\"}"),
                "{acquisition}"
            );
            assert!(
                acquisition.contains("relay_format=\"curl\" relay_position=1"),
                "{acquisition}"
            );
            if !matches!(status, 200 | 302 | 307) {
                assert!(logs.contains(&format!("http_status={status}")), "{logs}");
            } else {
                assert!(logs.contains("reason=\"parse\""), "{logs}");
            }
            assert!(!logs.contains(&url), "{logs}");
            task.abort();
            origin.abort();
        }
    }

    #[tokio::test]
    async fn closing_all_shared_relays_before_draining_avoids_cross_wallet_deadlock() {
        let shared = Arc::new(tokio::sync::Mutex::new(State::default()));
        let provider_key = "shared-provider-gate".to_owned();
        let gate = {
            let mut state = shared.lock().await;
            state
                .providers
                .entry(provider_key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let wallet_a = PaidClient::unsigned();
        let wallet_b = PaidClient::unsigned();
        let b_acquired = Arc::new(tokio::sync::Notify::new());
        let a_waiting = Arc::new(tokio::sync::Notify::new());

        // Wallet B holds the shared provider gate during an unrepresentable
        // Retry-After wait while Wallet A queues behind that same gate.
        let b_gate = gate.clone();
        let b_ready = b_acquired.clone();
        let b_client = wallet_b.clone();
        let task_b = tokio::spawn(async move {
            b_client
                .run_owned(async move {
                    let _guard = b_gate.lock_owned().await;
                    b_ready.notify_one();
                    crate::network::sleep_retry_after(Some(crate::network::RetryAfter::BeyondClock))
                        .await
                })
                .await
                .unwrap()
        });
        b_acquired.notified().await;

        let a_gate = gate.clone();
        let a_ready = a_waiting.clone();
        let a_client = wallet_a.clone();
        let task_a = tokio::spawn(async move {
            a_client
                .run_owned(async move {
                    a_ready.notify_one();
                    let _guard = a_gate.lock_owned().await;
                })
                .await
                .unwrap()
        });
        a_waiting.notified().await;
        tokio::task::yield_now().await;

        // Closing admission for every relay owner before awaiting any drain
        // releases Wallet B's wait so draining Wallet A first cannot deadlock.
        wallet_a.close_admission();
        wallet_b.close_admission();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            wallet_a.drain().await;
            wallet_b.drain().await;
        })
        .await
        .expect("closing all relay owners before draining must not deadlock");
        assert!(!task_b.await.unwrap());
        task_a.await.unwrap();
    }
}

#[cfg(test)]
#[path = "discovery_relay/readiness_tests.rs"]
pub(crate) mod readiness_tests;

#[cfg(test)]
mod list_tests;
