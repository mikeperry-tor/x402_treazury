//! One ordered relay traversal, with adapter translation separate from consumer validation.
use super::*;
use adapters::{Decoded, Format, PolicyViolation, TargetDeliveryFailure, TargetRequest};
use reqwest::{Method, StatusCode};
use std::time::Duration;

/// Per-request limits and timeouts for a single relay acquisition traversal.
#[derive(Clone, Copy)]
pub(super) struct AcquireBudget {
    pub limit: usize,
    pub setting: &'static str,
    pub outer_limit: Option<usize>,
    pub help_limit: usize,
    pub timeout: Option<Duration>,
}

/// Bundled acquisition parameters shared across sequence traversal and entries.
pub(super) struct AcquireRequest<'a> {
    pub target: &'a TargetRequest,
    pub contract: Contract,
    pub failure_error: fn(TargetFailure, bool) -> anyhow::Error,
    pub budget: AcquireBudget,
    pub capacity: &'a [Arc<crate::network::DiscoveryCapacity>],
    pub initial_delay: Option<crate::network::RetryAfter>,
}

#[derive(Clone)]
pub(super) struct Entry {
    pub key: String,
    pub provider_key: String,
    pub endpoint: String,
    pub cfg: Config,
    pub format: Format,
    pub position: usize,
    #[cfg(test)]
    fixture: bool,
}
impl Entry {
    fn new(
        method: &str,
        position: usize,
        path: &Path,
        cfg: Config,
        format: Format,
    ) -> Result<Self> {
        let endpoint = format!(
            "{}{}",
            cfg.base_url
                .as_deref()
                .context("discovery relay requires base_url")?
                .trim_end_matches('/'),
            operation(format)
        );
        crate::network::public_url(&endpoint)?;
        let provider_key = serde_json::to_string(&(
            path,
            label(format),
            &endpoint,
            cfg.allow_http1,
            cfg.allow_tls12,
            cfg.read_timeout_seconds.map(f64::to_bits),
            cfg.max_response_bytes,
        ))?;
        let provider_key = match cfg.x402_version {
            Some(version) => serde_json::to_string(&(provider_key, version))?,
            None => provider_key,
        };
        let key = serde_json::to_string(&(method, position, &provider_key))?;
        Ok(Self {
            key,
            provider_key,
            endpoint,
            cfg,
            format,
            position,
            #[cfg(test)]
            fixture: false,
        })
    }
    fn outer_limit(&self, limit: usize, outer_limit: Option<usize>) -> usize {
        outer_limit.unwrap_or_else(|| {
            // Reserve headroom above the decoded target limit for JSON escaping
            // or base64 encoding plus relay envelope headers and metadata.
            let envelope = limit.saturating_add(limit / 2).saturating_add(64 * 1024);
            self.cfg.max_response_bytes.max(envelope)
        })
    }
    fn client(&self, client: PaidClient, budget: AcquireBudget) -> PaidClient {
        let client = client
            .for_relay()
            .with_source_identity("builtin:discovery-relay")
            .with_transport(self.cfg.transport())
            .with_x402_version(self.cfg.x402_version)
            .with_timeout(
                budget
                    .timeout
                    .or_else(|| self.cfg.read_timeout_seconds.map(Duration::from_secs_f64)),
            )
            .with_download_limits(
                self.outer_limit(budget.limit, budget.outer_limit),
                budget.help_limit,
            );
        #[cfg(test)]
        if self.fixture {
            return client;
        }
        client.public_destinations()
    }
}
fn operation(format: Format) -> &'static str {
    match format {
        Format::Curl => "/curl",
        Format::Agproxy => "/x402/fetch",
        Format::Horizonpulse => "/api/http",
        Format::Readfetch => "/v1/fetch",
    }
}
pub(super) fn label(format: Format) -> &'static str {
    match format {
        Format::Curl => "curl",
        Format::Agproxy => "agproxy",
        Format::Horizonpulse => "horizonpulse",
        Format::Readfetch => "readfetch",
    }
}

