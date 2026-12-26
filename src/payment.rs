//! Static clients own an immutable payer. Managed calls load a signer after
//! validating its challenge and journal each authorization before dispatch.
use crate::catalog::{RoutedRequest, arg_text};
use crate::payment::signer::EvmSigner;
use crate::rotation::error::WalletSignerFailure;
use alloy_primitives::U256;
use anyhow::{Context, Result, ensure};
#[cfg(test)]
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::sync::Arc;
use tracing::Instrument;
#[cfg(test)]
mod bootstrap_tests;
pub(crate) mod challenge;
pub use challenge::X402Version;
use challenge::{ParsedChallenge, PayerCapabilities};
pub(crate) use challenge::{PinError, bound_challenge, decode_receipt_header};

#[cfg(test)]
mod challenge_tests;
mod document_identity;
mod lifetime;
pub(crate) mod signer;
pub(crate) use lifetime::MAX_AUTHORITY_SECONDS;
pub(crate) mod error;
mod presentation;
mod retry;
#[cfg(test)]
pub(crate) use presentation::RETRY_GUIDANCE;
pub(crate) use presentation::{
    ResponseFacts, present as present_api_error, summary as api_error_summary,
};
use retry::MethodRetryPolicy;
mod v1;
pub(crate) use document_identity::Authority;
pub(crate) use v1::V1ExactClient;

/// Typed HTTP status for callers that must discard untrusted response prose.
#[derive(Debug)]
pub(crate) struct HttpFailure {
    pub status: reqwest::StatusCode,
    detail: String,
    provider_failure: Option<diagnostics::ProviderFailure>,
}
impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.detail)
    }
}
impl std::error::Error for HttpFailure {}

#[derive(Debug, Clone, Copy)]
pub(crate) enum IncompleteResponse {
    Catalog(u16),
    Document(u16),
    Relay,
    Directory,
}
impl std::fmt::Display for IncompleteResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Catalog(_) => "catalog partial_response",
            Self::Document(_) => "document partial_response",
            Self::Relay => "relay service partial_response",
            Self::Directory => "the directory returned an incomplete response",
        })
    }
}
impl std::error::Error for IncompleteResponse {}
#[cfg(test)]
mod best_effort_tests;
#[cfg(test)]
mod handoff_tests;
#[cfg(test)]
mod hint_tests;
#[cfg(test)]
mod tor_cover_tests;
#[cfg(test)]
mod tor_wait_tests;

pub const USDC: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
#[derive(Clone)]
pub struct SpendPolicy {
    pub max_atomic: Option<U256>,
}
impl SpendPolicy {
    pub fn dollars(text: &str) -> Result<Self> {
        ensure!(
            !text.is_empty(),
            "API payment cap is empty; use none or off for unlimited payments"
        );
        if matches!(text.to_ascii_lowercase().as_str(), "none" | "off") {
            return Ok(Self { max_atomic: None });
        }
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        ensure!(
            !whole.is_empty()
                && whole.bytes().all(|c| c.is_ascii_digit())
                && fraction.bytes().all(|c| c.is_ascii_digit())
                && fraction.len() <= 6,
            "price must be a nonnegative decimal with at most six decimal places"
        );
        let digits = format!("{whole}{fraction:0<6}");
        Ok(Self {
            max_atomic: Some(U256::from_str_radix(&digits, 10)?),
        })
    }
}
pub struct Payer {
    signer: Arc<EvmSigner>,
    policy: SpendPolicy,
    pub address: String,
}
impl Payer {
    pub fn new(key: &str, policy: SpendPolicy) -> Result<Self> {
        let signer: EvmSigner = key
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid EVM private key"))?;
        let address = signer.address().to_string();
        let signer = Arc::new(signer);
        Ok(Self {
            signer,
            policy,
            address,
        })
    }
    async fn payment_headers(
        &self,
        response: ParsedChallenge,
    ) -> Result<reqwest::header::HeaderMap> {
        let (required, offer, _) = response.prepare(&self.policy, PayerCapabilities::Static)?;
        diagnostics::stage("signing");
        let (signature, _) = offer
            .sign(self.signer.clone(), &self.address, &required)
            .await?;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            if offer.version == 1 {
                "x-payment"
            } else {
                "payment-signature"
            },
            signature.parse()?,
        );
        Ok(headers)
    }
}
mod submission;
use error::{CallFailure, CallResult, Phase};
#[cfg(test)]
pub(crate) use submission::with_submission;
pub(crate) use submission::{Attempt, SubmissionProgress, with_payment_context};
pub(crate) fn may_have_charged(error: &anyhow::Error) -> bool {
    error::ExchangeError::capture(error).may_have_charged
}

pub(crate) mod diagnostics;
pub(crate) mod ownership;
#[cfg(test)]
mod ownership_tests;
#[cfg(test)]
mod relay_tests;
#[cfg(test)]
mod saturation_tests;

#[derive(Clone)]
struct UnavailableGroup {
    store: crate::rotation::store::StoreHandle,
    pool: String,
    bootstrap: Option<String>,
}

#[derive(Clone)]
struct UnavailableAuthority {
    error: crate::rotation::error::AdmissionError,
    group: Option<UnavailableGroup>,
    /// Store-only activation remains available when the payment transport is not.
    bootstrap_demand: Option<(crate::rotation::store::StoreHandle, String)>,
}

#[derive(Clone)]
enum PayerAuthority {
    Unsigned,
    Static(Arc<Payer>),
    Managed {
        pool: Arc<crate::rotation::manager::ManagedPool>,
        /// Ordinary group used until this destination has its first positive credit.
        bootstrap: Option<Arc<crate::rotation::manager::ManagedPool>>,
    },
    Unavailable(Box<UnavailableAuthority>),
}

impl PayerAuthority {
    fn without_bootstrap(&self) -> Self {
        match self {
            Self::Unsigned => Self::Unsigned,
            Self::Static(payer) => Self::Static(payer.clone()),
            Self::Managed { pool, .. } => Self::Managed {
                pool: pool.clone(),
                bootstrap: None,
            },
            Self::Unavailable(unavailable) => Self::Unavailable(Box::new(UnavailableAuthority {
                error: unavailable.error,
                group: unavailable.group.clone().map(|mut group| {
                    group.bootstrap = None;
                    group
                }),
                bootstrap_demand: None,
            })),
        }
    }

    fn static_payer(&self) -> Option<&Payer> {
        match self {
            Self::Static(payer) => Some(payer),
            _ => None,
        }
    }

    fn managed_pool(&self) -> Option<&Arc<crate::rotation::manager::ManagedPool>> {
        match self {
            Self::Managed { pool, .. } => Some(pool),
            _ => None,
        }
    }

    fn is_unsigned(&self) -> bool {
        matches!(self, Self::Unsigned)
    }
}

pub(crate) async fn capture_bootstrap_demand(
    store: &crate::rotation::store::StoreHandle,
    destination: String,
    activate: bool,
) -> Result<bool> {
    store
        .call(move |state| {
            let credited = state.has_initial_credit(&destination)?;
            if activate && !credited {
                state.activate_bootstrap_demand(&destination)?;
            }
            Ok(credited)
        })
        .await
}

