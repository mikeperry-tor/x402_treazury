//! Static clients own an immutable payer. Managed calls load a signer after
//! validating its challenge and journal each authorization before dispatch.
use crate::catalog::{RoutedRequest, arg_text};
use crate::payment::signer::EvmSigner;
use crate::rotation::error::WalletSignerFailure;
use alloy_primitives::U256;
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::sync::Arc;
use tracing::Instrument;
use x402_chain_eip155::{V2Eip155ExactClient, V2Eip155UptoClient};
use x402_reqwest::X402Client;
use x402_types::scheme::client::{PaymentCandidate, PaymentSelector};
#[cfg(test)]
mod bootstrap_tests;
mod challenge;
pub use challenge::X402Version;
pub(crate) use challenge::{PinError, bound_challenge};
#[cfg(test)]
mod challenge_tests;
mod document_identity;
mod lifetime;
pub(crate) mod signer;
pub(crate) use lifetime::{BoundedClient, MAX_AUTHORITY_SECONDS};
mod presentation;
#[cfg(test)]
pub(crate) use presentation::RETRY_GUIDANCE;
pub(crate) use presentation::{
    ApiExecution, ResponseFacts, present as present_api_error, summary as api_error_summary,
};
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

#[derive(Debug)]
pub(crate) enum IncompleteResponse {
    Relay,
    Directory,
}
impl std::fmt::Display for IncompleteResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Relay => "relay service partial_response",
            Self::Directory => "the directory returned an incomplete response",
        })
    }
}
impl std::error::Error for IncompleteResponse {}
/// Operation-scoped refusal, with a fixed safe diagnostic reason.
#[derive(Debug)]
struct PrivatePayerHandoff;
impl std::fmt::Display for PrivatePayerHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private headers cannot follow another wallet")
    }
}
impl std::error::Error for PrivatePayerHandoff {}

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
impl PaymentSelector for SpendPolicy {
    fn select<'a>(&self, candidates: &'a [PaymentCandidate]) -> Option<&'a PaymentCandidate> {
        candidates.iter().find(|c| {
            c.chain_id.to_string() == "eip155:8453"
                && c.asset.eq_ignore_ascii_case(USDC)
                && self.max_atomic.is_none_or(|max| c.amount <= max)
        })
    }
}
pub struct Payer {
    client: X402Client<SpendPolicy>,
    pub address: String,
}
impl Payer {
    pub fn new(key: &str, policy: SpendPolicy) -> Result<Self> {
        let signer: EvmSigner = key
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid EVM private key"))?;
        let address = signer.address().to_string();
        let signer = Arc::new(signer);
        let client = X402Client::new()
            .register(BoundedClient(V1ExactClient::new(signer.clone())))
            .register(BoundedClient(V2Eip155ExactClient::new(signer.clone())))
            .register(BoundedClient(V2Eip155UptoClient::new(signer)))
            .with_selector(policy);
        Ok(Self { client, address })
    }
}
mod submission;
pub(crate) use submission::{PossiblePayment, SubmissionProgress, with_payment_context};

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
pub struct PaidClient {
    work: crate::server::work::Work,
    source_identity: Arc<str>,
    cover: Option<(Arc<crate::cover::Config>, crate::cover::Scope)>,
    unsigned_only: bool,
    /// Relay exchanges use common unsigned transport recovery and never recurse.
    relay_call: bool,
    document_relay: Option<Arc<crate::discovery_relay::SearchRelay>>,
    relay_purpose: crate::discovery_relay::Purpose,
    attempt_capacity: Vec<Arc<crate::network::DiscoveryCapacity>>,
    unavailable: Option<crate::rotation::error::AdmissionError>,
    unavailable_group: Option<UnavailableGroup>,
    transport: crate::network::HttpPolicy,
    x402_version: Option<X402Version>,
    public_only: bool,
    timeout: Option<std::time::Duration>,
    max_response_bytes: usize,
    max_help_bytes: usize,
    payer: Option<Arc<Payer>>,
    managed: Option<Arc<crate::rotation::manager::ManagedPool>>,
    /// Ordinary group used until this destination has its first positive credit.
    bootstrap: Option<Arc<crate::rotation::manager::ManagedPool>>,
    /// Store-only activation remains available when the payment transport is not.
    bootstrap_demand: Option<(crate::rotation::store::StoreHandle, String)>,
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