/// Response semantics are selected by the reader, never by vendor or envelope shape.
#[derive(Clone, Copy)]
pub(crate) enum Contract {
    Catalog,
    Document,
    Api,
    Directory,
    Search(fn(&[u8]) -> Result<()>),
}
impl Contract {
    pub(super) fn decision(self, response: &Decoded) -> Decision {
        let status = response.status;
        if status == 402 {
            return Decision::Terminal(RelayReason::TargetPaymentRequired);
        }
        if matches!(self, Self::Catalog) && status == 304 {
            return Decision::Terminal(RelayReason::UnsolicitedNotModified);
        }
        let complete_required = match self {
            Self::Api => false,
            Self::Directory => (200..300).contains(&status),
            _ => true,
        };
        if complete_required
            && (status == 206
                || response
                    .headers
                    .contains_key(reqwest::header::CONTENT_RANGE))
        {
            return Decision::Terminal(RelayReason::PartialResponse);
        }
        // Terminal statuses remain terminal even when the relay also reports
        // failed delivery. Such metadata grants no second paid read.
        let non_success = match self {
            Self::Search(_) => status != 200,
            _ => !(200..300).contains(&status),
        };
        if non_success && !crate::network::acquisition::blocking_status(status) {
            return Decision::Terminal(RelayReason::HttpStatus);
        }
        if response.delivery_failed || response.truncated {
            return Decision::Next(RelayReason::IncompleteDelivery);
        }
        match self {
            Self::Catalog if !(200..300).contains(&status) => {
                Decision::Next(RelayReason::HttpStatus)
            }
            Self::Catalog => match crate::catalog::parse_remote_document(&response.body) {
                Ok(_) => Decision::Accept,
                Err(failure) if failure.fallback => Decision::Next(RelayReason::CatalogParse),
                Err(_) => Decision::Terminal(RelayReason::CatalogComplexity),
            },
            Self::Document | Self::Api | Self::Directory if (200..300).contains(&status) => {
                Decision::Accept
            }
            Self::Document | Self::Api | Self::Directory => Decision::Next(RelayReason::HttpStatus),
            Self::Search(_) if status != 200 => Decision::Next(RelayReason::HttpStatus),
            Self::Search(validate) if validate(&response.body).is_err() => {
                Decision::Next(RelayReason::ResponseRejected)
            }
            Self::Search(_) => Decision::Accept,
        }
    }
}
pub(super) enum Decision {
    Accept,
    Next(RelayReason),
    Terminal(RelayReason),
}

async fn frozen_relay_file(path: &Path) -> Result<Vec<u8>> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("missing frozen relay filename")?;
    crate::qualification::read_frozen(path, name, crate::deployment::QUALIFICATION_SNAPSHOT_BYTES)
        .await
}

async fn load_provider(provider: &Path) -> Result<(Config, Format, Vec<u8>)> {
    let cfg = if crate::qualification::active() {
        let bytes = frozen_relay_file(provider).await?;
        // The saved settings are complete. Never resolve another extends path.
        let cfg = crate::config_io::parse_toml(std::str::from_utf8(&bytes)?)?;
        crate::config::validate(&cfg)?;
        cfg
    } else {
        crate::config::load(provider).await?.settings
    };
    let format = cfg
        .relay_format
        .as_deref()
        .context("relay fallback provider requires relay_format")?
        .parse::<Format>()?;
    ensure!(
        !cfg.spec.starts_with("https://") && !cfg.spec.starts_with("http://"),
        "discovery relay requires a local bootstrap catalog"
    );
    let bytes = if crate::qualification::active() {
        frozen_relay_file(Path::new(&cfg.spec)).await?
    } else {
        tokio::fs::read(&cfg.spec).await?
    };
    let document = crate::catalog::parse_document(&bytes)?;
    local_references(&document)?;
    let tools = crate::catalog::build_tools(&cfg, &document, "relay")?;
    ensure!(
        tools
            .iter()
            .any(|tool| tool.method == "POST" && tool.path == operation(format)),
        "discovery relay provider must expose POST {}",
        operation(format)
    );
    Ok((cfg, format, bytes))
}

/// Validate the local adapter and its schema before publishing private evidence.
pub async fn qualification_bootstrap(provider: &Path) -> Result<(Config, Vec<u8>)> {
    let (cfg, _, bytes) = load_provider(provider).await?;
    Ok((cfg, bytes))
}