#[derive(Clone)]
pub struct PaidClient {
    work: crate::server::work::Work,
    source_identity: Arc<str>,
    cover: Option<(Arc<crate::cover::Config>, crate::cover::Scope)>,
    /// Relay exchanges use common unsigned transport recovery and never recurse.
    relay_call: bool,
    document_relay: Option<Arc<crate::discovery_relay::SearchRelay>>,
    relay_purpose: crate::discovery_relay::Purpose,
    attempt_capacity: Vec<Arc<crate::network::DiscoveryCapacity>>,
    transport: crate::network::HttpPolicy,
    x402_version: Option<X402Version>,
    public_only: bool,
    timeout: Option<std::time::Duration>,
    max_response_bytes: usize,
    max_help_bytes: usize,
    authority: PayerAuthority,
    /// Fixed infrastructure payer, independent of API first-use handoff.
    metadata_payer: Option<Arc<PaidClient>>,
    /// Invocation-local advertised amount; never payment authority or learned data.
    initial_price: Option<U256>,
}
impl PaidClient {
    pub(crate) fn directory_response(&self) -> bool {
        matches!(
            self.relay_purpose,
            crate::discovery_relay::Purpose::SourceDiscovery
        )
    }

    fn check_response_completeness(
        &self,
        status: reqwest::StatusCode,
        headers: &reqwest::header::HeaderMap,
    ) -> Result<()> {
        if status == reqwest::StatusCode::PARTIAL_CONTENT
            || headers.contains_key(reqwest::header::CONTENT_RANGE)
        {
            ensure!(!self.relay_call, IncompleteResponse::Relay);
            ensure!(
                !(self.directory_response() && status.is_success()),
                IncompleteResponse::Directory
            );
        }
        Ok(())
    }

    pub(crate) fn with_initial_price(mut self, amount: Option<U256>) -> Self {
        self.initial_price = amount;
        self
    }

    pub(crate) fn managed_pool(&self) -> Option<Arc<crate::rotation::manager::ManagedPool>> {
        self.authority.managed_pool().cloned()
    }

    #[cfg(test)]
    fn unavailable_group_pool(&self) -> Option<&str> {
        match &self.authority {
            PayerAuthority::Unavailable(unavailable) => {
                unavailable.group.as_ref().map(|group| group.pool.as_str())
            }
            _ => None,
        }
    }

    pub(crate) fn with_bootstrap(
        mut self,
        pool: Arc<crate::rotation::manager::ManagedPool>,
    ) -> Self {
        if let PayerAuthority::Managed { bootstrap, .. } = &mut self.authority {
            *bootstrap = Some(pool);
        }
        self
    }

    pub(crate) fn with_bootstrap_demand(
        mut self,
        store: crate::rotation::store::StoreHandle,
        pool: String,
    ) -> Self {
        if let PayerAuthority::Unavailable(unavailable) = &mut self.authority {
            unavailable.bootstrap_demand = Some((store, pool));
        }
        self
    }

    pub(crate) fn without_bootstrap(mut self) -> Self {
        self.authority = self.authority.without_bootstrap();
        self
    }

    /// Capture one authority before dispatch; accepted work never follows handoff.
    pub(crate) async fn capture_effective(&self, activate: bool) -> Result<Self> {
        let mut client = self.clone();
        let activate = activate
            && !self.relay_call
            && matches!(
                self.relay_purpose,
                crate::discovery_relay::Purpose::ApiRequests
            );
        match &mut client.authority {
            PayerAuthority::Unavailable(unavailable) => {
                let demand = unavailable.bootstrap_demand.take();
                if let Some(group) = unavailable.group.as_mut() {
                    let bootstrap = group.bootstrap.take();
                    let activate_demand = activate && demand.is_some();
                    if bootstrap.is_some() || activate_demand {
                        let credited = capture_bootstrap_demand(
                            &group.store,
                            group.pool.clone(),
                            activate_demand,
                        )
                        .await?;
                        if !credited && let Some(bootstrap) = bootstrap {
                            group.pool = bootstrap;
                        }
                    }
                } else if activate && let Some((store, pool)) = demand {
                    capture_bootstrap_demand(&store, pool, true).await?;
                }
            }
            PayerAuthority::Managed { pool, bootstrap } => {
                if let Some(bootstrap_pool) = bootstrap.take() {
                    *pool = pool.capture_effective(&bootstrap_pool, activate).await?;
                }
            }
            PayerAuthority::Static(_) | PayerAuthority::Unsigned => {}
        }
        Ok(client)
    }

    pub(crate) fn startup_funding_pool(&self) -> Option<Self> {
        let PayerAuthority::Managed { pool, bootstrap } = &self.authority else {
            return None;
        };
        (pool.has_finite_payment_limit()
            || bootstrap
                .as_ref()
                .is_some_and(|pool| pool.has_finite_payment_limit()))
        .then(|| self.clone())
    }