    fn check_response_completeness(&self, response: &reqwest::Response) -> Result<()> {
        if response.status() == reqwest::StatusCode::PARTIAL_CONTENT
            || response
                .headers()
                .contains_key(reqwest::header::CONTENT_RANGE)
        {
            ensure!(!self.relay_call, IncompleteResponse::Relay);
            ensure!(
                !(self.directory_response() && response.status().is_success()),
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
        self.managed.clone()
    }

    pub(crate) fn with_bootstrap(
        mut self,
        pool: Arc<crate::rotation::manager::ManagedPool>,
    ) -> Self {
        self.bootstrap = self.managed.as_ref().map(|_| pool);
        self
    }

    pub(crate) fn with_bootstrap_demand(
        mut self,
        store: crate::rotation::store::StoreHandle,
        pool: String,
    ) -> Self {
        self.bootstrap_demand = Some((store, pool));
        self
    }

    pub(crate) fn without_bootstrap(mut self) -> Self {
        self.bootstrap = None;
        self.bootstrap_demand = None;
        if let Some(group) = self.unavailable_group.as_mut() {
            group.bootstrap = None;
        }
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
        if let Some(group) = client.unavailable_group.as_mut() {
            let destination = group.pool.clone();
            let bootstrap = group.bootstrap.take();
            let activate_demand = activate && self.bootstrap_demand.is_some();
            if bootstrap.is_some() || activate_demand {
                let credited = group
                    .store
                    .call(move |s| {
                        let credited = s.has_initial_credit(&destination)?;
                        if activate_demand && !credited {
                            s.activate_bootstrap_demand(&destination)?;
                        }
                        Ok(credited)
                    })
                    .await?;
                if !credited && let Some(bootstrap) = bootstrap {
                    group.pool = bootstrap;
                }
            }
            client.bootstrap_demand = None;
        } else if activate && let Some((store, pool)) = &self.bootstrap_demand {
            let pool = pool.clone();
            store
                .call(move |state| {
                    if !state.has_initial_credit(&pool)? {
                        state.activate_bootstrap_demand(&pool)?;
                    }
                    Ok(())
                })
                .await?;
            client.bootstrap_demand = None;
        } else {
            client.bootstrap_demand = None;
        }
        if let (Some(destination), Some(bootstrap)) = (&self.managed, &self.bootstrap) {
            client.managed = Some(destination.capture_effective(bootstrap, activate).await?);
            client.bootstrap = None;
        }
        Ok(client)
    }

    pub(crate) fn startup_funding_pool(&self) -> Option<Self> {
        self.require_available().ok()?;
        let pool = self.managed.as_ref()?;
        (pool.has_finite_payment_limit()
            || self
                .bootstrap
                .as_ref()
                .is_some_and(|pool| pool.has_finite_payment_limit()))
        .then(|| self.clone())
    }

    pub(crate) async fn startup_funding_ready(clients: &[Self]) -> Result<bool> {
        let pools = clients
            .iter()
            .filter_map(|client| {
                client
                    .managed
                    .as_ref()
                    .map(|pool| (pool.clone(), client.bootstrap.clone()))
            })
            .collect::<Vec<_>>();
        crate::rotation::manager::ManagedPool::startup_funding_ready(&pools).await
    }

    pub fn new(payer: Payer) -> Self {
        Self {
            work: Default::default(),
            source_identity: Arc::from("standalone"),
            cover: None,
            unsigned_only: false,
            relay_call: false,
            document_relay: None,
            relay_purpose: Default::default(),
            attempt_capacity: Vec::new(),
            unavailable: None,
            unavailable_group: None,
            transport: Default::default(),
            x402_version: None,
            public_only: false,
            max_response_bytes: crate::limits::RESPONSE_BYTES,
            max_help_bytes: crate::limits::HELP_BYTES,
            timeout: None,
            payer: Some(Arc::new(payer)),
            managed: None,
            bootstrap: None,
            bootstrap_demand: None,
            metadata_payer: None,
            initial_price: None,
        }
    }
    pub fn managed(pool: Arc<crate::rotation::manager::ManagedPool>) -> Self {
        Self {
            work: Default::default(),
            source_identity: Arc::from("standalone"),
            cover: None,
            unsigned_only: false,
            relay_call: false,
            document_relay: None,
            relay_purpose: Default::default(),
            attempt_capacity: Vec::new(),
            unavailable: None,
            unavailable_group: None,
            transport: Default::default(),
            x402_version: None,
            public_only: false,
            max_response_bytes: crate::limits::RESPONSE_BYTES,
            max_help_bytes: crate::limits::HELP_BYTES,
            timeout: None,
            payer: None,
            managed: Some(pool),
            bootstrap: None,
            bootstrap_demand: None,
            metadata_payer: None,
            initial_price: None,
        }
    }
    /// Keyless qualification client. Challenges are never parsed for signing or retried.
    pub fn unsigned() -> Self {
        Self {
            work: Default::default(),
            source_identity: Arc::from("standalone"),
            cover: None,
            unsigned_only: true,
            relay_call: false,
            document_relay: None,
            relay_purpose: Default::default(),
            attempt_capacity: Vec::new(),
            unavailable: None,
            unavailable_group: None,
            transport: Default::default(),
            x402_version: None,
            public_only: false,
            max_response_bytes: crate::limits::RESPONSE_BYTES,
            max_help_bytes: crate::limits::HELP_BYTES,
            timeout: None,
            payer: None,
            managed: None,
            bootstrap: None,
            bootstrap_demand: None,
            metadata_payer: None,
            initial_price: None,
        }
    }
    /// Preserve the configured tool binding without any transport or signing
    /// capability when its managed connection policy is unavailable.
    pub(crate) fn unavailable(reason: crate::rotation::error::AdmissionError) -> Self {
        let mut client = Self::unsigned();
        client.unsigned_only = false;
        client.unavailable = Some(reason);
        client
    }
    pub(crate) fn with_unavailable_group(
        mut self,
        store: crate::rotation::store::StoreHandle,
        pool: String,
    ) -> Self {
        self.unavailable_group = Some(UnavailableGroup {
            store,
            pool,
            bootstrap: None,
        });
        self
    }
    pub(crate) fn with_unavailable_bootstrap(mut self, bootstrap: &Self) -> Self {
        if let Some(group) = self.unavailable_group.as_mut() {
            group.bootstrap = bootstrap
                .unavailable_group
                .as_ref()
                .map(|group| group.pool.clone());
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
        if let Some(pool) = &self.managed {
            pool.report_funding_outage(rejected, trigger).await;
        } else if let Some(group) = &self.unavailable_group {
            let pool = group.pool.clone();
            let _ = group
                .store
                .call(move |s| s.report_group_health(&pool, &rejected, trigger))
                .await;
        }
    }

    fn require_available(&self) -> Result<()> {
        if let Some(error) = self.unavailable {
            return Err(error.into());
        }
        Ok(())
    }
    pub(crate) async fn discovery_changes(&self) -> Result<Vec<Arc<tokio::sync::Notify>>> {
        self.require_available()?;
        let mut changes = Vec::new();
        if let Some(pool) = &self.managed {
            changes.push(pool.discovery_changes().await?);
        }
        if let Some(pool) = &self.bootstrap {
            changes.push(pool.discovery_changes().await?);
        }
        Ok(changes)
    }
    pub(crate) async fn discovery_requires_creation(&self) -> Result<bool> {
        let client = self.capture_effective(false).await?;
        match &client.managed {
            Some(pool) => pool.discovery_requires_creation().await,
            None => Ok(false),
        }
    }
    pub(crate) async fn discovery_funding_obstruction(
        &self,
        funding_stopped: bool,
    ) -> Result<Option<&'static str>> {
        let client = self.capture_effective(false).await?;
        match &client.managed {
            Some(pool) => pool.discovery_funding_obstruction(funding_stopped).await,
            None => Ok(None),
        }
    }
    pub(crate) async fn discovery_ready(&self) -> Result<bool> {
        self.require_available()?;
        let client = self.capture_effective(false).await?;
        match &client.managed {
            Some(pool) => pool.discovery_ready().await,
            None => {
                ensure!(client.payer.is_some(), "discovery relay requires a payer");
                Ok(true)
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
        let address = if let Some(pool) = &client.managed {
            pool.documentation_address().await?
        } else {
            client
                .payer
                .as_ref()
                .context("documentation wallet unavailable")?
                .address
                .clone()
        };
        crate::network::IsolationId::evm(&address)
    }

    pub fn public_destinations(mut self) -> Self {
        self.public_only = true;
        self
    }
    #[cfg(test)]
    pub(crate) fn shares_profile_with(&self, other: &Self) -> bool {
        match (&self.payer, &other.payer, &self.managed, &other.managed) {
            (Some(a), Some(b), _, _) => Arc::ptr_eq(a, b),
            (_, _, Some(a), Some(b)) => Arc::ptr_eq(a, b),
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
            |output, _status| {
                let text = output.render(None, &Default::default())?.into_text()?;
                Ok((text, true))
            },
        )
        .await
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
            move |output, _status| Ok((output.render(mapping.as_ref(), &limits)?, true)),
        )
        .await
    }
    pub(crate) async fn execute_response_scoped(
        &self,
        route: RoutedRequest,
        progress: &SubmissionProgress,
        operation: Option<crate::pricing::runtime::OperationKey>,
    ) -> Result<crate::output::HttpOutput> {
        self.execute_response_scoped_status(route, progress, operation)
            .await
            .map(|(output, _status)| output)
    }
    pub(crate) async fn execute_response_scoped_status(
        &self,
        route: RoutedRequest,
        progress: &SubmissionProgress,
        operation: Option<crate::pricing::runtime::OperationKey>,
    ) -> Result<(crate::output::HttpOutput, Option<reqwest::StatusCode>)> {
        self.execute_finished(
            route,
            Default::default(),
            progress,
            operation,
            false,
            |output, facts| {
                let valid = output.is_valid_unmapped();
                Ok(((output, facts.and_then(|facts| facts.provider)), valid))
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
            |output, _status| Ok((output.render(None, &Default::default())?, true)),
        )
        .await
    }

    async fn execute_finished<T: Send + 'static>(
        &self,
        route: RoutedRequest,
        headers: crate::discovery::raw::ManualRawHeaders,
        progress: &SubmissionProgress,
        operation: Option<crate::pricing::runtime::OperationKey>,
        activate: bool,
        finish: impl FnOnce(crate::output::HttpOutput, Option<ResponseFacts>) -> Result<(T, bool)>
        + Send
        + 'static,
    ) -> Result<T> {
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
        finish: impl FnOnce(crate::output::HttpOutput, Option<ResponseFacts>) -> Result<(T, bool)>
        + Send
        + 'static,
    ) -> Result<T> {
        let client = self.clone();
        let progress = progress.clone();
        let span = diagnostics::span(&self.source_identity, &route.method);
        let execution = ApiExecution {
            non_read: !matches!(route.method.as_str(), "GET" | "HEAD"),
        };
        self.run_owned(
            diagnostics::scope(async move {
                let mut observed_price = None;
                let mut final_facts = None;
                let mut admitted = false;
                let result = async {
                    if let Some(binding) = &refresh {
                        binding.check()?;
                    }
                    admitted = true;
                    let private = headers.is_private();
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
                            private,
                            &progress,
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
                    let (output, valid) = finish(output, status).map_err(|error| match status {
                        Some(facts) => error.context(facts),
                        None => error,
                    })?;
                    if valid && let Some((selected, transport)) = unsigned_promotion {
                        crate::network::global().promote_http(&selected, &transport);
                    }
                    Ok(output)
                });
                if admitted && let Some(binding) = &refresh {
                    binding.observe(final_facts, result.as_ref().err());
                }
                diagnostics::finish(&result, &progress, client.relay_call);
                with_payment_context(
                    progress.possible(),
                    result.map_err(|error| {
                        let error = match observed_price {
                            Some(price) => price.attach(error),
                            None => error,
                        };
                        execution.attach(error)
                    }),
                )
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
        private: bool,
    ) -> Result<crate::rotation::manager::PaymentCandidateHandle> {
        use crate::rotation::store::HealthTrigger;
        // Retain this rejection only on local exits before the next exchange.
        let rejected = ResponseFacts {
            insufficient_funds: true,
            ..ResponseFacts::provider(status)
        };
        retry.rejected.push(failed.clone());
        let _ = retry.pool.note_insufficient(failed.clone()).await;
        if private {
            self.report_funding_outage(retry.rejected.clone(), HealthTrigger::Exhausted)
                .await;
            return Err(anyhow::Error::new(PrivatePayerHandoff).context(rejected));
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
            .context(rejected));
        };
        Ok(next)
    }

    async fn fallback_after_damaged_signer(
        &self,
        retry: &mut ManagedRetryState<'_>,
        failed_wallet: String,
        error: anyhow::Error,
        signer_fallback: bool,
        observed_price: Option<&crate::output::ObservedPrice>,
        challenge_facts: ResponseFacts,
    ) -> Result<crate::rotation::manager::PaymentCandidateHandle> {
        use crate::rotation::store::HealthTrigger;
        let Some(reason) = error.downcast_ref::<WalletSignerFailure>() else {
            return Err(error);
        };
        if !signer_fallback {
            self.report_funding_outage(retry.rejected.clone(), HealthTrigger::DamagedSigner)
                .await;
            return Err(error);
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
    response: reqwest::Response,
    receipt: Option<crate::pricing::runtime::Receipt>,
}

struct ChallengePolicy<'a> {
    private: bool,
    unsigned_only: bool,
    signer_fallback: bool,
    progress: &'a SubmissionProgress,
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
        policy: ChallengePolicy<'_>,
    ) -> Result<ChallengeOutcome> {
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
            return Err(anyhow::anyhow!("qualification_payment_denied: unsigned-only mode; HTTP 402 received; no payment signed or retried").context(facts));
        }
        let challenge_facts = ResponseFacts::provider(stage.response.status());
        let original_headers = stage.response.headers().clone();
        let bounded =
            bound_challenge(stage.response, self.max_response_bytes, self.x402_version).await;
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
        let Some(pool) = &self.managed else {
            let response = static_payment(
                self.payer.as_deref(),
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
                    hint: policy.operation.zip(stage.receipt),
                    promotion: Some((&stage.selected, &stage.transport)),
                    through: retry_state.through,
                    attempted: &retry_state.attempted,
                },
            )
            .await
        {
            Ok((paid, omitted, cost)) => {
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
                            policy.private,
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
            Err(error) if error.is::<crate::rotation::manager::PayerHandoff>() => {
                ensure!(
                    !policy.private,
                    anyhow::Error::new(PrivatePayerHandoff).context(challenge_facts)
                );
                retry_state.attempted.push(failed_wallet);
                let next = error
                    .downcast_ref::<crate::rotation::manager::PayerHandoff>()
                    .expect("typed handoff")
                    .0
                    .clone();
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
                        error,
                        policy.signer_fallback,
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
        private: bool,
        progress: &SubmissionProgress,
        operation: Option<crate::pricing::runtime::OperationKey>,
        observed_price: &mut Option<crate::output::ObservedPrice>,
    ) -> Result<(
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
            return Err(error);
        }
        let unsigned_only = self.unsigned_only || crate::qualification::unsigned_case();
        let through = match &self.managed {
            Some(pool) if !unsigned_only => pool.inventory_boundary().await?,
            _ => 0,
        };
        let mut retry_state = self
            .managed
            .as_ref()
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
        let signer_fallback =
            !private && matches!(request.method().as_str(), "GET" | "HEAD" | "POST");
        let mut candidate = match &self.managed {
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
                    return Err(crate::rotation::error::AdmissionError::WalletNotReady(
                        "no eligible payment identity",
                    )
                    .into());
                };
                Some(candidate)
            }
            _ => None,
        };
        let (response, mut cover, unsigned_promotion, _attempt_capacity) = loop {
            let stage = self
                .unsigned_stage(&request, private, unsigned_only, candidate.as_ref())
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
                    if private {
                        return Err(failure.error);
                    }
                    return self
                        .relay_after_unsigned_failure(failure, &request, progress, unsigned_only)
                        .await
                        .map(|(output, facts)| (output, None, facts));
                }
            };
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
                            private,
                            unsigned_only,
                            signer_fallback,
                            progress,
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
                        response = paid;
                    }
                }
            }
            crate::network::log_http(&response, "payment_result");
            diagnostics::response(&response);
            if let Some(c) = &cover {
                c.protocol(response.version());
                c.rejected_padding(response.status());
            }
            if let Some(call) = &mut cover {
                call.response_headers();
            }
            if stage_paid {
                self.check_response_completeness(&response)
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
        if extensions_omitted {
            result.context(crate::rotation::manager::OMITTED_EXTENSIONS)
        } else {
            result
        }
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
        private: bool,
        unsigned_only: bool,
        candidate: Option<&crate::rotation::manager::PaymentCandidateHandle>,
    ) -> std::result::Result<UnsignedStage, crate::network::acquisition::Failure> {
        use crate::network::acquisition::{self, Failure};
        let identity = if unsigned_only {
            crate::network::IsolationId::discovery(request.url().as_str())
        } else {
            let address = candidate
                .map(|c| c.address.as_str())
                .or_else(|| self.payer.as_deref().map(|p| p.address.as_str()))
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
        let response_replay = matches!(request.method().as_str(), "GET" | "HEAD")
            || (!private && request.method() == reqwest::Method::POST);
        let runtime_relay = !private && response_replay && self.request_relay().is_some();
        let common_transport = self.relay_call || response_replay;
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
                        .map_err(|error| {
                            // TLS can fail after a write executes, even before response
                            // headers arrive. Only connection setup proves this attempt
                            // could not have delivered the request.
                            let ordinary_retry =
                                error.downcast_ref::<reqwest::Error>().is_some_and(|error| {
                                    error.is_connect() && crate::network::tls_failure(error)
                                });
                            let mut failure = if error.is::<IncompleteResponse>() {
                                Failure::validation(error)
                            } else {
                                Failure::body(error)
                            };
                            if !common_transport {
                                failure.retry &= ordinary_retry;
                                failure.fallback = false;
                            }
                            failure
                        })?;
                let status = response.status();
                let relay_rejected = self.relay_call
                    && !status.is_success()
                    && status != reqwest::StatusCode::PAYMENT_REQUIRED;
                if relay_rejected
                    || (participating_tor
                        && response_replay
                        && crate::network::eligible_retry_status(status))
                    || (runtime_relay && acquisition::blocking_status(status.as_u16()))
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
                    let failure =
                        Failure::status(facts.attach(error.into()), status, response.headers());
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
        response: reqwest::Response,
        paid_submission: bool,
        head: bool,
    ) -> Result<crate::output::HttpOutput> {
        diagnostics::response(&response);
        let status = response.status();
        let mime_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap().trim().to_ascii_lowercase());
        let detail = response
            .headers()
            .get("payment-required")
            .and_then(|h| STANDARD.decode(h.as_bytes()).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.get("error").cloned());
        let facts = ResponseFacts {
            insufficient_funds: status == reqwest::StatusCode::PAYMENT_REQUIRED
                && insufficient_funds(response.headers()),
            ..ResponseFacts::provider(status)
        };
        let payment_error = (!status.is_success())
            .then(|| diagnostics::payment_response_error(response.headers()))
            .flatten();
        let bytes = crate::limits::read(response, self.max_response_bytes, "API response", "max_response_bytes")
            .await.map_err(|error| if paid_submission {
                error.context("API response unavailable; a payment may already have settled. Do not automatically retry a paid request")
            } else { error }).context(facts)?;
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

// Capture receipt time before challenge handling, and release unsigned padding
// before recording response protocol observations.
async fn unsigned_response(
    transport: &crate::network::HttpTransport,
    request: &reqwest::Request,
    mut cover: Option<&mut crate::cover::runtime::Call>,
    client: &PaidClient,
    collect_unsigned: Option<(usize, bool)>,
) -> Result<(
    reqwest::Response,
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
        .check_response_completeness(&response)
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
        let mut buffered = axum::http::Response::builder()
            .status(response.status())
            .version(response.version());
        *buffered.headers_mut().expect("valid status") = response.headers().clone();
        let status = response.status();
        let kind = if status == reqwest::StatusCode::PAYMENT_REQUIRED {
            "payment challenge body"
        } else {
            "API response"
        };
        let bytes = crate::limits::read(response, limit, kind, "max_response_bytes")
            .await
            .context(ResponseFacts::provider(status))?;
        buffered.body(bytes)?.into()
    } else {
        response
    };
    Ok((response, retry, receipt))
}

struct UnsignedStage {
    selected: Arc<crate::network::HttpTransport>,
    transport: Arc<crate::network::HttpTransport>,
    response: reqwest::Response,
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
    mut response: reqwest::Response,
    cover: Option<&crate::cover::runtime::Call>,
    progress: &SubmissionProgress,
) -> Result<reqwest::Response> {
    diagnostics::stage("challenge_preparation");
    let facts = ResponseFacts::provider(response.status());
    sanitize_challenge(&mut response).context(facts)?;
    // Selection (asset/network/cap) happens inside the SDK before signing.
    diagnostics::stage("signing");
    let headers = payer
        .expect("static payer")
        .client
        .make_payment_headers(response)
        .await
        .context("x402 challenge rejected or signing failed")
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

fn sanitize_challenge(response: &mut reqwest::Response) -> Result<()> {
    if let Some(header) = response.headers().get("payment-required") {
        let mut challenge: Value = serde_json::from_slice(&STANDARD.decode(header.as_bytes())?)?;
        if let Some(desc) = challenge.pointer_mut("/resource/description")
            && let Some(text) = desc.as_str()
        {
            if text.chars().count() > 500 {
                tracing::debug!(
                    limit_chars = 500,
                    "x402 challenge description truncated for facilitator protocol compatibility"
                );
            }
            *desc = Value::String(text.chars().take(500).collect());
        }
        let encoded = serde_json::to_vec(&challenge)?;
        response
            .headers_mut()
            .insert("payment-required", STANDARD.encode(&encoded).parse()?);
        if challenge["x402Version"] == 1 {
            let mut envelope = axum::http::Response::builder().status(response.status());
            *envelope.headers_mut().expect("valid status") = response.headers().clone();
            *response = envelope.body(encoded)?.into();
        }
    }
    Ok(())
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
    // Deserialize the fields that authorize a retry directly. A JSON Value
    // would silently keep the last of two conflicting fields. Sellers may
    // include additional metadata that does not participate in this decision.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Settlement {
        success: bool,
        error_reason: String,
        network: String,
        #[serde(rename = "transaction")]
        _transaction: String,
    }
    #[derive(serde::Deserialize)]
    struct Verification {
        #[serde(rename = "x402Version")]
        _version: X402Version,
        error: String,
        #[serde(rename = "accepts")]
        _accepts: Vec<Value>,
    }
    fn decoded<T: serde::de::DeserializeOwned>(
        headers: &reqwest::header::HeaderMap,
        name: &str,
    ) -> Option<T> {
        let bytes = STANDARD.decode(headers.get(name)?.as_bytes()).ok()?;
        // Serde also accepts positional arrays for structs. Require a JSON object.
        if !bytes.trim_ascii_start().starts_with(b"{") {
            return None;
        }
        serde_json::from_str(std::str::from_utf8(&bytes).ok()?).ok()
    }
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
        return decoded::<Settlement>(headers, name).is_some_and(|v| {
            !v.success && v.error_reason == "insufficient_funds" && v.network == network
        });
    }
    decoded::<Verification>(headers, "payment-required")
        .is_some_and(|v| v.error == "insufficient_funds")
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