/// Immutable bootstrap; only static discovery supplies its existing mutable cache owner.
#[derive(Clone)]
pub(crate) struct SearchRelay {
    pub(super) entries: BTreeMap<String, Vec<Entry>>,
    pub(super) policy: Policy,
}
impl SearchRelay {
    pub(crate) fn enabled(&self, purpose: Purpose) -> bool {
        match purpose {
            Purpose::SourceDiscovery => self.policy.source_discovery,
            Purpose::ApiRequests => self.policy.api_requests,
            Purpose::ProviderMetadata => self.policy.provider_metadata,
        }
    }
    pub(crate) async fn load(policy: &Policy, path: &Path) -> Result<Self> {
        let mut entries = BTreeMap::new();
        // Every configured position is validated locally before any request or key load.
        for (method, providers) in policy.relays() {
            let mut configured = Vec::new();
            for (position, provider) in providers.iter().enumerate() {
                let provider = if provider.is_absolute() {
                    provider.clone()
                } else {
                    path.parent().unwrap_or(Path::new(".")).join(provider)
                };
                let (cfg, format, _) = load_provider(&provider).await.with_context(|| {
                    format!("loading relay_fallback.relays.{method}[{position}]")
                })?;
                configured.push(Entry::new(method, position, &provider, cfg, format)?);
            }
            entries.insert(method.clone(), configured);
        }
        Ok(Self {
            entries,
            policy: policy.clone(),
        })
    }
    #[cfg(test)]
    pub(crate) fn fixture(endpoint: String, cfg: Config) -> Self {
        Self {
            policy: Policy::default(),
            entries: BTreeMap::from([(
                "GET".into(),
                vec![Entry {
                    key: "fixture-position".into(),
                    provider_key: "fixture-provider".into(),
                    endpoint,
                    cfg,
                    format: Format::Curl,
                    position: 0,
                    fixture: true,
                }],
            )]),
        }
    }
    #[cfg(test)]
    pub(crate) fn fixture_methods(
        methods: BTreeMap<String, Vec<(String, String, Config)>>,
    ) -> Result<Self> {
        let mut entries = BTreeMap::new();
        for (method, positions) in methods {
            let mut selected = Vec::new();
            for (position, (format, endpoint, cfg)) in positions.into_iter().enumerate() {
                selected.push(Entry {
                    key: format!("{method}:{position}"),
                    provider_key: format!("{format}:{endpoint}"),
                    endpoint,
                    cfg,
                    format: format.parse()?,
                    position,
                    fixture: true,
                });
            }
            entries.insert(method, selected);
        }
        Ok(Self {
            entries,
            policy: Policy::default(),
        })
    }
    #[cfg(test)]
    pub(crate) fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }
    pub(crate) fn cache_keys(&self, wallet: &str) -> Vec<String> {
        self.entries
            .get("GET")
            .into_iter()
            .flatten()
            .map(|entry| cache_key(wallet, entry))
            .collect()
    }
    pub(crate) async fn fetch(
        &self,
        client: PaidClient,
        url: &str,
        validate: fn(&[u8]) -> Result<()>,
        retry_after: Option<crate::network::RetryAfter>,
    ) -> Result<Arc<Response>> {
        let target = TargetRequest {
            method: Method::GET,
            url: url.parse()?,
            headers: Default::default(),
            body: None,
            allowed_origins: Vec::new(),
        };
        self.acquire(
            client,
            &AcquireRequest {
                target: &target,
                contract: Contract::Search(validate),
                failure_error: TargetFailure::error,
                budget: AcquireBudget {
                    limit: crate::limits::RESPONSE_BYTES,
                    setting: "max_response_bytes",
                    outer_limit: Some(crate::limits::RESPONSE_BYTES),
                    help_limit: crate::limits::HELP_BYTES,
                    timeout: None,
                },
                capacity: &[],
                initial_delay: retry_after,
            },
            None,
        )
        .await
    }

    pub(super) fn prepare(&self, target: &TargetRequest, limit: usize) -> Result<Prepared> {
        let mut entries = Vec::new();
        for entry in self
            .entries
            .get(target.method.as_str())
            .into_iter()
            .flatten()
        {
            if let Some(body) = entry.format.encode(target, limit)? {
                entries.push((entry.clone(), body));
            }
        }
        Ok(Prepared { entries })
    }

    pub(super) async fn acquire(
        &self,
        client: PaidClient,
        request: &AcquireRequest<'_>,
        cache: Option<(Arc<tokio::sync::Mutex<State>>, &str)>,
    ) -> Result<Arc<Response>> {
        self.prepare(request.target, request.budget.limit)?
            .acquire(
                client,
                request,
                cache.map(|(state, scope)| StaticRequest::new(state, scope, request.target)),
            )
            .await
    }
}

/// All locally representable positions, encoded before readiness or server delays.
/// Prepared requests contain no financial authorization or mutable cache ownership.
pub(super) struct Prepared {
    entries: Vec<(Entry, serde_json::Value)>,
}
impl Prepared {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub(super) async fn cached(
        &self,
        state: Arc<tokio::sync::Mutex<State>>,
        scope: &str,
        target: &TargetRequest,
        limit: usize,
        setting: &'static str,
    ) -> Option<Result<Arc<Response>>> {
        let cache = StaticRequest::new(state, scope, target);
        let mut any_payment = false;
        let mut last = TargetFailure::new(RelayReason::NoRepresentableRelay, None, false);
        for (entry, _) in &self.entries {
            match cache.admit(entry).await {
                Admission::Cached(Ok(response)) => {
                    return Some(checked_cached(
                        response,
                        TargetFailure::error,
                        entry,
                        limit,
                        setting,
                        any_payment,
                    ));
                }
                Admission::Cached(Err(failure)) => {
                    any_payment |= failure.exchange.may_have_charged;
                    if !failure.exchange.advance {
                        return Some(Err(failure.error(any_payment)));
                    }
                    last = failure;
                }
                Admission::Ready(_) => return None,
            }
        }
        Some(Err(last.error(any_payment)))
    }