    pub(crate) async fn startup_funding_ready(clients: &[Self]) -> Result<bool> {
        let pools = clients
            .iter()
            .filter_map(|client| match &client.authority {
                PayerAuthority::Managed { pool, bootstrap } => {
                    Some((pool.clone(), bootstrap.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        crate::rotation::manager::ManagedPool::startup_funding_ready(&pools).await
    }

    fn with_authority(authority: PayerAuthority) -> Self {
        Self {
            work: Default::default(),
            source_identity: Arc::from("standalone"),
            cover: None,
            relay_call: false,
            document_relay: None,
            relay_purpose: Default::default(),
            attempt_capacity: Vec::new(),
            transport: Default::default(),
            x402_version: None,
            public_only: false,
            max_response_bytes: crate::limits::RESPONSE_BYTES,
            max_help_bytes: crate::limits::HELP_BYTES,
            timeout: None,
            authority,
            metadata_payer: None,
            initial_price: None,
        }
    }

    pub fn new(payer: Payer) -> Self {
        Self::with_authority(PayerAuthority::Static(Arc::new(payer)))
    }
    pub fn managed(pool: Arc<crate::rotation::manager::ManagedPool>) -> Self {
        Self::with_authority(PayerAuthority::Managed {
            pool,
            bootstrap: None,
        })
    }
    /// Keyless qualification client. Challenges are never parsed for signing or retried.
    pub fn unsigned() -> Self {
        Self::with_authority(PayerAuthority::Unsigned)
    }
    /// Preserve the configured tool binding without any transport or signing
    /// capability when its managed connection policy is unavailable.
    pub(crate) fn unavailable(reason: crate::rotation::error::AdmissionError) -> Self {
        Self::with_authority(PayerAuthority::Unavailable(Box::new(
            UnavailableAuthority {
                error: reason,
                group: None,
                bootstrap_demand: None,
            },
        )))
    }
    pub(crate) fn with_unavailable_group(
        mut self,
        store: crate::rotation::store::StoreHandle,
        pool: String,
    ) -> Self {
        if let PayerAuthority::Unavailable(unavailable) = &mut self.authority {
            unavailable.group = Some(UnavailableGroup {
                store,
                pool,
                bootstrap: None,
            });
        }
        self
    }
    pub(crate) fn with_unavailable_bootstrap(mut self, bootstrap: &Self) -> Self {
        let bootstrap_pool = match &bootstrap.authority {
            PayerAuthority::Unavailable(unavailable) => {
                unavailable.group.as_ref().map(|group| group.pool.clone())
            }
            _ => None,
        };
        if let PayerAuthority::Unavailable(unavailable) = &mut self.authority
            && let Some(group) = unavailable.group.as_mut()
        {
            group.bootstrap = bootstrap_pool;
        }
        self
    }

    async fn report_funding_outage(
        &self,
        rejected: Vec<String>,
        trigger: crate::rotation::store::HealthTrigger,
    ) {
        if crate::qualification::active() {
            return;
        }
        match &self.authority {
            PayerAuthority::Managed { pool, .. } => {
                pool.report_funding_outage(rejected, trigger).await;
            }
            PayerAuthority::Unavailable(unavailable) => {
                if let Some(group) = &unavailable.group {
                    let pool = group.pool.clone();
                    let _ = group
                        .store
                        .call(move |s| s.report_group_health(&pool, &rejected, trigger))
                        .await;
                }
            }
            _ => {}
        }
    }

    fn require_available(&self) -> Result<()> {
        if let PayerAuthority::Unavailable(unavailable) = &self.authority {
            return Err(unavailable.error.into());
        }
        Ok(())
    }
    pub(crate) async fn discovery_changes(&self) -> Result<Vec<Arc<tokio::sync::Notify>>> {
        self.require_available()?;
        let mut changes = Vec::new();
        if let PayerAuthority::Managed { pool, bootstrap } = &self.authority {
            changes.push(pool.discovery_changes().await?);
            if let Some(pool) = bootstrap {
                changes.push(pool.discovery_changes().await?);
            }
        }
        Ok(changes)
    }
    pub(crate) async fn discovery_requires_creation(&self) -> Result<bool> {
        let client = self.capture_effective(false).await?;
        match client.authority.managed_pool() {
            Some(pool) => pool.discovery_requires_creation().await,
            None => Ok(false),
        }
    }
    pub(crate) async fn discovery_funding_obstruction(
        &self,
        funding_stopped: bool,
    ) -> Result<Option<&'static str>> {
        let client = self.capture_effective(false).await?;
        match client.authority.managed_pool() {
            Some(pool) => pool.discovery_funding_obstruction(funding_stopped).await,
            None => Ok(None),
        }
    }
    pub(crate) async fn discovery_ready(&self) -> Result<bool> {
        self.require_available()?;
        let client = self.capture_effective(false).await?;
        match &client.authority {
            PayerAuthority::Managed { pool, .. } => pool.discovery_ready().await,
            PayerAuthority::Static(_) => Ok(true),
            PayerAuthority::Unsigned | PayerAuthority::Unavailable(_) => {
                anyhow::bail!("discovery relay requires a payer")
            }
        }
    }
    pub fn with_cover(
        mut self,
        config: Option<crate::cover::Config>,
        scope: crate::cover::Scope,
    ) -> Self {
        if let (Some(config), Some(_)) = (config, &crate::network::global().cover) {
            self.cover = Some((Arc::new(config), scope));
        }
        self
    }
    /// Trusted runtime identity, separate from reusable provider tool metadata.
    pub(crate) fn with_source_identity(mut self, source: &str) -> Self {
        self.source_identity = Arc::from(source);
        self
    }
    pub(crate) fn for_relay(mut self) -> Self {
        self.initial_price = None;
        self.relay_call = true;
        self.document_relay = None;
        self
    }
    /// Existing acquisition gates apply to active attempts, never retry delays.
    pub(crate) fn with_attempt_capacity(
        mut self,
        capacity: &[Arc<crate::network::DiscoveryCapacity>],
    ) -> Self {
        self.attempt_capacity = capacity.to_vec();
        self
    }
    async fn acquire_attempt_capacity(
        &self,
        transport: &crate::network::HttpTransport,
    ) -> Result<Vec<crate::network::DiscoveryPermit>> {
        let mut permits = Vec::new();
        for gate in &self.attempt_capacity {
            if let Some(permit) = gate
                .acquire(transport)
                .await
                .context("relay acquisition capacity closed")?
            {
                permits.push(permit);
            }
        }
        Ok(permits)
    }
    pub fn with_transport(mut self, transport: crate::network::HttpPolicy) -> Self {
        self.transport = transport;
        self
    }
    pub fn transport(&self) -> crate::network::HttpPolicy {
        self.transport
    }
    pub fn with_x402_version(mut self, version: Option<X402Version>) -> Self {
        self.x402_version = version;
        self
    }
    pub(crate) fn x402_version(&self) -> Option<X402Version> {
        self.x402_version
    }
    /// Override HTTP read inactivity. None inherits the network setting.
    pub fn with_timeout(mut self, timeout: impl Into<Option<std::time::Duration>>) -> Self {
        self.timeout = timeout.into();
        self
    }
    pub fn with_download_limits(mut self, response: usize, help: usize) -> Self {
        self.max_response_bytes = response;
        self.max_help_bytes = help;
        self
    }
    pub fn max_help_bytes(&self) -> usize {
        self.max_help_bytes
    }
    /// Pin an existing wallet's isolation identity for unsigned documentation probes.
    /// This selects no spending authority and never prepares or funds a wallet.
    pub(crate) async fn documentation_identity(&self) -> Result<crate::network::IsolationId> {
        self.require_available()?;
        let client = self.capture_effective(false).await?;
        let address = match &client.authority {
            PayerAuthority::Managed { pool, .. } => pool.documentation_address().await?,
            PayerAuthority::Static(payer) => payer.address.clone(),
            PayerAuthority::Unsigned | PayerAuthority::Unavailable(_) => {
                anyhow::bail!("documentation wallet unavailable")
            }
        };
        crate::network::IsolationId::evm(&address)
    }

    pub fn public_destinations(mut self) -> Self {
        self.public_only = true;
        self
    }
    #[cfg(test)]
    pub(crate) fn shares_profile_with(&self, other: &Self) -> bool {
        match (&self.authority, &other.authority) {
            (PayerAuthority::Static(a), PayerAuthority::Static(b)) => Arc::ptr_eq(a, b),
            (PayerAuthority::Managed { pool: a, .. }, PayerAuthority::Managed { pool: b, .. }) => {
                Arc::ptr_eq(a, b)
            }
            _ => false,
        }
    }
    pub fn timeout(&self) -> Option<std::time::Duration> {
        self.timeout
    }
    pub async fn execute(&self, route: RoutedRequest) -> Result<String> {
        self.execute_finished(
            route,
            Default::default(),
            &SubmissionProgress::default(),
            None,
            false,
            |output, _status, _phase| {
                let text = output.render(None, &Default::default())?.into_text()?;
                Ok((text, true))
            },
        )
        .await
        .map_err(CallFailure::into_diagnostic)
    }
    pub async fn execute_response(
        &self,
        route: RoutedRequest,
    ) -> Result<crate::output::HttpOutput> {
        self.execute_response_observed(route, &SubmissionProgress::default())
            .await
    }
    pub(crate) async fn execute_response_observed(
        &self,
        route: RoutedRequest,
        progress: &SubmissionProgress,
    ) -> Result<crate::output::HttpOutput> {
        self.execute_response_scoped(route, progress, None).await
    }
    /// Stop accepting calls and cancel between-attempt Retry-After sleeps.
    pub(crate) fn close_admission(&self) {
        self.work.close();
    }
    /// Stop accepting calls and wait for already accepted response/output work.
    /// Clones share the same lifecycle; cancellation of a waiter does not stop it.
    pub async fn drain(&self) {
        self.work.drain().await;
    }
    /// Retain an encompassing payment workflow through its outcome publication.
    /// Nested payment execution reuses this accepted-work owner.
    pub(crate) fn run_owned<T: Send + 'static>(
        &self,
        work: impl std::future::Future<Output = T> + Send + 'static,
    ) -> impl std::future::Future<Output = Result<T>> + Send + '_ {
        ownership::run(&self.work, work)
    }
    #[cfg(test)]
    pub(crate) async fn execute_rendered_scoped(
        &self,
        route: RoutedRequest,
        operation: Option<crate::pricing::runtime::OperationKey>,
        mapping: Option<&crate::output::ResponseMapping>,
        limits: &crate::output::ImageLimits,
    ) -> Result<crate::output::ToolOutput> {
        self.execute_rendered_refresh(route, operation, mapping, limits, None)
            .await
    }
    pub(crate) async fn execute_rendered_refresh(
        &self,
        route: RoutedRequest,
        operation: Option<crate::pricing::runtime::OperationKey>,
        mapping: Option<&crate::output::ResponseMapping>,
        limits: &crate::output::ImageLimits,
        refresh: Option<Arc<crate::catalog_refresh::Binding>>,
    ) -> Result<crate::output::ToolOutput> {
        let mapping = mapping.cloned();
        let limits = limits.clone();
        self.execute_finished_refresh(
            route,
            Default::default(),
            &SubmissionProgress::default(),
            operation,
            true,
            refresh,
            move |output, _status, _phase| Ok((output.render(mapping.as_ref(), &limits)?, true)),
        )
        .await
        .map_err(CallFailure::into_diagnostic)
    }
    pub(crate) async fn execute_response_scoped(
        &self,
        route: RoutedRequest,
        progress: &SubmissionProgress,
        operation: Option<crate::pricing::runtime::OperationKey>,
    ) -> Result<crate::output::HttpOutput> {
        self.execute_response_scoped_status(route, progress, operation)
            .await
            .map(|(output, _status, _phase)| output)
            .map_err(CallFailure::into_diagnostic)
    }
    pub(crate) async fn execute_relay(
        &self,
        route: RoutedRequest,
        progress: &SubmissionProgress,
    ) -> std::result::Result<
        (
            crate::output::HttpOutput,
            Option<reqwest::StatusCode>,
            Phase,
        ),
        error::ExchangeError,
    > {
        self.execute_response_scoped_status(route, progress, None)
            .await
            .map_err(|failure| failure.facts)
    }

    async fn execute_response_scoped_status(
        &self,
        route: RoutedRequest,
        progress: &SubmissionProgress,
        operation: Option<crate::pricing::runtime::OperationKey>,
    ) -> CallResult<(
        crate::output::HttpOutput,
        Option<reqwest::StatusCode>,
        Phase,
    )> {
        self.execute_finished(
            route,
            Default::default(),
            progress,
            operation,
            false,
            |output, facts, phase| {
                let valid = output.is_valid_unmapped();
                Ok((
                    (output, facts.and_then(|facts| facts.provider), phase),
                    valid,
                ))
            },
        )
        .await
    }
    /// Manual raw input has no registered operation or managed-auth reference.
    pub(crate) async fn execute_manual_raw(
        &self,
        route: RoutedRequest,
        headers: crate::discovery::raw::ManualRawHeaders,
    ) -> Result<crate::output::ToolOutput> {
        ensure!(
            route.headers.is_empty(),
            "manual and routed headers cannot be combined"
        );
        self.execute_finished(
            route,
            headers,
            &SubmissionProgress::default(),
            None,
            true,
            |output, _status, _phase| Ok((output.render(None, &Default::default())?, true)),
        )
        .await
        .map_err(CallFailure::into_diagnostic)
    }

    async fn execute_finished<T: Send + 'static>(
        &self,
        route: RoutedRequest,
        headers: crate::discovery::raw::ManualRawHeaders,
        progress: &SubmissionProgress,
        operation: Option<crate::pricing::runtime::OperationKey>,
        activate: bool,
        finish: impl FnOnce(
            crate::output::HttpOutput,
            Option<ResponseFacts>,
            Phase,
        ) -> Result<(T, bool)>
        + Send
        + 'static,
    ) -> CallResult<T> {
        self.execute_finished_refresh(route, headers, progress, operation, activate, None, finish)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_finished_refresh<T: Send + 'static>(
        &self,
        route: RoutedRequest,
        headers: crate::discovery::raw::ManualRawHeaders,
        progress: &SubmissionProgress,
        operation: Option<crate::pricing::runtime::OperationKey>,
        activate: bool,
        refresh: Option<Arc<crate::catalog_refresh::Binding>>,
        finish: impl FnOnce(
            crate::output::HttpOutput,
            Option<ResponseFacts>,
            Phase,
        ) -> Result<(T, bool)>
        + Send
        + 'static,
    ) -> CallResult<T> {
        let client = self.clone();
        let progress = progress.clone();
        let span = diagnostics::span(&self.source_identity, &route.method);
        let method = MethodRetryPolicy::for_method(&route.method, headers.is_private());
        self.run_owned(
            diagnostics::scope(async move {
                let mut attempt = progress.attempt();
                let mut observed_price = None;
                let mut final_facts = None;
                let mut admitted = false;
                let result = async {
                    if let Some(binding) = &refresh {
                        binding.check()?;
                    }
                    admitted = true;
                    let mut request = build_request(route)?;
                    let padding = client.cover.as_ref().and_then(|(config, _)| {
                        config
                            .padding
                            .as_ref()
                            .filter(|padding| padding.on_api_requests)
                            .map(|padding| padding.header_name.as_str())
                    });
                    headers.apply(&mut request)?;
                    reserve_runtime_headers(&mut request, padding)?;
                    let effective = client.capture_effective(activate).await?;
                    effective
                        .execute_response_owned(
                            request,
                            method,
                            &mut attempt,
                            operation,
                            &mut observed_price,
                        )
                        .await
                }
                .await
                .and_then(|(mut output, unsigned_promotion, status)| {
                    final_facts = status;
                    output.observed_price = observed_price;
                    diagnostics::stage("output_conversion");
                    let (output, valid) =
                        finish(output, status, attempt.phase).map_err(|error| match status {
                            Some(facts) => error.context(facts),
                            None => error,
                        })?;
                    if valid && let Some((selected, transport)) = unsigned_promotion {
                        crate::network::global().promote_http(&selected, &transport);
                    }
                    Ok(output)
                });
                let result = result.map_err(|mut failure| {
                    if let Some(price) = observed_price {
                        failure.diagnostic = price.attach(failure.diagnostic);
                    }
                    failure.finish(&attempt, method, client.relay_call)
                });
                if admitted && let Some(binding) = &refresh {
                    binding.observe(
                        final_facts,
                        result.as_ref().err().map(|failure| &failure.facts),
                    );
                }
                diagnostics::finish_call(&result, &progress, client.relay_call);
                result
            })
            .instrument(span),
        )
        .await?
    }
}

struct ManagedRetryState<'a> {
    pool: &'a crate::rotation::manager::ManagedPool,
    through: i64,
    attempted: Vec<String>,
    rejected: Vec<String>,
}

impl PaidClient {
    async fn fallback_after_insufficient_funds(
        &self,
        retry: &mut ManagedRetryState<'_>,
        failed: String,
        status: reqwest::StatusCode,
        cost: alloy_primitives::U256,
        policy: &ChallengePolicy<'_>,
    ) -> CallResult<crate::rotation::manager::PaymentCandidateHandle> {
        use crate::rotation::store::HealthTrigger;
        // Retain this rejection only on local exits before the next exchange.
        let rejected = ResponseFacts {
            insufficient_funds: true,
            ..ResponseFacts::provider(status)
        };
        retry.rejected.push(failed.clone());
        let _ = retry.pool.note_insufficient(failed.clone()).await;
        if !policy.method.can_retry_with_another_payer() {
            self.report_funding_outage(retry.rejected.clone(), HealthTrigger::Exhausted)
                .await;
            if !policy.method.unrestricted {
                return Err(CallFailure::refused(rejected));
            }
            return Err(anyhow::anyhow!(
                "insufficient_funds: this method cannot be retried after signing"
            )
            .context(rejected)
            .into());
        }
        retry.attempted.push(failed);
        let next = retry
            .pool
            .next_candidate(Some(cost), retry.through, &retry.attempted)
            .await
            .context(rejected)?;
        let Some(next) = next else {
            self.report_funding_outage(retry.rejected.clone(), HealthTrigger::Exhausted)
                .await;
            return Err(anyhow::anyhow!(
                "insufficient_funds: captured eligible wallets exhausted; earlier authorizations may still charge or execute"
            )
            .context(rejected).into());
        };
        Ok(next)
    }