    async fn admit_with_delay<'a>(
        cache: Option<&StaticRequest<'a>>,
        entry: &Entry,
        delay: &mut Option<crate::network::RetryAfter>,
    ) -> Option<Admission> {
        if let Some(cache) = cache {
            cache.set_phase(crate::catalog::CatalogStage::RelayQueued);
        }
        let admission = match cache {
            Some(cache) => cache.admit(entry).await,
            None => Admission::Ready(None),
        };
        match admission {
            Admission::Ready(guard) if delay.is_some() => {
                // A server delay reserves no provider. Recheck publication
                // after the wait before dispatching a new acquisition.
                drop(guard);
                if let Some(cache) = cache {
                    cache.set_phase(crate::catalog::CatalogStage::RetryDelay);
                }
                if !crate::network::sleep_retry_after(delay.take()).await {
                    return None;
                }
                if let Some(cache) = cache {
                    cache.set_phase(crate::catalog::CatalogStage::RelayQueued);
                }
                Some(match cache {
                    Some(cache) => cache.admit(entry).await,
                    None => Admission::Ready(None),
                })
            }
            other => Some(other),
        }
    }

    async fn run_entry(
        entry: &Entry,
        body: &serde_json::Value,
        client: &PaidClient,
        effective: &mut Option<PaidClient>,
        request: &AcquireRequest<'_>,
        cache: Option<&StaticRequest<'_>>,
        any_payment: bool,
    ) -> Result<std::result::Result<Arc<Response>, TargetFailure>> {
        // A retained result belongs to its original dispatch. An
        // independent payer failure cannot hide it.
        if effective.is_none() {
            *effective = Some(document::with_payment_context(
                any_payment,
                client.capture_effective(false).await,
            )?);
        }
        let client = effective.as_ref().expect("captured relay authority");
        // This is a current readiness query, never a funding wait.
        // DependencyWait releases the gate before the caller waits on
        // its existing readiness notification.
        if let Some(cache) = cache {
            if !document::with_payment_context(
                any_payment,
                client
                    .discovery_ready()
                    .await
                    .map_err(|e| RelayFailure::from_error(&e).into()),
            )? {
                cache.set_phase(crate::catalog::CatalogStage::AwaitingRelayFunds);
                return document::with_payment_context(
                    any_payment,
                    Err(RetryDisposition::DependencyWait.into()),
                );
            }
            cache.report_dispatch();
            cache.set_phase(crate::catalog::CatalogStage::RelayDownloading);
        }
        let exchange = entry
            .exchange(
                client.clone().with_attempt_capacity(request.capacity),
                body.clone(),
                request,
            )
            .await;
        let outcome = exchange.map(|(response, elapsed, possible, provider_status)| {
            Arc::new(Response {
                status: response.status,
                provider_status,
                headers: response.headers,
                body: response.body,
                final_url: response.final_url,
                delay: elapsed,
                received: Instant::now(),
                cache_key: cache
                    .map(|cache| cache_key(cache.scope, entry))
                    .unwrap_or_else(|| entry.key.clone()),
                via: label(entry.format).into(),
                payment_may_have_occurred: any_payment || possible,
            })
        });
        if let Some(cache) = cache {
            cache.publish(entry, outcome.clone()).await;
        }
        Ok(outcome)
    }

    pub(super) async fn acquire(
        &self,
        client: PaidClient,
        request: &AcquireRequest<'_>,
        cache: Option<StaticRequest<'_>>,
    ) -> Result<Arc<Response>> {
        let client = client.relay_authority();
        let mut effective = None;
        let mut any_payment = false;
        let mut delay = request.initial_delay;
        let mut last = TargetFailure::new(RelayReason::NoRepresentableRelay, None, false);
        for (index, (entry, body)) in self.entries.iter().enumerate() {
            let Some(admission) = Self::admit_with_delay(cache.as_ref(), entry, &mut delay).await
            else {
                return document::with_payment_context(
                    any_payment,
                    Err(anyhow::anyhow!(
                        "work owner is draining; relay retry cancelled"
                    )),
                );
            };
            let outcome = match admission {
                Admission::Cached(outcome) => outcome,
                Admission::Ready(guard) => {
                    let outcome = Self::run_entry(
                        entry,
                        body,
                        &client,
                        &mut effective,
                        request,
                        cache.as_ref(),
                        any_payment,
                    )
                    .await?;
                    drop(guard);
                    outcome
                }
            };
            match outcome {
                Ok(response) => {
                    return checked_cached(
                        response,
                        request.failure_error,
                        entry,
                        request.budget.limit,
                        request.budget.setting,
                        any_payment,
                    );
                }
                Err(failure) => {
                    any_payment |= failure.exchange.may_have_charged;
                    if !failure.exchange.advance {
                        return Err((request.failure_error)(failure, any_payment));
                    }
                    if cache.is_some() && index + 1 < self.entries.len() {
                        let relay = RelayFailure::for_exchange(failure.exchange);
                        tracing::info!(
                            relay_format = label(entry.format),
                            relay_position = entry.position + 1,
                            failure_location = failure.location,
                            reason = relay.kind(),
                            cause = relay.explanation(),
                            http_status = relay.status(),
                            possible_submission = any_payment,
                            "Configured paid relay could not provide a usable catalog; continuing through the remaining configured relays"
                        );
                    }
                    delay = later_delay(delay, failure.exchange.retry_after);
                    last = failure;
                }
            }
        }
        Err((request.failure_error)(last, any_payment))
    }
}

fn later_delay(
    left: Option<crate::network::RetryAfter>,
    right: Option<crate::network::RetryAfter>,
) -> Option<crate::network::RetryAfter> {
    use crate::network::RetryAfter;
    match (left, right) {
        (Some(RetryAfter::BeyondClock), _) | (_, Some(RetryAfter::BeyondClock)) => {
            Some(RetryAfter::BeyondClock)
        }
        (Some(RetryAfter::At(left)), Some(RetryAfter::At(right))) => {
            Some(RetryAfter::At(left.max(right)))
        }
        (Some(delay), None) | (None, Some(delay)) => Some(delay),
        (None, None) => None,
    }
}