    async fn fallback_after_damaged_signer(
        &self,
        retry: &mut ManagedRetryState<'_>,
        failed_wallet: String,
        error: CallFailure,
        method: MethodRetryPolicy,
        observed_price: Option<&crate::output::ObservedPrice>,
        challenge_facts: ResponseFacts,
    ) -> CallResult<crate::rotation::manager::PaymentCandidateHandle> {
        use crate::rotation::store::HealthTrigger;
        let error::Cause::Signer(reason) = error.facts.cause else {
            return Err(error);
        };
        if !method.can_retry_with_another_payer() {
            self.report_funding_outage(retry.rejected.clone(), HealthTrigger::DamagedSigner)
                .await;
            return Err(if method.unrestricted {
                error
            } else {
                error.private_handoff()
            });
        }
        retry.attempted.push(failed_wallet.clone());
        let next = retry
            .pool
            .next_candidate(
                observed_price.map(|price| price.amount),
                retry.through,
                &retry.attempted,
            )
            .await
            .context(challenge_facts)?;
        let Some(next) = next else {
            self.report_funding_outage(retry.rejected.clone(), HealthTrigger::DamagedSigner)
                .await;
            return Err(error);
        };
        retry.pool.notify_funding_changes();
        tracing::debug!(
            category = "damaged_payment_signer",
            reason = reason.reason(),
            wallet_id = %failed_wallet,
            "Could not load the wallet signer. Trying another eligible wallet"
        );
        Ok(next)
    }
}

enum ChallengeOutcome {
    Retry {
        candidate: crate::rotation::manager::PaymentCandidateHandle,
        paid_submission: bool,
        extensions_omitted: bool,
    },
    Paid {
        response: reqwest::Response,
        extensions_omitted: bool,
    },
}

struct ChallengeStage {
    selected: Arc<crate::network::HttpTransport>,
    transport: Arc<crate::network::HttpTransport>,
    retry: reqwest::Request,
    response: UnsignedResponse,
    receipt: Option<crate::pricing::runtime::Receipt>,
}

struct ChallengePolicy<'a> {
    method: MethodRetryPolicy,
    unsigned_only: bool,
    progress: &'a mut Attempt,
    operation: Option<crate::pricing::runtime::OperationKey>,
    observed_price: &'a mut Option<crate::output::ObservedPrice>,
}

impl PaidClient {
    async fn handle_challenge(
        &self,
        stage: ChallengeStage,
        cover: Option<&mut crate::cover::runtime::Call>,
        attempt_capacity: &mut Vec<crate::network::DiscoveryPermit>,
        retry_state: Option<&mut ManagedRetryState<'_>>,
        candidate: Option<crate::rotation::manager::PaymentCandidateHandle>,
        mut policy: ChallengePolicy<'_>,
    ) -> CallResult<ChallengeOutcome> {
        diagnostics::stage("challenge_preparation");
        if policy.unsigned_only {
            let facts = ResponseFacts::provider(stage.response.status());
            crate::qualification::record_challenge(stage.response.headers())
                .await
                .context(facts)?;
            tracing::warn!(
                code = "qualification_payment_denied",
                "unsigned qualification case refused HTTP 402; no payment signed or retried"
            );
            return Err(anyhow::anyhow!("qualification_payment_denied: unsigned-only mode; HTTP 402 received; no payment signed or retried").context(facts).into());
        }
        let challenge_facts = ResponseFacts::provider(stage.response.status());
        let original_headers = stage.response.headers().clone();
        let bounded = match stage.response {
            UnsignedResponse::Streaming(response) => {
                bound_challenge(response, self.max_response_bytes, self.x402_version).await
            }
            UnsignedResponse::Buffered { headers, bytes, .. } => {
                challenge::bound_challenge_parts(headers, &bytes, self.x402_version)
            }
        };
        crate::qualification::record_challenge(
            bounded
                .as_ref()
                .map_or(&original_headers, |response| response.headers()),
        )
        .await
        .context(challenge_facts)?;
        let response = bounded.context(challenge_facts)?;
        // The unsigned response is complete. The signed attempt gets its
        // own permits; no acquisition slot spans retry/handoff delays.
        attempt_capacity.clear();
        *attempt_capacity = self
            .acquire_attempt_capacity(&stage.transport)
            .await
            .context(challenge_facts)?;
        let Some(pool) = self.authority.managed_pool() else {
            let response = static_payment(
                self.authority.static_payer(),
                &stage.selected,
                &stage.transport,
                stage.retry,
                response,
                cover.as_deref(),
                policy.progress,
            )
            .await?;
            return Ok(ChallengeOutcome::Paid {
                response,
                extensions_omitted: false,
            });
        };
        let retry_state = retry_state.expect("managed retry state");
        let candidate = candidate.expect("managed candidate");
        let failed_wallet = candidate.wallet.clone();
        match pool
            .pay_with_cover_observed(
                &stage.transport.client,
                candidate,
                stage.retry,
                response,
                cover.as_deref(),
                crate::rotation::manager::AdmissionObservation {
                    observed_price: Some(&mut *policy.observed_price),
                    progress: policy.progress,
                    hint: policy.operation.take().zip(stage.receipt),
                    promotion: Some((&stage.selected, &stage.transport)),
                    through: retry_state.through,
                    attempted: &retry_state.attempted,
                },
            )
            .await
        {
            Ok(crate::rotation::manager::PaymentOutcome::Signed(paid, omitted, cost)) => {
                if paid.status() == reqwest::StatusCode::PAYMENT_REQUIRED
                    && insufficient_funds(paid.headers())
                {
                    let status = paid.status();
                    let version = paid.version();
                    // Structured headers classify this failure. Its
                    // unused body must not delay or veto fallback.
                    drop(paid);
                    attempt_capacity.clear();
                    if let Some(call) = cover {
                        call.protocol(version);
                        call.rejected_padding(status);
                        call.response_headers();
                        call.complete();
                    }
                    let next = self
                        .fallback_after_insufficient_funds(
                            retry_state,
                            failed_wallet,
                            status,
                            cost,
                            &policy,
                        )
                        .await?;
                    return Ok(ChallengeOutcome::Retry {
                        candidate: next,
                        paid_submission: true,
                        extensions_omitted: omitted,
                    });
                }
                Ok(ChallengeOutcome::Paid {
                    response: paid,
                    extensions_omitted: omitted,
                })
            }
            Ok(crate::rotation::manager::PaymentOutcome::Handoff(next)) => {
                if !policy.method.unrestricted {
                    return Err(CallFailure::refused(challenge_facts));
                }
                retry_state.attempted.push(failed_wallet);
                Ok(ChallengeOutcome::Retry {
                    candidate: next,
                    paid_submission: false,
                    extensions_omitted: false,
                })
            }
            Err(error) => {
                attempt_capacity.clear();
                let next = self
                    .fallback_after_damaged_signer(
                        retry_state,
                        failed_wallet,
                        error.into(),
                        policy.method,
                        policy.observed_price.as_ref(),
                        challenge_facts,
                    )
                    .await?;
                Ok(ChallengeOutcome::Retry {
                    candidate: next,
                    paid_submission: false,
                    extensions_omitted: false,
                })
            }
        }
    }

    async fn execute_response_owned(
        &self,
        request: reqwest::Request,
        method: MethodRetryPolicy,
        attempt: &mut Attempt,
        operation: Option<crate::pricing::runtime::OperationKey>,
        observed_price: &mut Option<crate::output::ObservedPrice>,
    ) -> CallResult<(
        crate::output::HttpOutput,
        Option<(
            Arc<crate::network::HttpTransport>,
            Arc<crate::network::HttpTransport>,
        )>,
        Option<ResponseFacts>,
    )> {
        use crate::rotation::store::HealthTrigger;

        if let Err(error) = self.require_available() {
            self.report_funding_outage(Vec::new(), HealthTrigger::Exhausted)
                .await;
            return Err(error.into());
        }
        let unsigned_only = self.authority.is_unsigned() || crate::qualification::unsigned_case();
        let managed = self.authority.managed_pool();
        let through = match managed {
            Some(pool) if !unsigned_only => pool.inventory_boundary().await?,
            _ => 0,
        };
        let mut retry_state = managed
            .filter(|_| !unsigned_only)
            .map(|pool| ManagedRetryState {
                pool,
                through,
                attempted: Vec::new(),
                rejected: Vec::new(),
            });
        let mut paid_submission = false;
        let mut extensions_omitted = false;
        // Each new payer must get its own challenge on its own transport.
        let mut candidate = match managed {
            Some(pool) if !unsigned_only => {
                let candidate = pool
                    .next_candidate(
                        operation
                            .as_ref()
                            .and_then(|key| key.get())
                            .or(self.initial_price),
                        through,
                        &[],
                    )
                    .await?;
                let Some(candidate) = candidate else {
                    self.report_funding_outage(Vec::new(), HealthTrigger::Exhausted)
                        .await;
                    return Err(anyhow::Error::new(
                        crate::rotation::error::AdmissionError::WalletNotReady(
                            "no eligible payment identity",
                        ),
                    )
                    .into());
                };
                Some(candidate)
            }
            _ => None,
        };
        let mut destination_rejected = false;
        let (response, mut cover, unsigned_promotion, _attempt_capacity) = loop {
            attempt.phase = Phase::Unsigned;
            let progress = &attempt.progress;
            let stage = self
                .unsigned_stage(&request, method, unsigned_only, candidate.as_ref())
                .await;
            let UnsignedStage {
                selected,
                transport,
                mut response,
                retry,
                receipt,
                mut cover,
                mut attempt_capacity,
            } = match stage {
                Ok(stage) => stage,
                Err(failure) => {
                    if !method.unrestricted {
                        return Err(failure.error.into());
                    }
                    return self
                        .relay_after_unsigned_failure(failure, &request, progress, unsigned_only)
                        .await
                        .map(|(output, facts)| (output, None, facts))
                        .map_err(Into::into);
                }
            };
            match self.relay_for_response(&request, method, unsigned_only, progress, &response) {
                Ok(Some(plan)) => {
                    let delay =
                        crate::network::parse_retry_after(response.status(), response.headers())
                            .map(crate::network::RetryAfter::after);
                    drop((response, cover, attempt_capacity));
                    return plan
                        .acquire(progress, &self.attempt_capacity, delay)
                        .await
                        .map(|(output, facts)| (output, None, facts))
                        .map_err(Into::into);
                }
                Err(error) => {
                    destination_rejected = crate::discovery_relay::api::rejects_destination(&error)
                }
                Ok(None) => {}
            }
            let mut stage_paid = false;
            if response.status() == reqwest::StatusCode::PAYMENT_REQUIRED {
                match self
                    .handle_challenge(
                        ChallengeStage {
                            selected: selected.clone(),
                            transport: transport.clone(),
                            retry,
                            response,
                            receipt,
                        },
                        cover.as_mut(),
                        &mut attempt_capacity,
                        retry_state.as_mut(),
                        candidate.clone(),
                        ChallengePolicy {
                            method,
                            unsigned_only,
                            progress: attempt,
                            operation: operation.clone(),
                            observed_price,
                        },
                    )
                    .await?
                {
                    ChallengeOutcome::Retry {
                        candidate: next,
                        paid_submission: paid,
                        extensions_omitted: omitted,
                    } => {
                        paid_submission |= paid;
                        extensions_omitted |= omitted;
                        candidate = Some(next);
                        continue;
                    }
                    ChallengeOutcome::Paid {
                        response: paid,
                        extensions_omitted: omitted,
                    } => {
                        extensions_omitted |= omitted;
                        paid_submission = true;
                        stage_paid = true;
                        response = UnsignedResponse::Streaming(paid);
                    }
                }
            }
            crate::network::log_http_version(response.version(), "payment_result");
            diagnostics::response_parts(response.status(), response.headers());
            if let Some(c) = &cover {
                c.protocol(response.version());
                c.rejected_padding(response.status());
            }
            if let Some(call) = &mut cover {
                call.response_headers();
            }
            if stage_paid {
                self.check_response_completeness(response.status(), response.headers())
                    .context(ResponseFacts::provider(response.status()))?;
            }
            break (
                response,
                cover,
                (!stage_paid).then_some((selected, transport)),
                attempt_capacity,
            );
        };
        diagnostics::stage("response_body");
        let status = response.status();
        let facts = ResponseFacts {
            unsigned_target: !self.relay_call && unsigned_promotion.is_some(),
            destination_rejected,
            ..ResponseFacts::provider(status)
        };
        let result = self
            .response_output(
                response,
                paid_submission,
                request.method() == reqwest::Method::HEAD,
            )
            .await
            .map_err(|error| {
                let facts = ResponseFacts {
                    unsigned_target: facts.unsigned_target,
                    destination_rejected,
                    ..ResponseFacts::from_error(&error).unwrap_or(facts)
                };
                error.context(facts)
            });
        if let Some(call) = &mut cover
            && result.is_ok()
        {
            call.complete();
        }
        let result = result.map(|output| (output, unsigned_promotion, Some(facts)));
        (if extensions_omitted {
            result.context(crate::rotation::manager::OMITTED_EXTENSIONS)
        } else {
            result
        })
        .map_err(Into::into)
    }

    fn relay_for_response(
        &self,
        request: &reqwest::Request,
        method: MethodRetryPolicy,
        unsigned_only: bool,
        progress: &SubmissionProgress,
        response: &UnsignedResponse,
    ) -> Result<Option<crate::discovery_relay::api::PreparedApi>> {
        if method.can_retry_with_another_payer()
            && !self.relay_call
            && !unsigned_only
            && !progress.possible()
            && crate::network::acquisition::blocking_status(response.status().as_u16())
        {
            return crate::discovery_relay::api::prepare(self, request);
        }
        Ok(None)
    }

    /// A failed unsigned phase can hand off without entering target signing.
    /// Captured payer and whole-call liability stay together at this boundary.
    async fn relay_after_unsigned_failure(
        &self,
        failure: crate::network::acquisition::Failure,
        request: &reqwest::Request,
        progress: &SubmissionProgress,
        unsigned_only: bool,
    ) -> Result<(crate::output::HttpOutput, Option<ResponseFacts>)> {
        if self.relay_call {
            return Err(failure.into());
        }
        // An earlier signed wallet remains chargeable, even on a later wallet's
        // unsigned failure. Qualification's unsigned-only mode grants no fee.
        // A transport failure while reading the final origin challenge does
        // not authorize a relay fee, even after unsigned Tor retries.
        if unsigned_only
            || progress.possible()
            || ResponseFacts::from_error(&failure.error)
                .is_some_and(|facts| facts.provider == Some(reqwest::StatusCode::PAYMENT_REQUIRED))
        {
            return Err(failure.error);
        }
        crate::discovery_relay::api::fallback(
            self,
            request,
            failure,
            progress,
            &self.attempt_capacity,
        )
        .await
    }