fn checked_cached(
    mut response: Arc<Response>,
    failure_error: fn(TargetFailure, bool) -> anyhow::Error,
    entry: &Entry,
    limit: usize,
    setting: &'static str,
    possible: bool,
) -> Result<Arc<Response>> {
    if response.body.len() > limit {
        let mut failure = TargetFailure::new(RelayReason::ResponseRejected, None, false)
            .at_relay(entry, "local response policy");
        let rejected = crate::limits::DownloadLimit {
            kind: "relayed discovery body",
            setting,
            limit,
        };
        rejected.warn();
        failure.exchange.cause = Cause::Limit(rejected);
        failure.exchange.attribution = Attribution::RelayTarget;
        failure.exchange.response = Some(crate::payment::ResponseFacts {
            provider: response.provider_status,
            destination: StatusCode::from_u16(response.status).ok(),
            unsigned_target: true,
            ..Default::default()
        });
        return Err(failure_error(
            failure,
            possible || response.payment_may_have_occurred,
        ));
    }
    if possible && !response.payment_may_have_occurred {
        Arc::make_mut(&mut response).payment_may_have_occurred = true;
    }
    Ok(response)
}
impl Entry {
    /// Each exchange classifies its own payment evidence and envelope.
    /// The ordered traversal owns static publication.
    async fn exchange(
        &self,
        client: PaidClient,
        body: serde_json::Value,
        request: &AcquireRequest<'_>,
    ) -> std::result::Result<(Decoded, Duration, bool, Option<StatusCode>), TargetFailure> {
        let budget = request.budget;
        let scoped = self.client(client, budget);
        let progress = crate::payment::SubmissionProgress::default();
        let started = Instant::now();
        tracing::debug!(
            relay_format = label(self.format),
            relay_position = self.position + 1,
            "Requesting the target response from a configured paid relay"
        );
        let result = scoped
            .execute_relay(
                RoutedRequest {
                    json_media_type: None,
                    headers: Default::default(),
                    method: "POST".into(),
                    url: self.endpoint.clone(),
                    query: BTreeMap::new(),
                    body: Some(body),
                },
                &progress,
            )
            .await;
        let possible = progress.possible();
        let (output, provider_status, phase) = result.map_err(|mut exchange| {
            let effective_outer = self.outer_limit(budget.limit, budget.outer_limit);
            if let Cause::Limit(mut exceeded) = exchange.cause
                && budget.outer_limit.is_none()
                && effective_outer > self.cfg.max_response_bytes
                && exceeded.setting == "max_response_bytes"
            {
                exceeded.setting = budget.setting;
                exchange.cause = Cause::Limit(exceeded);
            }
            let mut failure =
                TargetFailure::from_exchange(exchange).at_relay(self, "relay service request");
            if let Cause::Limit(_) = exchange.cause {
                failure.location = "local response policy";
            }
            tracing::debug!(
                relay_format = label(self.format),
                relay_position = self.position + 1,
                failure_location = failure.location,
                reason = failure.exchange.cause.code(),
                http_status = failure.exchange.status,
                possible_submission = possible,
                advance_permitted = failure.exchange.advance,
                elapsed_seconds = started.elapsed().as_secs_f64(),
                max_response_bytes = effective_outer,
                read_timeout_seconds = crate::network::global()
                    .read_timeout(scoped.timeout())
                    .as_secs_f64(),
                "Configured relay request failed"
            );
            failure
        })?;
        let response = self
            .format
            .decode(&output.bytes, request.target, budget.limit, budget.setting)
            .map_err(|error| {
                let attributable = error.is::<TargetDeliveryFailure>();
                let limit = error.downcast_ref::<crate::limits::DownloadLimit>();
                let (cause, location, local) = match error.downcast_ref::<PolicyViolation>() {
                    Some(PolicyViolation::HeaderCapacity) => (
                        Cause::Relay(RelayReason::RelayHeaderCapacity),
                        "local response policy",
                        true,
                    ),
                    Some(PolicyViolation::Destination) => (
                        Cause::Relay(RelayReason::ResponseRejected),
                        "local response policy",
                        true,
                    ),
                    None if let Some(limit) = limit => {
                        (Cause::Limit(*limit), "local response policy", true)
                    }
                    None if attributable => (
                        Cause::Relay(RelayReason::OriginRequest),
                        "target delivery reported by relay",
                        false,
                    ),
                    None => (
                        Cause::Relay(RelayReason::InvalidRelayEnvelope),
                        "relay response validation",
                        false,
                    ),
                };
                let mut failure = TargetFailure::from_cause(
                    cause,
                    limit.and(provider_status).map(|s| s.as_u16()),
                    !local,
                )
                .at_relay(self, location)
                .submitted(phase, possible, attributable || local || !possible);
                if attributable {
                    failure.exchange.attribution = Attribution::RelayTarget;
                }
                failure.exchange.response =
                    provider_status.map(crate::payment::ResponseFacts::provider);
                tracing::debug!(
                    relay_format = label(self.format),
                    relay_position = self.position + 1,
                    failure_location = failure.location,
                    reason = failure.exchange.cause.code(),
                    possible_submission = possible,
                    advance_permitted = failure.exchange.advance,
                    "Configured paid relay response could not be used"
                );
                failure
            })?;
        // Refine only accepted complete responses: incomplete delivery must
        // retain the consumer's advancement decision.
        let decision = match request.contract.decision(&response) {
            Decision::Accept
                if matches!(request.contract, Contract::Api | Contract::Directory)
                    && self.format == Format::Curl
                    && request.target.method != Method::HEAD
                    && response
                        .headers
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| {
                            !crate::output::text_mime(
                                &v.split(';').next().unwrap().trim().to_ascii_lowercase(),
                            )
                        }) =>
            {
                Decision::Terminal(RelayReason::UnsupportedResponse)
            }
            decision => decision,
        };
        match decision {
            Decision::Accept => {
                tracing::debug!(
                    relay_format = label(self.format),
                    relay_position = self.position + 1,
                    target_http_status = response.status,
                    possible_submission = possible,
                    "Configured paid relay supplied a usable target response"
                );
                Ok((response, started.elapsed(), possible, provider_status))
            }
            decision => {
                let (reason, advance) = match decision {
                    Decision::Next(reason) => (reason, true),
                    Decision::Terminal(reason) => (reason, false),
                    Decision::Accept => unreachable!(),
                };
                let mut failure = TargetFailure::new(reason, Some(response.status), advance)
                    .at_relay(self, "target response reported by relay")
                    .submitted(phase, possible, true);
                failure.exchange.attribution = Attribution::RelayTarget;
                failure.exchange.response = Some(crate::payment::ResponseFacts {
                    provider: provider_status,
                    destination: StatusCode::from_u16(response.status).ok(),
                    unsigned_target: true,
                    ..Default::default()
                });
                failure.exchange.retry_after = crate::network::parse_retry_after(
                    StatusCode::from_u16(response.status).expect("adapter validated HTTP status"),
                    &response.headers,
                )
                .map(crate::network::RetryAfter::after);
                tracing::debug!(
                    relay_format = label(self.format),
                    relay_position = self.position + 1,
                    failure_location = failure.location,
                    reason = reason.code(),
                    target_http_status = response.status,
                    possible_submission = possible,
                    advance_permitted = advance,
                    "Configured paid relay reported an unusable target response"
                );
                Err(failure)
            }
        }
    }
}