    async fn unsigned_stage(
        &self,
        request: &reqwest::Request,
        method: MethodRetryPolicy,
        unsigned_only: bool,
        candidate: Option<&crate::rotation::manager::PaymentCandidateHandle>,
    ) -> std::result::Result<UnsignedStage, crate::network::acquisition::Failure> {
        use crate::network::acquisition::{self, Failure};
        let identity = if unsigned_only {
            crate::network::IsolationId::discovery(request.url().as_str())
        } else {
            let address = candidate
                .map(|c| c.address.as_str())
                .or_else(|| self.authority.static_payer().map(|p| p.address.as_str()))
                .context("network_identity_missing: payer")
                .map_err(Failure::local)?;
            crate::network::IsolationId::evm(address)
        }
        .map_err(Failure::local)?;
        let factory = crate::network::global();
        diagnostics::stage("transport_selection");
        let selected = factory
            .http_participating(
                &identity,
                request.url().as_str(),
                self.timeout,
                self.public_only,
                self.transport,
            )
            .map_err(Failure::local)?;
        let participating_tor = factory.policy.mode == crate::network::Mode::Tor;
        // Manual writes can act without a payment gate. Only their TLS setup
        // failures retain ordinary recovery; never retry their status/body.
        let runtime_relay = method.can_retry_with_another_payer() && self.request_relay().is_some();
        let common_transport = self.relay_call || method.unsigned_replay;
        let collect_unsigned = (runtime_relay || (participating_tor && common_transport))
            .then_some((self.max_response_bytes, unsigned_only));
        let acquired = acquisition::run(
            factory,
            selected.clone(),
            false,
            |transport, attempt, max_attempts| async move {
                diagnostics::stage("transport_selection");
                let mut cover = self.begin_cover(&transport).await;
                diagnostics::unsigned_attempt(attempt, max_attempts);
                diagnostics::stage("unsigned_request");
                let attempt_capacity = self
                    .acquire_attempt_capacity(&transport)
                    .await
                    .map_err(Failure::local)?;
                // A claim may expire while waiting for transport or capacity.
                // Check current authority at every new unsigned dispatch.
                crate::qualification::check_retry_authority()
                    .await
                    .map_err(Failure::local)?;
                let (response, retry, receipt) =
                    unsigned_response(&transport, request, cover.as_mut(), self, collect_unsigned)
                        .await
                        .map_err(|error| error::unsigned_failure(error, common_transport))?;
                let status = response.status();
                let relay_rejected = self.relay_call
                    && !status.is_success()
                    && status != reqwest::StatusCode::PAYMENT_REQUIRED;
                if relay_rejected
                    || (participating_tor
                        && method.unsigned_replay
                        && (attempt < max_attempts || !runtime_relay)
                        && crate::network::eligible_retry_status(status))
                {
                    let error = HttpFailure {
                        status,
                        provider_failure: None,
                        detail: if participating_tor {
                            "unsigned Tor isolation attempts exhausted"
                        } else {
                            "unsigned HTTP rejection"
                        }
                        .into(),
                    };
                    let facts = ResponseFacts {
                        unsigned_target: !self.relay_call,
                        ..ResponseFacts::provider(status)
                    };
                    let mut failure =
                        Failure::status(facts.attach(error.into()), status, response.headers());
                    // A service rejection can advance the configured relay list.
                    failure.fallback |= relay_rejected;
                    drop(response);
                    drop(cover);
                    drop(attempt_capacity);
                    if attempt < max_attempts && failure.retry_after.is_some() {
                        crate::qualification::check_retry_authority()
                            .await
                            .map_err(Failure::local)?;
                    }
                    return Err(failure);
                }
                Ok((response, retry, receipt, cover, attempt_capacity))
            },
        )
        .await?;
        let (response, retry, receipt, cover, attempt_capacity) = acquired.value;
        Ok(UnsignedStage {
            selected,
            transport: acquired.current,
            response,
            retry,
            receipt,
            cover,
            attempt_capacity,
        })
    }

    async fn begin_cover(
        &self,
        transport: &crate::network::HttpTransport,
    ) -> Option<crate::cover::runtime::Call> {
        let (config, scope) = self.cover.as_ref()?;
        let engine = crate::network::global().cover.as_ref()?;
        let owner = crate::cover::registry::Owner::from_transport(transport);
        let call = match engine.begin(
            owner,
            config.clone(),
            scope.clone(),
            transport.client.clone(),
        ) {
            Ok(call) => call,
            Err(error) => {
                let (level, reason) = diagnostics::cover_admission(&error);
                match level {
                    tracing::Level::WARN => {
                        tracing::warn!(listener = %scope.listener, source = %scope.source, reason, "Optional cover traffic could not start because its process capacity is full; the API call will continue")
                    }
                    tracing::Level::DEBUG => {
                        tracing::debug!(listener = %scope.listener, source = %scope.source, reason, "Optional cover traffic is stopping or cleaning up; the API call will continue")
                    }
                    _ => {
                        tracing::info!(listener = %scope.listener, source = %scope.source, reason, "Optional cover traffic could not start with this configuration; the API call will continue")
                    }
                }
                return None;
            }
        };
        call.prioritize().await;
        Some(call)
    }

    async fn response_output(
        &self,
        response: UnsignedResponse,
        paid_submission: bool,
        head: bool,
    ) -> Result<crate::output::HttpOutput> {
        diagnostics::response_parts(response.status(), response.headers());
        let status = response.status();
        let mime_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap().trim().to_ascii_lowercase());
        let mut challenges = response.headers().get_all("payment-required").iter();
        let detail = challenges
            .next()
            .filter(|_| challenges.next().is_none())
            .and_then(|h| challenge::decode_header(h.as_bytes()).ok().map(|c| c.view))
            .and_then(|v| v.get("error").cloned());
        let facts = ResponseFacts {
            insufficient_funds: status == reqwest::StatusCode::PAYMENT_REQUIRED
                && insufficient_funds(response.headers()),
            ..ResponseFacts::provider(status)
        };
        let payment_error = (!status.is_success())
            .then(|| diagnostics::payment_response_error(response.headers()))
            .flatten();
        let bytes = response
            .into_bytes(self.max_response_bytes, "API response", "max_response_bytes")
            .await
            .map_err(|error| if paid_submission {
                error.context("API response unavailable; a payment may already have settled. Do not automatically retry a paid request")
            } else { error })
            .context(facts)?;
        if !status.is_success() {
            let body = String::from_utf8_lossy(&bytes);
            let mut detail = format!("{} {body}", detail.unwrap_or(Value::Null));
            if let Some(payment_error) = payment_error {
                detail = format!(
                    "{detail}; provider-reported payment error (settlement unverified): {payment_error}"
                );
            }
            return Err(anyhow::Error::new(HttpFailure {
                status,
                provider_failure: diagnostics::response_body(&bytes),
                detail,
            })
            .context(facts));
        }
        Ok(crate::output::HttpOutput {
            observed_price: None,
            advisories: vec![],
            bytes,
            mime_type: if head {
                Some("text/plain".into())
            } else {
                mime_type
            },
            paid_submission,
            relay_payment_may_have_occurred: false,
        })
    }
}

enum UnsignedResponse {
    Streaming(reqwest::Response),
    Buffered {
        status: reqwest::StatusCode,
        version: reqwest::Version,
        headers: reqwest::header::HeaderMap,
        bytes: Vec<u8>,
    },
}

impl UnsignedResponse {
    fn status(&self) -> reqwest::StatusCode {
        match self {
            Self::Streaming(response) => response.status(),
            Self::Buffered { status, .. } => *status,
        }
    }

    fn version(&self) -> reqwest::Version {
        match self {
            Self::Streaming(response) => response.version(),
            Self::Buffered { version, .. } => *version,
        }
    }

    fn headers(&self) -> &reqwest::header::HeaderMap {
        match self {
            Self::Streaming(response) => response.headers(),
            Self::Buffered { headers, .. } => headers,
        }
    }

    async fn into_bytes(
        self,
        limit: usize,
        kind: &'static str,
        setting: &'static str,
    ) -> Result<Vec<u8>> {
        match self {
            Self::Streaming(response) => crate::limits::read(response, limit, kind, setting).await,
            Self::Buffered { bytes, .. } => Ok(bytes),
        }
    }
}

// Capture receipt time before challenge handling, and release unsigned padding
// before recording response protocol observations.
async fn unsigned_response(
    transport: &crate::network::HttpTransport,
    request: &reqwest::Request,
    mut cover: Option<&mut crate::cover::runtime::Call>,
    client: &PaidClient,
    collect_unsigned: Option<(usize, bool)>,
) -> Result<(
    UnsignedResponse,
    reqwest::Request,
    Option<crate::pricing::runtime::Receipt>,
)> {
    let mut unsigned = request
        .try_clone()
        .context("request body cannot be retried")?;
    let retry = request
        .try_clone()
        .context("request body cannot be retried")?;
    let mut padding = cover.as_deref().and_then(|c| c.pad(&mut unsigned, true));
    if let Some(p) = &mut padding {
        p.dispatched();
    }
    let response = transport
        .client
        .execute(unsigned)
        .await
        .map_err(reqwest::Error::without_url)?;
    let receipt = crate::pricing::runtime::received();
    drop(padding);
    if let Some(c) = cover.as_deref_mut() {
        c.protocol(response.version());
        c.rejected_padding(response.status());
    }
    crate::network::log_http(&response, "payment_challenge");
    diagnostics::response(&response);
    client
        .check_response_completeness(response.status(), response.headers())
        .context(ResponseFacts::provider(response.status()))?;
    // Collect successful unsigned bodies inside the same finite attempt sequence. A body
    // failure cannot restart payer selection or enter the signed dispatch path.
    let response = if let Some((limit, unsigned_only)) = collect_unsigned
        && (response.status().is_success()
            || response.status() == reqwest::StatusCode::PAYMENT_REQUIRED)
        && !(unsigned_only && response.status() == reqwest::StatusCode::PAYMENT_REQUIRED)
    {
        if response.status() != reqwest::StatusCode::PAYMENT_REQUIRED
            && let Some(c) = cover
        {
            c.response_headers();
        }
        let status = response.status();
        let version = response.version();
        let headers = response.headers().clone();
        let kind = if status == reqwest::StatusCode::PAYMENT_REQUIRED {
            "payment challenge body"
        } else {
            "API response"
        };
        let bytes = crate::limits::read(response, limit, kind, "max_response_bytes")
            .await
            .context(ResponseFacts::provider(status))?;
        UnsignedResponse::Buffered {
            status,
            version,
            headers,
            bytes,
        }
    } else {
        UnsignedResponse::Streaming(response)
    };
    Ok((response, retry, receipt))
}

struct UnsignedStage {
    selected: Arc<crate::network::HttpTransport>,
    transport: Arc<crate::network::HttpTransport>,
    response: UnsignedResponse,
    retry: reqwest::Request,
    receipt: Option<crate::pricing::runtime::Receipt>,
    cover: Option<crate::cover::runtime::Call>,
    attempt_capacity: Vec<crate::network::DiscoveryPermit>,
}

async fn static_payment(
    payer: Option<&Payer>,
    selected: &Arc<crate::network::HttpTransport>,
    transport: &Arc<crate::network::HttpTransport>,
    retry: reqwest::Request,
    response: ParsedChallenge,
    cover: Option<&crate::cover::runtime::Call>,
    progress: &mut Attempt,
) -> Result<reqwest::Response> {
    diagnostics::stage("challenge_preparation");
    let facts = ResponseFacts::provider(reqwest::StatusCode::PAYMENT_REQUIRED);
    let headers = payer
        .expect("static payer")
        .payment_headers(response)
        .await
        .context(facts)?;
    crate::network::global().promote_http(selected, transport);
    let mut retry = retry;
    retry.headers_mut().extend(headers);
    let mut padding = cover.and_then(|c| c.pad(&mut retry, true));
    if let Some(p) = &mut padding {
        p.dispatched();
    }
    progress.mark_possible();
    diagnostics::stage("signed_request");
    let response = transport
        .client
        .execute(retry)
        .await
        .map_err(reqwest::Error::without_url)?;
    Ok(response)
}

fn build_request(route: RoutedRequest) -> Result<reqwest::Request> {
    let mut request = reqwest::Request::new(
        route.method.parse()?,
        crate::network::provider_url(&route.url)?,
    );
    let mut query = Vec::new();
    for (name, value) in route.headers {
        let name = crate::catalog::headers::business_name(&name)?;
        ensure!(
            !request.headers().contains_key(&name),
            "duplicate API header"
        );
        request
            .headers_mut()
            .try_insert(name, value.parse().context("invalid API header value")?)
            .map_err(crate::catalog::headers::capacity_error)?;
    }
    for (key, value) in route.query {
        if let Some(values) = value.as_array() {
            for v in values {
                ensure!(
                    v.is_string() || v.is_number() || v.is_boolean(),
                    "query array values must be scalars"
                );
                query.push((key.clone(), arg_text(v)));
            }
        } else {
            ensure!(
                value.is_string() || value.is_number() || value.is_boolean(),
                "query values must be scalars or scalar arrays"
            );
            query.push((key, arg_text(&value)));
        }
    }
    if !query.is_empty() {
        request.url_mut().query_pairs_mut().extend_pairs(query);
    }
    if let Some(body) = route.body {
        *request.body_mut() = Some(serde_json::to_vec(&body)?.into());
        request
            .headers_mut()
            .try_insert(reqwest::header::CONTENT_TYPE, {
                let media = route
                    .json_media_type
                    .as_deref()
                    .unwrap_or("application/json");
                crate::catalog::media::json_type(media)?;
                reqwest::header::HeaderValue::from_str(media)?
            })
            .map_err(crate::catalog::headers::capacity_error)?;
    }
    Ok(request)
}

fn reserve_runtime_headers(request: &mut reqwest::Request, padding: Option<&str>) -> Result<()> {
    // Reqwest/Hyper defaults, framing, optional cover padding and one x402
    // signature slot. The v1/v2 payment headers are mutually exclusive.
    let missing = ["accept", "host", "content-length", "payment-signature"]
        .into_iter()
        .chain(padding)
        .filter(|name| !request.headers().contains_key(*name))
        .count();
    request
        .headers_mut()
        .try_reserve(missing)
        .map_err(crate::catalog::headers::capacity_error)
}

/// Structured forms emitted by the pinned x402 HTTP resource server. Call only
/// after this payer's signed dispatch; an unsigned challenge never earns retry.
fn insufficient_funds(headers: &reqwest::header::HeaderMap) -> bool {
    // Both protocol fields carry one record. Ambiguous duplicates cannot grant
    // the narrowly scoped permission to repeat a possibly chargeable request.
    let receipts = ["payment-response", "x-payment-response"];
    if receipts
        .iter()
        .map(|name| headers.get_all(*name).iter().count())
        .sum::<usize>()
        > 1
        || headers.get_all("payment-required").iter().count() > 1
    {
        return false;
    }
    let decoded = |name: &str| decode_receipt_header(headers.get(name)?.as_bytes());
    // A receipt describes settlement of this signed attempt. A simultaneous
    // challenge cannot override success, another failure or an unreadable receipt.
    if let Some(name) = receipts
        .into_iter()
        .find(|name| headers.contains_key(*name))
    {
        let network = if name == "x-payment-response" {
            "base"
        } else {
            "eip155:8453"
        };
        return decoded(name).is_some_and(|v| {
            v["success"] == false
                && v["errorReason"] == "insufficient_funds"
                && v["network"] == network
                && v["transaction"].is_string()
        });
    }
    headers
        .get("payment-required")
        .and_then(|h| challenge::decode_header(h.as_bytes()).ok())
        .is_some_and(|c| {
            let v = c.view;
            (v["x402Version"] == 1 || v["x402Version"] == 2)
                && v["error"] == "insufficient_funds"
                && v["accepts"].is_array()
        })
}

#[cfg(test)]
#[path = "payment/relay_retry_tests.rs"]
mod relay_retry_tests;

#[cfg(test)]
#[path = "payment/header_capacity_tests.rs"]
mod header_capacity_tests;
#[cfg(test)]
#[path = "payment/header_tests.rs"]
mod header_tests;