/// Static discovery owns one scoped cache outcome, including failed accepted work.
pub(super) struct StaticRequest<'a> {
    after: Option<Instant>,
    state: Arc<tokio::sync::Mutex<State>>,
    scope: &'a str,
    url: String,
    status: Option<&'a tokio::sync::watch::Sender<CatalogDependency>>,
    phase: Option<&'a crate::catalog::CatalogPhase>,
}
enum Admission {
    Cached(std::result::Result<Arc<Response>, TargetFailure>),
    Ready(Option<tokio::sync::OwnedMutexGuard<()>>),
}
impl<'a> StaticRequest<'a> {
    pub(super) fn new(
        state: Arc<tokio::sync::Mutex<State>>,
        scope: &'a str,
        target: &TargetRequest,
    ) -> Self {
        Self {
            after: None,
            state,
            scope,
            url: target.url.to_string(),
            status: None,
            phase: None,
        }
    }
    pub(super) fn since(mut self, after: Option<Instant>) -> Self {
        self.after = after;
        self
    }
    pub(super) fn report_to(
        mut self,
        status: Option<&'a tokio::sync::watch::Sender<CatalogDependency>>,
    ) -> Self {
        self.status = status;
        self
    }
    pub(super) fn with_phase(mut self, phase: Option<&'a crate::catalog::CatalogPhase>) -> Self {
        self.phase = phase;
        self
    }
    fn set_phase(&self, stage: crate::catalog::CatalogStage) {
        if let Some(phase) = self.phase {
            phase.set(stage);
        }
    }
    fn report_dispatch(&self) {
        if let Some(status) = self.status {
            status.send_if_modified(|old| {
                if !old.waiting_for_relay_funds {
                    return false;
                }
                *old = CatalogDependency {
                    relay_wallet: old.relay_wallet.take(),
                    ..Default::default()
                };
                true
            });
        }
    }
    fn key(&self, entry: &Entry) -> (String, String) {
        (cache_key(self.scope, entry), self.url.clone())
    }
    async fn admit(&self, entry: &Entry) -> Admission {
        let key = self.key(entry);
        let retained = |state: &State| {
            state
                .outcomes
                .get(&key)
                .filter(|outcome| {
                    // An uncertain accepted failure retains its existing no-repeat authority.
                    match outcome {
                        Ok(response) => self.after.is_none_or(|at| response.received >= at),
                        Err(failure) => self.after.is_none() || !failure.exchange.definitive,
                    }
                })
                .cloned()
        };
        let gate = {
            let mut state = self.state.lock().await;
            if let Some(outcome) = retained(&state) {
                return Admission::Cached(outcome);
            }
            state
                .providers
                .entry(entry.provider_key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        // Wait outside State, then observe the active provider's publication.
        let guard = gate.lock_owned().await;
        let state = self.state.lock().await;
        if let Some(outcome) = retained(&state) {
            Admission::Cached(outcome)
        } else {
            Admission::Ready(Some(guard))
        }
    }
    async fn publish(
        &self,
        entry: &Entry,
        outcome: std::result::Result<Arc<Response>, TargetFailure>,
    ) {
        let mut state = self.state.lock().await;
        state.outcomes.insert(self.key(entry), outcome);
        state.changes.notify_waiters();
    }
}

fn cache_key(wallet: &str, entry: &Entry) -> String {
    serde_json::to_string(&(wallet, &entry.key)).expect("serializable relay cache identity")
}
fn local_references(value: &serde_json::Value) -> Result<()> {
    match value {
        serde_json::Value::Object(fields) => {
            for (key, value) in fields {
                if key == "$ref" {
                    ensure!(
                        value.as_str().is_some_and(|v| v.starts_with("#/")),
                        "relay bootstrap requires internal schema references"
                    );
                }
                local_references(value)?;
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                local_references(value)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn configured_relay_paths_stay_out_of_startup_and_qualification_errors() {
        let dir = tempfile::tempdir().unwrap();
        let filename = "PRIVATE_RELAY.toml";
        let provider = dir.path().join(filename);
        let policy: Policy = toml::from_str("relays.GET=['PRIVATE_RELAY.toml']").unwrap();
        for contents in [None, Some("[broken")] {
            if let Some(text) = contents {
                std::fs::write(&provider, text).unwrap();
            }
            let startup = SearchRelay::load(&policy, &dir.path().join("deployment.toml"))
                .await
                .err()
                .unwrap();
            let preparation = qualification_bootstrap(&provider).await.err().unwrap();
            for error in [startup, preparation] {
                assert!(!format!("{error:?}").contains(filename));
            }
        }
    }

    #[test]
    fn catalog_acceptance_requires_complete_json_and_refuses_target_challenges() {
        let mut response = Decoded {
            status: 200,
            headers: Default::default(),
            body: b"{}".to_vec(),
            truncated: false,
            delivery_failed: false,
            final_url: "https://example.com/openapi.json".parse().unwrap(),
        };
        assert!(matches!(
            Contract::Catalog.decision(&response),
            Decision::Accept
        ));
        let mut deep = serde_json::Value::Null;
        for _ in 0..65 {
            deep = serde_json::json!([deep]);
        }
        response.body = serde_json::to_vec(&deep).unwrap();
        assert!(matches!(
            Contract::Catalog.decision(&response),
            Decision::Terminal(RelayReason::CatalogComplexity)
        ));
        for invalid in [
            "[".repeat(128),
            format!(r#"["{}","escaped \"[",1e400]"#, "[".repeat(128)),
        ] {
            response.body = invalid.into_bytes();
            assert!(matches!(
                Contract::Catalog.decision(&response),
                Decision::Next(RelayReason::CatalogParse)
            ));
        }
        response.body = b"incomplete JSON".to_vec();
        assert!(matches!(
            Contract::Catalog.decision(&response),
            Decision::Next(RelayReason::CatalogParse)
        ));
        response.status = 403;
        assert!(matches!(
            Contract::Catalog.decision(&response),
            Decision::Next(RelayReason::HttpStatus)
        ));
        response.status = 402;
        assert!(matches!(
            Contract::Catalog.decision(&response),
            Decision::Terminal(RelayReason::TargetPaymentRequired)
        ));
        response.headers.insert(
            "payment-required",
            "untrusted target challenge".parse().unwrap(),
        );
        assert!(matches!(
            Contract::Catalog.decision(&response),
            Decision::Terminal(RelayReason::TargetPaymentRequired)
        ));
    }

    #[test]
    fn outer_limit_never_clamps_larger_spec_limit_below_target_limit() {
        let cfg = Config {
            base_url: Some("https://relay.example.com".into()),
            max_response_bytes: 16 * 1024 * 1024,
            ..Default::default()
        };
        let entry = Entry::new("GET", 0, Path::new("relay.toml"), cfg, Format::Curl).unwrap();
        let expected_large = (32 * 1024 * 1024) + (16 * 1024 * 1024) + (64 * 1024);
        assert_eq!(entry.outer_limit(32 * 1024 * 1024, None), expected_large);
        assert_eq!(entry.outer_limit(4 * 1024 * 1024, None), 16 * 1024 * 1024);
        let expected_at_cap = (16 * 1024 * 1024) + (8 * 1024 * 1024) + (64 * 1024);
        assert_eq!(entry.outer_limit(16 * 1024 * 1024, None), expected_at_cap);
        assert_eq!(entry.outer_limit(32 * 1024 * 1024, Some(8)), 8);
    }

    #[tokio::test]
    async fn shutdown_cancels_initial_delay_without_reporting_no_representable_relay() {
        let cfg = Config {
            base_url: Some("https://relay.example.com".into()),
            max_response_bytes: 1024,
            ..Default::default()
        };
        let entry = Entry::new("GET", 0, Path::new("relay.toml"), cfg, Format::Curl).unwrap();
        let target = TargetRequest {
            url: "https://api.example.com/openapi.json".parse().unwrap(),
            method: Method::GET,
            headers: Default::default(),
            body: None,
            allowed_origins: Default::default(),
        };
        let body = entry.format.encode(&target, 1024).unwrap().unwrap();
        let prepared = Prepared {
            entries: vec![(entry, body)],
        };
        let work = crate::server::work::Work::default();
        let work_task = work.clone();
        let task = tokio::spawn(async move {
            work_task
                .run(async move {
                    prepared
                        .acquire(
                            PaidClient::unsigned(),
                            &AcquireRequest {
                                target: &target,
                                contract: Contract::Document,
                                failure_error: TargetFailure::error,
                                budget: AcquireBudget {
                                    limit: 1024,
                                    setting: "max_spec_bytes",
                                    outer_limit: None,
                                    help_limit: 1024,
                                    timeout: None,
                                },
                                capacity: &[],
                                initial_delay: Some(crate::network::RetryAfter::BeyondClock),
                            },
                            None,
                        )
                        .await
                })
                .await
                .unwrap()
        });
        tokio::task::yield_now().await;
        tokio::time::timeout(Duration::from_secs(2), work.drain())
            .await
            .expect("drain must cancel relay initial_delay");
        let err = task.await.unwrap().err().expect("cancelled error");
        let code = RelayFailure::from_error(&err).kind();
        assert_ne!(code, "no_representable_relay");
        assert!(
            format!("{err:#}").contains("relay retry cancelled"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn dynamic_document_relay_respects_spec_limit_above_response_limit() {
        let spec_limit = 4096usize;
        let exact_prefix = r#"{"openapi":"3.1.0","pad":""#;
        let exact_suffix = r#""}"#;
        let exact_doc = format!(
            "{exact_prefix}{}{exact_suffix}",
            "x".repeat(spec_limit - exact_prefix.len() - exact_suffix.len())
        );
        assert_eq!(exact_doc.len(), spec_limit);
        let oversize_doc = format!(
            "{exact_prefix}{}{exact_suffix}",
            "x".repeat(spec_limit + 1 - exact_prefix.len() - exact_suffix.len())
        );
        assert_eq!(oversize_doc.len(), spec_limit + 1);

        let exact_body = serde_json::json!({
            "url": "https://api.example.com/openapi.json",
            "method": "GET",
            "statusCode": 200,
            "headers": {"content-type": "application/json"},
            "body": exact_doc,
            "redirectChain": [],
            "error": null,
        });
        let oversize_body = serde_json::json!({
            "url": "https://api.example.com/oversize.json",
            "method": "GET",
            "statusCode": 200,
            "headers": {"content-type": "application/json"},
            "body": oversize_doc,
            "redirectChain": [],
            "error": null,
        });
        let app = axum::Router::new().route(
            "/curl",
            axum::routing::post(move |axum::Json(req): axum::Json<serde_json::Value>| {
                let exact_body = exact_body.clone();
                let oversize_body = oversize_body.clone();
                async move {
                    if req["url"]
                        .as_str()
                        .is_some_and(|u| u.ends_with("oversize.json"))
                    {
                        axum::Json(oversize_body)
                    } else {
                        axum::Json(exact_body)
                    }
                }
            }),
        );
        let listener = crate::test_tls::listener().await;
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let relay_cfg = Config {
            max_response_bytes: 1024,
            ..Default::default()
        };
        let relay =
            SearchRelay::fixture(format!("https://{addr}/curl"), relay_cfg).with_policy(Policy {
                provider_metadata: true,
                ..Default::default()
            });
        let payer = crate::payment::Payer::new(
            &format!("{:064x}", 31),
            crate::payment::SpendPolicy { max_atomic: None },
        )
        .unwrap();
        let client = PaidClient::new(payer).with_download_limits(1024, 1024);
        let origin_failure = || {
            crate::network::acquisition::Failure::status(
                anyhow::anyhow!("origin blocked"),
                StatusCode::FORBIDDEN,
                &reqwest::header::HeaderMap::new(),
            )
        };
        // Exact target size succeeds even though the JSON envelope exceeds spec_limit.
        let exact_options = document::Options::new(
            "https://api.example.com/openapi.json",
            crate::network::IsolationId::bootstrap(),
            spec_limit,
            "max_spec_bytes",
        );
        let doc = document::prepare_fallback(&relay, &exact_options)
            .unwrap()
            .unwrap()
            .acquire(&client, origin_failure())
            .await
            .unwrap();
        assert_eq!(doc.status, StatusCode::OK);
        assert_eq!(doc.body.len(), spec_limit);

        // One byte over the decoded target limit fails attributing max_spec_bytes.
        let oversize_options = document::Options::new(
            "https://api.example.com/oversize.json",
            crate::network::IsolationId::bootstrap(),
            spec_limit,
            "max_spec_bytes",
        );
        let err = document::prepare_fallback(&relay, &oversize_options)
            .unwrap()
            .unwrap()
            .acquire(&client, origin_failure())
            .await
            .unwrap_err();
        let limit = err
            .downcast_ref::<crate::limits::DownloadLimit>()
            .expect("download limit error");
        assert_eq!(limit.setting, "max_spec_bytes");
        assert_eq!(limit.limit, spec_limit);
        server.abort();
    }
}
