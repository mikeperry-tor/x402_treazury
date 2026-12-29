//! Bounded initial catalog loading and retained relay continuations for serving.
use super::catalog_evidence::{self, State};
use super::{EffectiveBindings, MetaConfig, SendToolsRule, Source, SourceConfig};
use crate::catalog;
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, instrument::WithSubscriber};

type DownloadKey = (
    String,
    Option<Duration>,
    usize,
    crate::network::IsolationId,
    crate::network::HttpPolicy,
    Option<std::path::PathBuf>,
    bool,
    catalog::CacheLifetime,
    Option<String>,
);
type Document = Arc<catalog::LoadedCatalog>;

#[derive(Clone)]
struct DeferredDocument(Arc<DeferredLoad>);
struct DeferredLoad {
    config: catalog::Config,
    origin_phase: catalog::CatalogPhase,
    prepared: OnceCell<std::result::Result<PreparedDocument, SharedFailure>>,
    prepare_state: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
    cancel: CancellationToken,
}
impl DeferredLoad {
    fn new(config: catalog::Config) -> Self {
        Self {
            config,
            origin_phase: catalog::CatalogPhase::new(),
            prepared: OnceCell::new(),
            prepare_state: Mutex::new(None),
            cancel: CancellationToken::new(),
        }
    }
}
enum PreparedDocument {
    Ready(Document),
    Relay(Box<catalog::RelayContinuation>),
}
impl DeferredDocument {
    async fn resume(
        &self,
        gate: Arc<crate::network::DiscoveryCapacity>,
        readiness: crate::discovery_relay::CatalogReadiness,
        stop: CancellationToken,
    ) -> Result<Document> {
        let prepared = self.prepare(gate.clone(), stop).await?;
        match prepared {
            Ok(PreparedDocument::Ready(document)) => Ok(document.clone()),
            Ok(PreparedDocument::Relay(pending)) => {
                Ok(Arc::new(pending.resume_when_ready(gate, readiness).await?))
            }
            Err(error) => Err(anyhow::Error::new(error.clone())),
        }
    }

    async fn prepare(
        &self,
        gate: Arc<crate::network::DiscoveryCapacity>,
        stop: CancellationToken,
    ) -> Result<&std::result::Result<PreparedDocument, SharedFailure>> {
        if let Some(prepared) = self.0.prepared.get() {
            return Ok(prepared);
        }
        let mut done = {
            let mut slot = self.0.prepare_state.lock().expect("deferred prepare lock");
            if let Some(rx) = slot.as_ref() {
                rx.clone()
            } else {
                let (tx, rx) = tokio::sync::watch::channel(false);
                *slot = Some(rx.clone());
                let load = self.0.clone();
                let cancel = load.cancel.clone();
                // Run the shared download under a runtime-owned task so
                // cancelling one orphaned alias never aborts sibling waiters.
                tokio::spawn(
                    async move {
                        let outcome = tokio::select! {
                            biased;
                            _ = stop.cancelled() => None,
                            _ = cancel.cancelled() => None,
                            result = catalog::prepare_json_discovery_tracked(
                                &load.config,
                                crate::network::global(),
                                Some(gate),
                                Some(&load.origin_phase),
                            ) => Some(
                                result
                                    .map(|prepared| match prepared {
                                        catalog::CatalogLoad::Ready(document) => {
                                            PreparedDocument::Ready(Arc::new(document))
                                        }
                                        catalog::CatalogLoad::RelayPending(pending) => {
                                            PreparedDocument::Relay(pending)
                                        }
                                    })
                                    .map_err(SharedFailure::capture),
                            ),
                        };
                        if let Some(outcome) = outcome {
                            let _ = load.prepared.set(outcome);
                        }
                        let _ = tx.send(true);
                    }
                    .in_current_span()
                    .with_current_subscriber(),
                );
                rx
            }
        };
        if done.wait_for(|finished| *finished).await.is_err() {
            anyhow::bail!("deferred catalog download task exited unexpectedly");
        }
        self.0
            .prepared
            .get()
            .context("deferred catalog download cancelled")
    }

    fn cancel(&self) {
        self.0.cancel.cancel();
    }
}
impl std::fmt::Debug for DeferredDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("deferred remote catalog")
    }
}
#[derive(Clone, Debug)]
pub(super) struct PendingSource {
    send_tools: Option<Vec<SendToolsRule>>,
    pub config: catalog::Config,
    pub dependency: crate::discovery_relay::CatalogDependency,
    relay_phase: catalog::CatalogPhase,
    document: DeferredDocument,
}
impl PendingSource {
    pub(super) fn is_relay_blocked(&self) -> bool {
        self.dependency.is_relay_blocked()
    }
    pub(super) fn effective_stage(&self) -> catalog::CatalogStage {
        if self.dependency.waiting_for_relay_funds {
            return catalog::CatalogStage::AwaitingRelayFunds;
        }
        let relay = self.relay_phase.get();
        if relay != catalog::CatalogStage::Starting {
            return relay;
        }
        self.document.0.origin_phase.get()
    }
    #[cfg(test)]
    pub(super) fn set_origin_stage_for_test(&self, stage: catalog::CatalogStage) {
        self.document.0.origin_phase.set(stage);
    }
    #[cfg(test)]
    pub(super) fn set_relay_stage_for_test(&self, stage: catalog::CatalogStage) {
        self.relay_phase.set(stage);
    }
    pub(super) fn shares_download(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.document.0, &other.document.0)
    }
    pub(super) fn cancel_shared_download(&self) {
        self.document.cancel();
    }
    #[cfg(test)]
    pub(super) fn replace_config_for_test(&mut self, config: catalog::Config) {
        self.document = DeferredDocument(Arc::new(DeferredLoad::new(config.clone())));
        self.relay_phase = catalog::CatalogPhase::new();
        self.config = config;
    }

    pub async fn resume(
        &self,
        id: &str,
        gate: Arc<crate::network::DiscoveryCapacity>,
        mut readiness: crate::discovery_relay::CatalogReadiness,
        stop: CancellationToken,
    ) -> Result<(Source, Option<tokio::sync::oneshot::Sender<()>>)> {
        readiness.phase = Some(self.relay_phase.clone());
        let document = self.document.resume(gate.clone(), readiness, stop).await?;
        let mut acquired = (*document).clone();
        let mut source = Source::from_document(id, self.config.clone(), document)?
            .with_send_tools(id, self.send_tools.clone())?;
        if !source.tools.is_empty() {
            acquired.commit().await;
        }
        for tool in &mut source.tools {
            tool.catalog_hints = acquired.hints.clone();
        }
        let pricing = source.prepare_pricing(Some(gate));
        Ok((source, pricing))
    }
}

// Alias waiters share only the safe diagnostic and the original warm-up decision.
#[derive(Clone, Debug)]
struct SharedFailure {
    diagnostic: catalog::diagnostics::Failure,
    exchange: crate::payment::error::ExchangeError,
    remote: bool,
}
impl SharedFailure {
    fn capture(error: anyhow::Error) -> Self {
        Self {
            remote: warm_remote_failure(&error),
            exchange: crate::payment::error::ExchangeError::capture(&error),
            diagnostic: catalog::diagnostics::Failure::from_error(&error, "acquisition"),
        }
    }
}
impl std::fmt::Display for SharedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.exchange.cause {
            crate::payment::error::Cause::Limit(limit) => write!(f, "{limit}"),
            _ => f.write_str(self.diagnostic.reason),
        }
    }
}
impl std::error::Error for SharedFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.exchange)
    }
}

pub(super) fn catalog_failure(
    error: &anyhow::Error,
    stage: &'static str,
) -> catalog::diagnostics::Failure {
    match error.downcast_ref::<SharedFailure>() {
        Some(shared) => shared.diagnostic,
        None => catalog::diagnostics::Failure::from_error(error, stage),
    }
}
#[derive(Clone, Debug)]
enum Download {
    Ready(Document),
    Deferred(DeferredDocument),
}
enum SourceLoad {
    Ready(Source, Option<tokio::sync::oneshot::Sender<()>>),
    Pending(PendingSource),
}
type DownloadResult = std::result::Result<Download, SharedFailure>;

/// One deployment load, one immutable network policy/runtime. Retain parsed remote
/// documents only for this load; aliases still generate/filter/bind independently.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CatalogPurpose {
    #[default]
    Inspection,
    Serving,
    Warming,
    Qualification,
}
impl CatalogPurpose {
    pub(super) fn for_current_operation(self) -> Self {
        if crate::qualification::active() {
            Self::Qualification
        } else if catalog_evidence::collecting() {
            Self::Inspection
        } else {
            self
        }
    }
}

#[derive(Default)]
struct SharedDownload {
    // All sources finish configuration before any shared download starts.
    revisions: Mutex<BTreeMap<String, String>>,
    phase: catalog::CatalogPhase,
    claimed: std::sync::atomic::AtomicBool,
    result: OnceCell<DownloadResult>,
}

#[derive(Default)]
struct Downloads {
    defer: bool,
    purpose: CatalogPurpose,
    all_tools: bool,
    relay: crate::discovery_relay::Relays,
    entries: Mutex<BTreeMap<DownloadKey, Arc<SharedDownload>>>,
    cache_directory: Option<std::path::PathBuf>,
    direct_warm_target: Option<crate::network::NetworkPolicy>,
    force_refresh: bool,
    gate: Option<Arc<crate::network::DiscoveryCapacity>>,
}
impl Downloads {
    async fn configure(
        &self,
        id: &str,
        source: &SourceConfig,
        path: &Path,
        warn: bool,
    ) -> Result<catalog::Config> {
        let cfg = crate::config::resolve(source.provider.clone(), path)
            .await
            .with_context(|| format!("source {id}"))?
            .settings;
        self.configure_resolved(id, cfg, warn).await
    }

    async fn configure_resolved(
        &self,
        id: &str,
        mut cfg: catalog::Config,
        warn: bool,
    ) -> Result<catalog::Config> {
        cfg.allow_empty_selection = matches!(
            self.purpose.for_current_operation(),
            CatalogPurpose::Serving | CatalogPurpose::Warming
        );
        let revision = crate::http_cache::configuration_revision(&cfg);
        cfg.cache_revisions = BTreeMap::from([(id.to_owned(), revision.clone())]);
        if self.all_tools {
            cfg.use_recommended_tools = false;
        }
        cfg.discovery_source = Some(id.to_owned());
        cfg.relay_fallback = self.relay.get(id).cloned();
        cfg.http_cache_directory = self.cache_directory.clone();
        cfg.http_cache_direct_warm_target = self.direct_warm_target.clone();
        cfg.catalog_cache_force_refresh = self.force_refresh;
        if warn {
            crate::provider_status::warn(id, &cfg);
        }
        if cfg.prefix.is_none() {
            cfg.prefix = Some(id.to_owned());
        }
        if cfg.spec.starts_with("http") {
            let _ = crate::network::IsolationId::discovery(&cfg.spec)?;
        }
        ensure!(
            cfg.read_timeout_seconds
                .map(Duration::from_secs_f64)
                .is_none_or(|t| t >= Duration::from_millis(1)),
            "HTTP read inactivity timeout must be at least 1ms"
        );
        if cfg.spec.starts_with("https://") || cfg.spec.starts_with("http://") {
            self.shared_entry(Self::download_key(&cfg)?)
                .revisions
                .lock()
                .expect("catalog revisions poisoned")
                .insert(id.to_owned(), revision);
        }
        Ok(cfg)
    }
    fn download_key(cfg: &catalog::Config) -> Result<DownloadKey> {
        // Exact URL (including query), requested timeout and byte limit are deliberately
        // conservative. Never let a permissive alias bypass another alias's policy.
        Ok((
            cfg.spec.clone(),
            cfg.read_timeout_seconds.map(Duration::from_secs_f64),
            cfg.max_spec_bytes,
            crate::network::IsolationId::discovery(&cfg.spec)?,
            cfg.transport(),
            cfg.http_cache_directory.clone(),
            cfg.http_cache_enabled,
            cfg.catalog_cache_ttl_seconds,
            cfg.relay_fallback.as_ref().map(|r| r.key.clone()),
        ))
    }
    fn shared_entry(&self, key: DownloadKey) -> Arc<SharedDownload> {
        self.entries
            .lock()
            .expect("catalog download map poisoned")
            .entry(key)
            .or_default()
            .clone()
    }
    fn catalog_phase(&self, cfg: &catalog::Config) -> catalog::CatalogPhase {
        if (cfg.spec.starts_with("https://") || cfg.spec.starts_with("http://"))
            && let Ok(key) = Self::download_key(cfg)
        {
            self.shared_entry(key).phase.clone()
        } else {
            catalog::CatalogPhase::new()
        }
    }
    async fn load(&self, id: &str, cfg: &catalog::Config) -> Result<Download> {
        if crate::qualification::active() {
            let bytes = crate::qualification::read_frozen(
                Path::new(&cfg.spec),
                &format!("source-{id}.json"),
                super::QUALIFICATION_SNAPSHOT_BYTES,
            )
            .await?;
            let document = Arc::new(catalog::parse_document(&bytes)?);
            return Ok(Download::Ready(Arc::new(document.into())));
        }
        if !(cfg.spec.starts_with("https://") || cfg.spec.starts_with("http://")) {
            return Ok(Download::Ready(Arc::new(
                catalog::load_json_discovery_bounded(cfg, crate::network::global(), None).await?,
            )));
        }
        let key = Self::download_key(cfg)?;
        let entry = self.shared_entry(key);
        if entry
            .claimed
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            tracing::debug!(target: "x402_treazury::startup", source = id, cache = "shared_load",
                "Sharing compatible catalog download or parsed document");
        }
        // No detached tasks: cancellation drops the initializer and its HTTP request.
        entry
            .result
            .get_or_init(|| async {
                let mut config = cfg.clone();
                config.cache_revisions.extend(
                    entry
                        .revisions
                        .lock()
                        .expect("catalog revisions poisoned")
                        .clone(),
                );
                if self.defer {
                    config.wait_for_startup_socks = true;
                    Ok(Download::Deferred(DeferredDocument(Arc::new(
                        DeferredLoad::new(config),
                    ))))
                } else {
                    catalog::load_json_discovery_tracked(
                        &config,
                        crate::network::global(),
                        self.gate.clone(),
                        Some(&entry.phase),
                    )
                    .await
                    .map(|document| Download::Ready(Arc::new(document)))
                    .map_err(SharedFailure::capture)
                }
            })
            .await
            .clone()
            .map_err(anyhow::Error::new)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct StartupConfig {
    pub catalog_concurrency: usize,
}
impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            catalog_concurrency: 2,
        }
    }
}
impl StartupConfig {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.catalog_concurrency),
            "startup.catalog_concurrency must be in 1..64"
        );
        Ok(())
    }
}

// A dropped request future must also leave visible evidence (failure or caller cancellation).
struct Progress<'a> {
    source: &'a str,
    phase: &'static str,
    started: Instant,
    finished: bool,
}
impl Drop for Progress<'_> {
    fn drop(&mut self) {
        if !self.finished {
            catalog_evidence::record(self.source, State::Cancelled, self.phase, None);
            tracing::warn!(target: "x402_treazury::startup", source = self.source,
                phase = self.phase, elapsed_ms = self.started.elapsed().as_millis() as u64,
                "Startup source work cancelled; no partial inventory published");
        }
    }
}

#[derive(Debug)]
struct RemoteCatalogUnavailable {
    prefix: String,
}
impl std::fmt::Display for RemoteCatalogUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote catalog unavailable")
    }
}
impl std::error::Error for RemoteCatalogUnavailable {}

#[derive(Debug)]
pub(super) struct ReservedBuiltinNamespace(String);
impl std::fmt::Display for ReservedBuiltinNamespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider tool uses a reserved built-in namespace")
    }
}
impl std::error::Error for ReservedBuiltinNamespace {}

#[allow(clippy::too_many_arguments)]
pub(super) async fn load(
    config: &MetaConfig,
    bindings: &EffectiveBindings,
    path: &Path,
    purpose: CatalogPurpose,
    relay: crate::discovery_relay::Relays,
    defer: bool,
    all_tools: bool,
    capacity: Arc<crate::network::DiscoveryCapacity>,
) -> Result<(
    BTreeMap<String, Source>,
    BTreeMap<String, String>,
    BTreeMap<String, PendingSource>,
    Vec<tokio::sync::oneshot::Sender<()>>,
)> {
    let started = Instant::now();
    let total = config.sources.len();
    catalog_evidence::register(config.sources.keys())?;
    let limit = config.startup.catalog_concurrency;
    tracing::info!(target: "x402_treazury::startup", total, concurrency = limit, defer_relay = defer, "Loading initial catalogs");
    let downloads = Downloads {
        purpose,
        defer,
        all_tools,
        relay,
        gate: Some(capacity),
        direct_warm_target: None,
        force_refresh: false,
        entries: Mutex::default(),
        cache_directory: config
            .treasury
            .as_ref()
            .filter(|t| {
                t.state_dir.is_dir()
                    && !catalog_evidence::collecting()
                    && !crate::qualification::active()
            })
            .map(|t| t.state_dir.join("http-cache")),
    };
    let mut loads = Vec::with_capacity(total);
    for (id, source) in &config.sources {
        let used = bindings.0.values().any(|sources| sources.contains_key(id));
        let cfg = downloads
            .configure(
                id,
                source,
                path,
                purpose != CatalogPurpose::Inspection && used,
            )
            .await;
        let downloads = &downloads;
        loads.push(async move { (id, load_one(id, source, cfg, downloads).await) });
    }
    // Logical owners may wait for server delays without occupying download slots.
    let mut pending = stream::iter(loads).buffer_unordered(total.max(1));
    let mut sources = BTreeMap::new();
    let mut unavailable = BTreeMap::new();
    let mut deferred = BTreeMap::new();
    let mut deferred_pricing = Vec::new();
    let collect_failures = catalog_evidence::collecting();
    let mut failures = 0usize;
    let mut first_error = None;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
    heartbeat.tick().await;
    loop {
        tokio::select! {
            result = pending.next() => match result {
                Some((source_id, result)) => {
                    let (source, pricing) = match result {
                        Ok(SourceLoad::Pending(source)) => {
                            unavailable.insert(source_id.clone(), source.config.prefix.clone().expect("resolved prefix"));
                            deferred.insert(source_id.clone(), source);
                            tracing::debug!(source=source_id, state="pending", "Catalog load retained for serving");
                            continue;
                        }
                        Err(error) if purpose == CatalogPurpose::Serving && error.is::<ReservedBuiltinNamespace>() => {
                            failures += 1;
                            unavailable.insert(source_id.clone(), error.downcast_ref::<ReservedBuiltinNamespace>().expect("typed namespace failure").0.clone());
                            continue;
                        }
                        Err(error) if purpose == CatalogPurpose::Serving
                            && config.sources[source_id].allow_catalog_failure && error.is::<RemoteCatalogUnavailable>() => {
                            failures += 1;
                            unavailable.insert(source_id.clone(), error.downcast_ref::<RemoteCatalogUnavailable>().expect("typed remote failure").prefix.clone());
                            continue;
                        }
                        Ok(SourceLoad::Ready(source, pricing)) => (source, pricing),
                        Err(error) if collect_failures => {
                            failures += 1;
                            if first_error.is_none() { first_error = Some(error); }
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    if let Some(pricing) = pricing {
                        deferred_pricing.push(pricing);
                    }
                    if purpose == CatalogPurpose::Serving { source.report_degradation(source_id); }
                    tracing::info!(target: "x402_treazury::startup", source = source_id, completed = sources.len() + 1, total,
                        elapsed_ms = started.elapsed().as_millis() as u64, "Catalog ready");
                    sources.insert(source_id.clone(), source);
                }
                None => break,
            },
            _ = heartbeat.tick() => {
                let uses_tor = crate::network::global().policy.mode == crate::network::Mode::Tor;
                let active_tor_slots = uses_tor
                    .then(|| downloads.gate.as_deref().map(|gate| gate.active_slots()))
                    .flatten();
                let tor_slot_limit = uses_tor
                    .then(|| downloads.gate.as_deref().map(|gate| gate.limit()))
                    .flatten();
                tracing::debug!(
                    target: "x402_treazury::startup",
                    completed = sources.len(),
                    total,
                    failed = failures,
                    remaining = total - sources.len() - failures - deferred.len(),
                    active_tor_slots,
                    tor_slot_limit,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "Startup waiting for catalogs; remaining count includes queued sources"
                );
            }
        }
    }
    if let Some(error) = first_error {
        tracing::warn!(target: "x402_treazury::startup", total, failed = failures,
            completed = sources.len(), "Catalog inspection finished with failures; no partial inventory published");
        return Err(error.context(format!("catalog inspection failed for {failures} of {total} sources; independent catalog results retained")));
    }
    tracing::info!(target: "x402_treazury::startup", total, ready = sources.len(), unavailable = unavailable.len() - deferred.len(), pending = deferred.len(), elapsed_ms = started.elapsed().as_millis() as u64,
    "{}", if deferred.is_empty() {
        "Initial catalog loading finished"
    } else {
        "Catalogs are still loading; each waiting MCP endpoint will start when its required catalogs are ready"
    });
    Ok((sources, unavailable, deferred, deferred_pricing))
}

async fn load_one(
    id: &str,
    source: &SourceConfig,
    cfg: Result<catalog::Config>,
    downloads: &Downloads,
) -> Result<SourceLoad> {
    let mut progress = Progress {
        source: id,
        phase: "configuration",
        started: Instant::now(),
        finished: false,
    };
    tracing::debug!(target: "x402_treazury::startup", source = id, "Catalog load started");
    let result = match cfg {
        Ok(cfg) => Source::load(id, source, cfg, &mut progress, downloads).await,
        Err(error) => Err(error),
    };
    progress.finished = true;
    if let Err(error) = &result {
        let failure = catalog_failure(error, progress.phase);
        catalog_evidence::record(id, State::Failed, failure.stage, failure.http_status);
        if downloads.purpose != CatalogPurpose::Warming {
            tracing::warn!(target: "x402_treazury::startup", source = id, phase = progress.phase,
            category = "catalog_unavailable",
            failure_stage = failure.stage, reason = failure.reason,
            http_status = failure.http_status,
            elapsed_ms = progress.started.elapsed().as_millis() as u64,
            collecting_independent_results = catalog_evidence::collecting(),
            "The provider catalog could not load, so this source's tools are unavailable. {}", failure.reason);
        }
    } else if matches!(result, Ok(SourceLoad::Ready(_, _))) {
        catalog_evidence::record(id, State::Completed, "generation", None);
    }
    result
}

impl Source {
    async fn load(
        id: &str,
        source: &SourceConfig,
        cfg: catalog::Config,
        progress: &mut Progress<'_>,
        downloads: &Downloads,
    ) -> Result<SourceLoad> {
        progress.phase = "fetch_parse";
        let fetch_started = Instant::now();
        tracing::debug!(target: "x402_treazury::startup", source = id, phase = progress.phase,
            "Loading catalog document");
        let document = downloads.load(id, &cfg)
            .instrument(tracing::debug_span!(target: "x402_treazury::startup", "catalog_download", source = id))
            .await;
        let document = document
            .map_err(|e| {
                if cfg.spec.starts_with("https://") || cfg.spec.starts_with("http://") {
                    e.context(RemoteCatalogUnavailable {
                        prefix: cfg.prefix.clone().expect("resolved prefix"),
                    })
                } else {
                    e
                }
            })
            .with_context(|| format!("source {id}: loading spec"))?;
        let document = match document {
            Download::Ready(document) => document,
            Download::Deferred(document) => {
                let mut config = cfg;
                config.wait_for_startup_socks = true;
                return Ok(SourceLoad::Pending(PendingSource {
                    send_tools: source.send_tools.clone(),
                    config,
                    dependency: Default::default(),
                    relay_phase: catalog::CatalogPhase::new(),
                    document,
                }));
            }
        };
        tracing::debug!(target: "x402_treazury::startup", source = id,
            elapsed_ms = fetch_started.elapsed().as_millis() as u64, "Catalog fetch/parse finished");
        progress.phase = "generation";
        let mut acquired = (*document).clone();
        let mut source = Self::from_document(id, cfg, document)?
            .with_send_tools(id, source.send_tools.clone())?;
        let purpose = downloads.purpose.for_current_operation();
        let allow_partial = matches!(purpose, CatalogPurpose::Serving | CatalogPurpose::Warming);
        if !allow_partial && !source.issues.is_empty() {
            return Err(catalog::IncompleteCatalog(source.issues.clone()).into());
        }
        if !matches!(
            downloads.purpose,
            CatalogPurpose::Serving | CatalogPurpose::Warming
        ) || !source.tools.is_empty()
        {
            acquired.commit().await;
        }
        for tool in &mut source.tools {
            tool.catalog_hints = acquired.hints.clone();
        }
        let pricing = if downloads.purpose.for_current_operation() == CatalogPurpose::Serving {
            if downloads.defer {
                source.config.wait_for_startup_socks = true;
                source.prepare_pricing(downloads.gate.clone())
            } else {
                source.enrich_pricing(downloads.gate.clone());
                None
            }
        } else {
            None
        };
        Ok(SourceLoad::Ready(source, pricing))
    }
    pub(super) fn report_degradation(&self, id: &str) {
        catalog::report_discarded(
            Some(id),
            self.config.prefix.as_deref().expect("resolved prefix"),
            &self.override_issues,
        );
        if !self.issues.is_empty()
            || !self.config.selection_notices.is_empty()
            || self.tools.is_empty()
        {
            let reasons: std::collections::BTreeSet<_> = self
                .issues
                .iter()
                .map(|issue| issue.reason.explanation())
                .collect();
            tracing::warn!(source=id, category="catalog_source_degraded",
                published_tools=self.tools.len(), omitted_operations=self.issues.len(),
                missing_selections=self.config.selection_notices.len(), reasons=?reasons,
                "The provider source could not publish every expected tool. Review the catalog omissions and unmatched source filters");
        }
    }
    fn enrich_pricing(&mut self, gate: Option<Arc<crate::network::DiscoveryCapacity>>) {
        if CatalogPurpose::Serving.for_current_operation() != CatalogPurpose::Serving {
            return;
        }
        crate::pricing::discovery::attach_static(
            &self.config,
            &self.document,
            &self.base_url,
            &mut self.tools,
            gate,
        );
    }
    fn prepare_pricing(
        &mut self,
        gate: Option<Arc<crate::network::DiscoveryCapacity>>,
    ) -> Option<tokio::sync::oneshot::Sender<()>> {
        if CatalogPurpose::Serving.for_current_operation() != CatalogPurpose::Serving {
            return None;
        }
        crate::pricing::discovery::prepare_static(
            &self.config,
            &self.document,
            &self.base_url,
            &mut self.tools,
            gate,
        )
    }
    pub(super) fn from_document(
        id: &str,
        mut cfg: catalog::Config,
        document: impl Into<catalog::LoadedCatalog>,
    ) -> Result<Self> {
        let document = document.into();
        document.configure_pricing(&mut cfg);
        let generation_started = Instant::now();
        let base_url: Result<String> = (|| {
            let base_url = cfg
                .base_url
                .clone()
                .or_else(|| {
                    document
                        .pointer("/servers/0/url")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned)
                })
                .with_context(|| format!("source {id}: base_url required"))?;
            let parsed = reqwest::Url::parse(&base_url)?;
            ensure!(
                matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some(),
                "source {id}: base_url must be HTTP(S)"
            );
            Ok(base_url)
        })();
        let base_url = base_url
            .map_err(|error| {
                if cfg.base_url.is_none()
                    && (cfg.spec.starts_with("https://") || cfg.spec.starts_with("http://"))
                {
                    error.context(RemoteCatalogUnavailable {
                        prefix: cfg.prefix.clone().expect("resolved prefix"),
                    })
                } else {
                    error
                }
            })
            .context(catalog::LoadStage::Configuration)?;
        cfg.resolve_cover(&base_url, crate::network::global().policy.cover_enabled())
            .context(catalog::LoadStage::Configuration)?;
        let build = if cfg.allow_empty_selection {
            catalog::build_catalog_unreported
        } else {
            catalog::build_catalog
        };
        let built = build(&cfg, &document, cfg.prefix.as_deref().unwrap())
            .map_err(|e| {
                if (cfg.spec.starts_with("https://") || cfg.spec.starts_with("http://"))
                    && !e.is::<catalog::ToolConfigurationError>()
                {
                    e.context(RemoteCatalogUnavailable {
                        prefix: cfg.prefix.clone().expect("resolved prefix"),
                    })
                } else {
                    e
                }
            })
            .context(catalog::LoadStage::Generation)
            .with_context(|| format!("source {id}: catalog generation"))?;
        if !cfg.allow_empty_selection {
            built
                .check_overrides()
                .context(catalog::LoadStage::Generation)
                .with_context(|| format!("source {id}: catalog generation"))?;
        }
        if built
            .tools
            .iter()
            .any(|tool| tool.name.starts_with(catalog::BUILTIN_TOOL_PREFIX))
        {
            return Err(anyhow::Error::new(ReservedBuiltinNamespace(
                cfg.prefix.clone().expect("resolved prefix"),
            ))
            .context(catalog::diagnostics::Problem("A provider tool uses the reserved x402_treazury_ namespace. Configure a distinct source prefix"))
            .context(catalog::LoadStage::Generation)
            .context(format!("source {id}: catalog generation")));
        }
        let mut tools = built.tools;
        let issues = built.issues;
        cfg.selection_notices = built.selection_notices;
        for tool in &mut tools {
            tool.catalog_hints = document.hints.clone();
            if let Some(expires) = document.advertised_expires {
                tool.advertised_pricing.set_expires(expires);
            }
        }
        tracing::debug!(target: "x402_treazury::startup", source = id, tools = tools.len(), omitted_operations=issues.len(),
            elapsed_ms = generation_started.elapsed().as_millis() as u64, "Catalog generation finished");
        Ok(Self {
            send_tools: None,
            legacy_bindings: built.legacy_bindings,
            tools,
            issues,
            override_issues: built.override_issues,
            base_url,
            instructions: cfg.instructions_text.clone(),
            config: cfg,
            document: document.document,
        })
    }
}

async fn catalog_cache_status(cfg: &catalog::Config) -> &'static str {
    let mut catalog_cache = if cfg.spec.starts_with("https://") || cfg.spec.starts_with("http://") {
        let slot = crate::http_cache::Slot::new(cfg, &cfg.spec, "catalog", cfg.max_spec_bytes);
        match if let Some(slot) = slot {
            slot.read().await
        } else {
            None
        } {
            Some(entry) if entry.metadata.fresh() => "fresh",
            Some(_) => "requires_revalidation",
            None => "not_stored",
        }
    } else {
        "local_file"
    };
    for slot in crate::discovery_relay::slots(cfg, &cfg.spec, "catalog", cfg.max_spec_bytes) {
        if slot.read().await.is_some_and(|e| e.metadata.fresh()) {
            catalog_cache = "fresh_via_relay";
            break;
        }
    }
    catalog_cache
}

pub(super) async fn warm(
    config: &MetaConfig,
    sources: BTreeMap<String, catalog::Config>,
    direct: bool,
    relay: crate::discovery_relay::Relays,
) -> Result<Vec<super::cache_warm::CacheWarmSource>> {
    let downloads = Downloads {
        purpose: CatalogPurpose::Warming,
        defer: false,
        all_tools: false,
        relay,
        gate: Some(Arc::new(crate::network::DiscoveryCapacity::new(
            config.startup.catalog_concurrency,
        ))),
        entries: Mutex::default(),
        cache_directory: config
            .treasury
            .as_ref()
            .map(|t| t.state_dir.join("http-cache")),
        direct_warm_target: direct.then(|| config.network.clone()),
        force_refresh: true,
    };
    // Finish all locally detectable configuration checks before starting acquisition.
    let total = sources.len();
    let mut configured = Vec::with_capacity(total);
    for (id, cfg) in sources {
        let cfg = downloads.configure_resolved(&id, cfg, false).await?;
        configured.push((id, cfg));
    }
    let mut loads = Vec::with_capacity(configured.len());
    let mut remaining: BTreeMap<String, WarmProgress> = BTreeMap::new();
    let uses_tor = !direct && config.network.mode == crate::network::Mode::Tor;
    tracing::info!(target: "x402_treazury::startup", category = "catalog_warm_start", total,
        "Warming selected catalogs");
    for (id, cfg) in configured {
        let catalog_phase = downloads.catalog_phase(&cfg);
        let pricing_phase = catalog::CatalogPhase::new();
        remaining.insert(
            id.clone(),
            WarmProgress {
                catalog_phase,
                pricing_phase: pricing_phase.clone(),
            },
        );
        let downloads = &downloads;
        loads.push(async move {
            let remote = cfg.spec.starts_with("https://") || cfg.spec.starts_with("http://");
            let result =
                warm_source(&id, &config.sources[&id], cfg, downloads, pricing_phase).await;
            (id, remote, result)
        });
    }
    let mut pending = stream::iter(loads).buffer_unordered(total.max(1));
    let mut results = Vec::new();
    let mut local_error = None;
    let mut idle_stall_heartbeats = 0u32;
    let heartbeat = tokio::time::sleep(CATALOG_PROGRESS_INTERVAL);
    tokio::pin!(heartbeat);
    loop {
        let item = tokio::select! {
            biased;
            item = pending.next() => item,
            _ = &mut heartbeat, if !remaining.is_empty() => {
                report_warming_progress(
                    results.len(),
                    total,
                    &remaining,
                    downloads.gate.as_deref(),
                    uses_tor,
                    &mut idle_stall_heartbeats,
                );
                heartbeat
                    .as_mut()
                    .reset(tokio::time::Instant::now() + CATALOG_PROGRESS_INTERVAL);
                continue;
            }
        };
        let Some((id, remote, result)) = item else {
            break;
        };
        remaining.remove(&id);
        idle_stall_heartbeats = 0;
        heartbeat
            .as_mut()
            .reset(tokio::time::Instant::now() + CATALOG_PROGRESS_INTERVAL);
        let result = match result {
            Ok(result) => result,
            Err(error) if remote && warm_remote_failure(&error) => {
                let failure = catalog_failure(&error, "acquisition");
                super::cache_warm::CacheWarmSource {
                    source: id,
                    status: "unavailable",
                    catalog_cache: None,
                    omissions: Vec::new(),
                    selection_notices: Vec::new(),
                    override_issues: Vec::new(),
                    failure: Some(failure.into()),
                    pricing: None,
                }
            }
            Err(error) => {
                if local_error.is_none() {
                    local_error = Some(error);
                }
                continue;
            }
        };
        result.report(results.len() + 1, total);
        results.push(result);
    }
    if let Some(error) = local_error {
        return Err(error);
    }
    results.sort_by(|a, b| a.source.cmp(&b.source));
    Ok(results)
}

pub(super) const CATALOG_PROGRESS_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(30);
const MAX_LOGGED_CATALOG_ITEMS: usize = 8;

struct WarmProgress {
    catalog_phase: catalog::CatalogPhase,
    pricing_phase: catalog::CatalogPhase,
}

impl WarmProgress {
    fn effective_stage(&self) -> catalog::CatalogStage {
        let pricing = self.pricing_phase.get();
        if pricing != catalog::CatalogStage::Starting {
            pricing
        } else {
            self.catalog_phase.get()
        }
    }
}

pub(super) fn format_pending_stages(
    counts: &BTreeMap<catalog::CatalogStage, usize>,
) -> Option<String> {
    (!counts.is_empty()).then(|| {
        counts
            .iter()
            .map(|(stage, count)| format!("{}={count}", stage.label()))
            .collect::<Vec<_>>()
            .join(",")
    })
}

pub(super) fn maybe_ramp_tor_capacity(
    gate: &crate::network::DiscoveryCapacity,
    pending_stages: &BTreeMap<catalog::CatalogStage, usize>,
) {
    if !pending_stages.contains_key(&catalog::CatalogStage::WaitingForTorSlot) {
        return;
    }
    if let Some(new_limit) = gate.add_stall_permit() {
        tracing::info!(
            target: "x402_treazury::startup",
            category = "catalog_concurrency_ramped",
            active_tor_slots = gate.active_slots(),
            tor_slot_limit = new_limit,
            max_tor_slot_limit = gate.max_limit(),
            "Catalog downloads are stalled with all Tor slots occupied; raised Tor catalog concurrency limit for this run to allow queued catalogs to proceed"
        );
    }
}

pub(super) fn has_unparked_pending_stage(counts: &BTreeMap<catalog::CatalogStage, usize>) -> bool {
    counts.keys().any(|stage| {
        !matches!(
            stage,
            catalog::CatalogStage::RetryDelay
                | catalog::CatalogStage::AwaitingRelayFunds
                | catalog::CatalogStage::WaitingForSocks
        )
    })
}

pub(super) fn update_idle_stall(idle_heartbeats: &mut u32, idle_now: bool) -> bool {
    if idle_now {
        *idle_heartbeats = idle_heartbeats.saturating_add(1);
        *idle_heartbeats >= 2 && (*idle_heartbeats).is_multiple_of(2)
    } else {
        *idle_heartbeats = 0;
        false
    }
}

pub(super) fn format_bounded_list<'a>(items: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut iter = items.into_iter();
    let mut shown = Vec::with_capacity(MAX_LOGGED_CATALOG_ITEMS);
    let mut overflow = 0usize;
    for item in &mut iter {
        if shown.len() < MAX_LOGGED_CATALOG_ITEMS {
            shown.push(item);
        } else {
            overflow += 1;
        }
    }
    if shown.is_empty() {
        return None;
    }
    if overflow > 0 {
        Some(format!("{},+{overflow}", shown.join(",")))
    } else {
        Some(shown.join(","))
    }
}

fn report_warming_progress(
    completed: usize,
    total: usize,
    remaining: &BTreeMap<String, WarmProgress>,
    gate: Option<&crate::network::DiscoveryCapacity>,
    uses_tor: bool,
    idle_stall_heartbeats: &mut u32,
) {
    let mut downloading = Vec::new();
    let mut pending = Vec::new();
    let mut pending_stage_counts: BTreeMap<catalog::CatalogStage, usize> = BTreeMap::new();
    for (id, progress) in remaining {
        let stage = progress.effective_stage();
        if stage.is_downloading() {
            downloading.push(id.as_str());
        } else {
            pending.push(id.as_str());
            *pending_stage_counts.entry(stage).or_default() += 1;
        }
    }
    if uses_tor && let Some(gate) = gate {
        maybe_ramp_tor_capacity(gate, &pending_stage_counts);
    }
    let downloading = format_bounded_list(downloading);
    let pending = format_bounded_list(pending);
    let pending_stages = format_pending_stages(&pending_stage_counts);
    let active_tor_slots = uses_tor
        .then(|| gate.map(|gate| gate.active_slots()))
        .flatten();
    let tor_slot_limit = uses_tor.then(|| gate.map(|gate| gate.limit())).flatten();
    let idle_now = uses_tor
        && active_tor_slots == Some(0)
        && downloading.is_none()
        && has_unparked_pending_stage(&pending_stage_counts);
    if update_idle_stall(idle_stall_heartbeats, idle_now) {
        tracing::warn!(
            target: "x402_treazury::startup",
            category = "catalog_warm_stalled",
            completed,
            total,
            pending = pending.as_deref(),
            pending_stages = pending_stages.as_deref(),
            active_tor_slots,
            tor_slot_limit,
            "Catalog warming has pending sources with no active Tor downloads for 60s; cause is local or outside the Tor concurrency gate; check logs with RUST_LOG=x402_treazury=debug or restart"
        );
    }
    tracing::info!(
        target: "x402_treazury::startup",
        category = "catalog_warm_progress",
        completed,
        total,
        downloading = downloading.as_deref(),
        pending = pending.as_deref(),
        pending_stages = pending_stages.as_deref(),
        active_tor_slots,
        tor_slot_limit,
        "Still warming catalogs ({completed}/{total} complete)"
    );
}

fn warm_remote_failure(error: &anyhow::Error) -> bool {
    if let Some(shared) = error.downcast_ref::<SharedFailure>() {
        return shared.remote;
    }
    let local_configuration = error
        .downcast_ref::<catalog::LoadStage>()
        .is_some_and(|stage| stage.label() == "configuration")
        && !error.is::<RemoteCatalogUnavailable>();
    !local_configuration
        && !error.is::<catalog::LocalCatalogFailure>()
        && !error.is::<catalog::ToolConfigurationError>()
        && !error.is::<tokio::task::JoinError>()
        && !error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_builder)
}

async fn warm_source(
    id: &str,
    source_config: &SourceConfig,
    cfg: catalog::Config,
    downloads: &Downloads,
    pricing_phase: catalog::CatalogPhase,
) -> Result<super::cache_warm::CacheWarmSource> {
    use super::cache_warm::{CacheWarmPricing, CacheWarmSource};
    let SourceLoad::Ready(mut source, _) = load_one(id, source_config, Ok(cfg), downloads).await?
    else {
        anyhow::bail!("cache warming cannot defer catalog discovery");
    };
    let pricing_config = &source.config.pricing;
    let mut pricing = CacheWarmPricing {
        status: match pricing_config {
            None => "not_configured",
            Some(_) if !source.tools.iter().any(|tool| tool.help_url.is_none()) => "not_attempted",
            Some(cfg) if cfg.source == "catalog" => "catalog",
            Some(_) => "ready",
        },
        failure: None,
        catalog_cache: None,
    };
    if let Err(error) = crate::pricing::discovery::refresh_static_tracked(
        &source.config,
        &source.document,
        &source.base_url,
        &mut source.tools,
        downloads.gate.clone(),
        Some(pricing_phase),
    )
    .await
    {
        if !warm_remote_failure(&error) {
            return Err(error);
        }
        let failure = catalog_failure(&error, "pricing");
        pricing.status = "unavailable";
        pricing.failure = Some(failure.into());
    }
    if pricing.status == "ready"
        && let Some(pricing_config) = pricing_config
    {
        let mut cfg = source.config.clone();
        cfg.spec = pricing_config.source.clone();
        pricing.catalog_cache = Some(catalog_cache_status(&cfg).await);
    }
    let catalog_cache = catalog_cache_status(&source.config).await;
    source
        .override_issues
        .retain(catalog::OverrideIssue::discarded);
    let status = if source.tools.is_empty() {
        "unavailable"
    } else if !source.issues.is_empty()
        || !source.config.selection_notices.is_empty()
        || !source.override_issues.is_empty()
    {
        "partial"
    } else {
        "ready"
    };
    Ok(CacheWarmSource {
        source: id.to_owned(),
        status,
        catalog_cache: Some(catalog_cache),
        omissions: source.issues,
        selection_notices: source.config.selection_notices,
        override_issues: source.override_issues,
        failure: None,
        pricing: Some(pricing),
    })
}

#[cfg(test)]
mod cache_acceptance_tests;
#[cfg(test)]
mod warm_tests;

#[cfg(test)]
mod deferred_tests {
    use super::*;

    #[test]
    fn acquired_advertised_expiry_reaches_static_tools_without_observed_cache() {
        let cfg: catalog::Config = toml::from_str(
            r#"
            spec = "https://api.example.com/openapi.json"
            base_url = "https://api.example.com"
            prefix = "priced"
            [pricing]
            source = "catalog"
            format = "payment-info"
            unit = "call"
            usd_as_usdc = true
        "#,
        )
        .unwrap();
        let document = Arc::new(serde_json::json!({"paths":{"/read":{"get":{
            "x-payment-info":{"price":{"currency":"USD","amount":"0.01"}}
        }}}}));
        for (expires, expected) in [
            (
                crate::http_cache::now() + 604800,
                Some(alloy_primitives::U256::from(10000)),
            ),
            (0, None),
        ] {
            let source = Source::from_document(
                "priced",
                cfg.clone(),
                catalog::LoadedCatalog {
                    document: document.clone(),
                    hints: None,
                    pending: None,
                    refresh_pricing: false,
                    advertised_expires: Some(expires),
                },
            )
            .unwrap();
            assert_eq!(source.tools[0].advertised_pricing.amount(), expected);
            assert!(source.tools[0].catalog_hints.is_none());
        }
    }

    #[tokio::test]
    async fn cached_json_can_fail_generation_with_a_safe_specific_reason() {
        if crate::test_log_capture::run_in_child(
            "deployment::startup::deferred_tests::cached_json_can_fail_generation_with_a_safe_specific_reason",
        ) {
            return;
        }
        use crate::http_cache::{Entry, Metadata, Slot};
        let dir = tempfile::tempdir().unwrap();
        let cfg = catalog::Config {
            spec: "https://example.com/private-catalog?token=secret".into(),
            base_url: Some("https://example.com".into()),
            prefix: Some("fixture".into()),
            http_cache_directory: Some(dir.path().join("cache")),
            ..Default::default()
        };
        let headers = reqwest::header::HeaderMap::from_iter([(
            reqwest::header::CACHE_CONTROL,
            "max-age=600".parse().unwrap(),
        )]);
        let metadata = Metadata::from_headers(&headers, Duration::ZERO, None).unwrap();
        let slot = Slot::new(&cfg, &cfg.spec, "catalog", cfg.max_spec_bytes).unwrap();
        slot.write(Some(Entry {
            hints: None,
            metadata,
            data: serde_json::json!({"paths":{"/read":{"get":{
                "description":"private upstream prose",
                "parameters":[{"in":"header","name":"Idempotency-Key","schema":{"type":"integer"}}]
            }}}})
            .to_string()
            .into_bytes(),
        }))
        .await;
        assert!(
            slot.read()
                .await
                .expect("cached fixture must be stored")
                .metadata
                .fresh()
        );
        let downloads = Downloads {
            defer: true,
            ..Default::default()
        };
        let Download::Deferred(document) = downloads.load("fixture", &cfg).await.unwrap() else {
            panic!("expected deferred document");
        };
        let pending = PendingSource {
            send_tools: None,
            config: cfg,
            dependency: Default::default(),
            relay_phase: catalog::CatalogPhase::new(),
            document,
        };
        let ((source, _), logs) = crate::limits::tests::capture(async {
            let (status, _) = tokio::sync::watch::channel(Default::default());
            pending
                .resume(
                    "fixture",
                    Arc::new(crate::network::DiscoveryCapacity::new(1)),
                    crate::discovery_relay::CatalogReadiness {
                        status: Some(status),
                        ..Default::default()
                    },
                    CancellationToken::new(),
                )
                .await
                .expect("serving retains the unsupported operation for inspection")
        })
        .await;
        assert!(
            logs.contains("fresh HTTP disk cache; tool generation and validation still required")
        );
        assert!(!logs.contains("private upstream prose") && !logs.contains("token=secret"));
        assert!(!source.issues.is_empty());
        assert!(source.tools.is_empty());
        assert_eq!(
            source.issues,
            vec![catalog::OperationIssue {
                method: "GET".into(),
                path: "/read".into(),
                reason: catalog::Unsupported::IdempotencyKeySchema,
            }]
        );
        let reason = catalog::omission_instructions(&source.issues).unwrap();
        assert!(reason.contains("Idempotency-Key schema"));
        assert!(!reason.contains("private upstream prose") && !reason.contains("token=secret"));
        let error = catalog::build_tools(&source.config, &source.document, "fixture").unwrap_err();
        assert!(error.is::<catalog::IncompleteCatalog>());
        assert!(
            catalog_failure(&error, "generation")
                .reason
                .contains("unsupported input contracts")
        );
    }

    #[test]
    fn shared_failures_retain_safe_stage_and_http_status() {
        let response = reqwest::Response::from(
            axum::http::Response::builder()
                .status(503)
                .body("private upstream prose")
                .unwrap(),
        );
        let error = response.error_for_status().unwrap_err();
        let shared =
            SharedFailure::capture(anyhow::Error::new(error).context(catalog::LoadStage::Headers));
        assert!(!format!("{shared:?}").contains("private upstream prose"));
        let error = anyhow::Error::new(shared).context("private source context");
        assert!(warm_remote_failure(&error));
        let failure = catalog_failure(&error, "fetch_parse");
        assert_eq!(failure.stage, "headers");
        assert_eq!(failure.http_status, Some(503));
        assert_eq!(
            failure.reason,
            "The catalog server returned an unsuccessful HTTP status"
        );

        let error = anyhow::Error::new(SharedFailure::capture(
            anyhow::anyhow!("private malformed body").context(catalog::LoadStage::Parse),
        ));
        assert_eq!(
            catalog_failure(&error, "fetch_parse").reason,
            "The catalog document is not valid JSON"
        );
    }

    #[test]
    fn shared_failure_preserves_submission() {
        let original = crate::payment::with_submission(anyhow::anyhow!("private detail"));
        let shared = anyhow::Error::new(SharedFailure::capture(original)).context("shared load");
        assert!(crate::payment::may_have_charged(&shared));
        let warning = crate::payment::error::ExchangeError::capture(&shared).to_string();
        assert_eq!(format!("{shared:#}").matches(&warning).count(), 1);
        assert!(!format!("{shared:#}").contains("private detail"));
    }

    #[tokio::test]
    async fn remote_aliases_defer_io_and_share_one_origin_request() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_util::sync::CancellationToken;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = catalog::Config {
            spec: format!("https://{}/spec", listener.local_addr().unwrap()),
            http_cache_enabled: false,
            ..Default::default()
        };
        let downloads = Downloads {
            defer: true,
            ..Default::default()
        };
        let Download::Deferred(first) = downloads.load("a", &cfg).await.unwrap() else {
            panic!("remote catalog must defer before serving");
        };
        let Download::Deferred(second) = downloads.load("b", &cfg).await.unwrap() else {
            panic!("remote alias must share deferred catalog");
        };
        assert!(Arc::ptr_eq(&first.0, &second.0));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
        let listener = crate::test_tls::from_tcp(listener);
        let entered = CancellationToken::new();
        let release = CancellationToken::new();
        let requests = Arc::new(AtomicUsize::new(0));
        let (seen, accepted, wait) = (requests.clone(), entered.clone(), release.clone());
        let app = axum::Router::new().route(
            "/spec",
            axum::routing::get(move || {
                let (seen, accepted, wait) = (seen.clone(), accepted.clone(), wait.clone());
                async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    accepted.cancel();
                    wait.cancelled().await;
                    axum::Json(serde_json::json!({"operations":[]}))
                }
            }),
        );
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let origin = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(stopped.cancelled_owned())
                .await
                .unwrap();
        });
        let gate = Arc::new(crate::network::DiscoveryCapacity::new(1));
        let task_gate = gate.clone();
        let mut resumes = tokio::spawn(async move {
            tokio::join!(
                first.resume(
                    task_gate.clone(),
                    Default::default(),
                    CancellationToken::new()
                ),
                second.resume(task_gate, Default::default(), CancellationToken::new())
            )
        });
        tokio::select! {
            () = entered.cancelled() => {},
            result = &mut resumes => panic!("catalog resumed without reaching the fixture: {result:?}"),
        }
        assert_eq!(
            gate.available_permits(),
            1,
            "direct acquisition consumes no Tor slot"
        );
        assert_eq!(gate.live_scope_count(), 0);
        release.cancel();
        let (a, b) = resumes.await.unwrap();
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
        assert_eq!(gate.available_permits(), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        stop.cancel();
        origin.await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_one_deferred_alias_preserves_shared_download_for_sibling() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let requests = Arc::new(AtomicUsize::new(0));
        let entered = CancellationToken::new();
        let release = CancellationToken::new();
        let app = axum::Router::new().route(
            "/spec.json",
            axum::routing::get({
                let requests = requests.clone();
                let entered = entered.clone();
                let release = release.clone();
                move || {
                    let requests = requests.clone();
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        entered.cancel();
                        release.cancelled().await;
                        axum::Json(serde_json::json!({
                            "openapi": "3.0.3",
                            "info": {"title": "alias", "version": "1"},
                            "paths": {"/ok": {"get": {"operationId": "ok", "responses": {"200": {"description": "ok"}}}}}
                        }))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let listener = crate::test_tls::from_tcp(listener);
        let server_stop = CancellationToken::new();
        let stopped = server_stop.clone();
        let origin = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(stopped.cancelled_owned())
                .await
                .unwrap();
        });
        let cfg = catalog::Config {
            spec: format!("https://{address}/spec.json"),
            base_url: Some(format!("https://{address}")),
            http_cache_enabled: false,
            ..Default::default()
        };
        let shared = DeferredDocument(Arc::new(DeferredLoad::new(cfg.clone())));
        let first = shared.clone();
        let second = shared.clone();
        let gate = Arc::new(crate::network::DiscoveryCapacity::new(1));
        let runtime_stop = CancellationToken::new();
        let alias_cancel = CancellationToken::new();

        let mut first_task = tokio::spawn({
            let gate = gate.clone();
            let runtime_stop = runtime_stop.clone();
            let alias_cancel = alias_cancel.clone();
            async move {
                tokio::select! {
                    biased;
                    _ = alias_cancel.cancelled() => None,
                    res = first.resume(gate, Default::default(), runtime_stop) => Some(res),
                }
            }
        });
        tokio::select! {
            () = entered.cancelled() => {},
            result = &mut first_task => panic!("catalog resumed without reaching the fixture: {result:?}"),
        }
        let second_task = tokio::spawn({
            let gate = gate.clone();
            let runtime_stop = runtime_stop.clone();
            async move { second.resume(gate, Default::default(), runtime_stop).await }
        });
        tokio::task::yield_now().await;
        // Cancelling the first alias must not abort or restart the in-flight download.
        alias_cancel.cancel();
        assert!(first_task.await.unwrap().is_none());
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        release.cancel();
        let doc = second_task.await.unwrap().unwrap();
        assert_eq!(doc.document["info"]["title"], "alias");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "sibling alias must finish on the original in-flight download without restarting"
        );

        // Cancelling an in-flight orphaned download (via explicit cancel or
        // Runtime::run drop_guard) aborts the spawned download promptly.
        let orphan_entered = CancellationToken::new();
        let orphan_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let orphan_addr = orphan_listener.local_addr().unwrap();
        let orphan_app = axum::Router::new().route(
            "/hang.json",
            axum::routing::get({
                let orphan_entered = orphan_entered.clone();
                move || {
                    let orphan_entered = orphan_entered.clone();
                    async move {
                        orphan_entered.cancel();
                        std::future::pending::<axum::http::StatusCode>().await
                    }
                }
            }),
        );
        let orphan_server = tokio::spawn(async move {
            axum::serve(crate::test_tls::from_tcp(orphan_listener), orphan_app)
                .await
                .unwrap();
        });
        let orphan_cfg = catalog::Config {
            spec: format!("https://{orphan_addr}/hang.json"),
            base_url: Some(format!("https://{orphan_addr}")),
            http_cache_enabled: false,
            ..Default::default()
        };
        let orphan_doc = DeferredDocument(Arc::new(DeferredLoad::new(orphan_cfg.clone())));
        let orphan_wait = tokio::spawn({
            let orphan_doc = orphan_doc.clone();
            let gate = gate.clone();
            let runtime_stop = runtime_stop.clone();
            async move {
                orphan_doc
                    .resume(gate, Default::default(), runtime_stop)
                    .await
            }
        });
        orphan_entered.cancelled().await;
        orphan_doc.cancel();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), orphan_wait)
                .await
                .expect("in-flight orphaned download must abort promptly")
                .unwrap()
                .is_err()
        );

        let drop_guard_entered = CancellationToken::new();
        let drop_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let drop_addr = drop_listener.local_addr().unwrap();
        let drop_app = axum::Router::new().route(
            "/hang.json",
            axum::routing::get({
                let drop_guard_entered = drop_guard_entered.clone();
                move || {
                    let drop_guard_entered = drop_guard_entered.clone();
                    async move {
                        drop_guard_entered.cancel();
                        std::future::pending::<axum::http::StatusCode>().await
                    }
                }
            }),
        );
        let drop_server = tokio::spawn(async move {
            axum::serve(crate::test_tls::from_tcp(drop_listener), drop_app)
                .await
                .unwrap();
        });
        let run_stop = runtime_stop.child_token();
        let guard = run_stop.clone().drop_guard();
        let drop_doc = DeferredDocument(Arc::new(DeferredLoad::new(catalog::Config {
            spec: format!("https://{drop_addr}/hang.json"),
            base_url: Some(format!("https://{drop_addr}")),
            http_cache_enabled: false,
            ..Default::default()
        })));
        let drop_wait =
            tokio::spawn(async move { drop_doc.resume(gate, Default::default(), run_stop).await });
        drop_guard_entered.cancelled().await;
        drop(guard);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), drop_wait)
                .await
                .expect("dropping Runtime::run drop_guard must abort in-flight downloads")
                .unwrap()
                .is_err()
        );
        orphan_server.abort();
        drop_server.abort();
        server_stop.cancel();
        origin.await.unwrap();
    }
}

#[cfg(test)]
mod price_alias_tests {
    use super::*;
    use alloy_primitives::U256;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn first_load_records_all_aliases_and_second_alias_update_invalidates_shared_prices() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("deployment.toml");
        let requests = Arc::new(AtomicUsize::new(0));
        let calls = requests.clone();
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let calls = calls.clone();
            async move {
                assert_eq!(request.method(), "GET");
                assert_eq!(request.uri().path(), "/spec");
                assert!(!request.headers().contains_key("payment-signature"));
                calls.fetch_add(1, Ordering::SeqCst);
                r#"{"paths":{"/items":{"get":{"summary":"Read items."}}}}"#
            }
        });
        let (address, server) = crate::test_tls::serve(app).await;
        let url = format!("https://{address}/spec");
        let source = |base: &str, prefix: &str| -> SourceConfig {
            toml::from_str(&format!(
                "spec='{url}'\nbase_url='{base}'\nprefix='{prefix}'"
            ))
            .unwrap()
        };
        let first = source("https://first.example", "first");
        let mut second = source("https://second.example", "second");
        let mut previous = None;
        for round in 0..2 {
            let downloads = Downloads {
                cache_directory: Some(root.path().join("http-cache")),
                ..Default::default()
            };
            // Preflight both revisions before either alias starts its shared download.
            let a = downloads.configure("a", &first, &path, false).await;
            // A writer prevents the changed alias from invalidating during
            // configuration. The shared read must check both aliases itself.
            let writer = (round == 1).then(|| {
                let db =
                    rusqlite::Connection::open(root.path().join("http-cache/discovery-v1.sqlite"))
                        .unwrap();
                db.execute_batch("BEGIN IMMEDIATE").unwrap();
                db
            });
            let b = downloads.configure("b", &second, &path, false).await;
            drop(writer);
            // Force the unchanged alias to win the shared acquisition.
            let a = load_one("a", &first, a, &downloads).await;
            let b = load_one("b", &second, b, &downloads).await;
            let (SourceLoad::Ready(a, _), SourceLoad::Ready(b, _)) = (a.unwrap(), b.unwrap())
            else {
                panic!("expected catalogs");
            };
            let hints = a.tools[0].catalog_hints.as_ref().unwrap();
            assert!(Arc::ptr_eq(
                hints,
                b.tools[0].catalog_hints.as_ref().unwrap()
            ));
            let key = hints.operation("GET", "/items");
            assert!(key.get().is_none());
            if round == 0 {
                key.learn(U256::from(3), crate::pricing::runtime::received().unwrap());
                assert_eq!(
                    b.tools[0]
                        .catalog_hints
                        .as_ref()
                        .unwrap()
                        .operation("GET", "/items")
                        .get(),
                    Some(U256::from(3))
                );
                previous = Some(key);
                second.provider.insert(
                    "base_url".into(),
                    toml::Value::String("https://updated.example".into()),
                );
            } else {
                assert!(previous.as_ref().unwrap().get().is_none());
            }
            assert_eq!(requests.load(Ordering::SeqCst), round + 1);
        }
        server.abort();
        let _ = server.await;
    }
}

#[cfg(test)]
mod external_pricing_refresh_tests {
    use super::*;
    use alloy_primitives::U256;
    use axum::response::IntoResponse;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn inspection_and_qualification_do_not_start_optional_metadata() {
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let (address, server) = crate::test_tls::serve(axum::Router::new().fallback(move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                axum::Json(serde_json::json!({"x402Version":2,"items":[]}))
            }
        }))
        .await;
        let root = tempfile::tempdir().unwrap();
        let spec = root.path().join("schema.json");
        std::fs::write(&spec, r#"{"paths":{"/read":{"get":{}}}}"#).unwrap();
        let definition: SourceConfig = toml::from_str(&format!(
            "spec='{}'\nbase_url='https://api.example.com'\n[pricing]\nsource='https://{address}/prices'\nformat='x402-discovery'\n", spec.display()
        )).unwrap();
        let path = root.path().join("deployment.toml");
        let mut sources = Vec::new();
        for purpose in [CatalogPurpose::Inspection, CatalogPurpose::Qualification] {
            let downloads = Downloads {
                purpose,
                ..Default::default()
            };
            let cfg = downloads
                .configure("fixture", &definition, &path, false)
                .await;
            let SourceLoad::Ready(source, _) = load_one("fixture", &definition, cfg, &downloads)
                .await
                .unwrap()
            else {
                panic!("ready source expected")
            };
            assert!(!source.tools[0].advertised_pricing.has_acquisition_owner());
            sources.push(source);
        }
        // Evidence collection overrides even a caller requesting serving.
        let downloads = Downloads {
            purpose: CatalogPurpose::Serving,
            ..Default::default()
        };
        let cfg = downloads
            .configure("fixture", &definition, &path, false)
            .await;
        let (source, _) =
            catalog_evidence::capture(load_one("fixture", &definition, cfg, &downloads)).await;
        let SourceLoad::Ready(source, _) = source.unwrap() else {
            panic!("ready source expected")
        };
        assert!(!source.tools[0].advertised_pricing.has_acquisition_owner());
        sources.push(source);
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        // The same definition still starts acquisition for ordinary serving.
        let cfg = downloads
            .configure("fixture", &definition, &path, false)
            .await;
        let SourceLoad::Ready(serving, _) = load_one("fixture", &definition, cfg, &downloads)
            .await
            .unwrap()
        else {
            panic!("ready source expected")
        };
        assert!(serving.tools[0].advertised_pricing.has_acquisition_owner());
        // Serving's network request is covered by the held-body test below;
        // retaining all inspection sources proves they own no pending work.
        drop((sources, serving));
        server.abort();
    }

    #[tokio::test]
    async fn direct_metadata_does_not_consume_tor_capacity() {
        use axum::body::{Body, Bytes};
        use axum::serve::Listener as _;
        let dir = tempfile::tempdir().unwrap();
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let listener = crate::test_tls::listener().await;
        let base = format!("https://{}", listener.local_addr().unwrap());
        let schema = serde_json::json!({"paths":{"/read":{"get":{}}}});
        let prices = serde_json::json!({"x402Version":2,"items":[{"resource":format!("{base}/read"),"accepts":[{"scheme":"exact","network":"eip155:8453","asset":crate::payment::USDC,"amount":"1000"}]}]}).to_string();
        let app = axum::Router::new()
            .route(
                "/spec",
                axum::routing::get({
                    let schema = schema.clone();
                    move || async move { axum::Json(schema) }
                }),
            )
            .route(
                "/prices",
                axum::routing::get({
                    let arrived = arrived.clone();
                    let release = release.clone();
                    move || {
                        let (arrived, release, prices) =
                            (arrived.clone(), release.clone(), prices.clone());
                        async move {
                            // One real body chunk progresses before the next is held.
                            let chunks = stream::once(async move {
                                arrived.notify_one();
                                Ok::<_, std::io::Error>(Bytes::from_static(b" "))
                            })
                            .chain(stream::once(async move {
                                release.notified().await;
                                Ok::<_, std::io::Error>(Bytes::from(prices))
                            }));
                            Body::from_stream(chunks)
                        }
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let local = dir.path().join("schema.json");
        std::fs::write(&local, schema.to_string()).unwrap();
        let definition: SourceConfig = toml::from_str(&format!(
            "spec='{}'\nbase_url='{base}'\n[pricing]\nsource='{base}/prices'\nformat='x402-discovery'\n", local.display()
        )).unwrap();
        let gate = Arc::new(crate::network::DiscoveryCapacity::new(1));
        let downloads = Downloads {
            purpose: CatalogPurpose::Serving,
            gate: Some(gate.clone()),
            ..Default::default()
        };
        let path = dir.path().join("deployment.toml");
        let cfg = downloads
            .configure("optional", &definition, &path, false)
            .await;
        let SourceLoad::Ready(optional, _) = load_one("optional", &definition, cfg, &downloads)
            .await
            .unwrap()
        else {
            panic!("ready source expected")
        };
        arrived.notified().await;
        assert_eq!(gate.available_permits(), 1);
        assert_eq!(gate.live_scope_count(), 0);
        assert!(optional.tools[0].advertised_pricing.amount().is_none());
        let required: SourceConfig =
            toml::from_str(&format!("spec='{base}/spec'\nbase_url='{base}'\n")).unwrap();
        let cfg = downloads
            .configure("required", &required, &path, false)
            .await;
        // Watchdog only: completion must precede releasing the metadata body.
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            load_one("required", &required, cfg, &downloads),
        )
        .await;
        let still_pending = optional.tools[0].advertised_pricing.amount().is_none();
        release.notify_one();
        let SourceLoad::Ready(required, _) = result.unwrap().unwrap() else {
            panic!("ready source expected")
        };
        assert_eq!(required.tools.len(), 1);
        assert!(still_pending);
        tokio::time::timeout(Duration::from_secs(5), async {
            while optional.tools[0].advertised_pricing.amount() != Some(U256::from(1000)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn unchanged_openapi_304_still_refreshes_expired_external_prices() {
        use crate::payment::{PaidClient, SpendPolicy};
        use crate::rotation::{
            base::BaseRpc,
            manager::ManagedPool,
            store::{Store, StoreHandle},
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let root = tempfile::tempdir().unwrap();
        let unsigned = Arc::new(AtomicUsize::new(0));
        let signed = Arc::new(AtomicUsize::new(0));
        let price = Arc::new(AtomicUsize::new(1000));
        let catalogs = Arc::new(AtomicUsize::new(0));
        let metadata = Arc::new(AtomicUsize::new(0));
        let metadata_validations = Arc::new(AtomicUsize::new(0));
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let listener = crate::test_tls::listener().await;
        use axum::serve::Listener as _;
        let base = format!("https://{}", listener.local_addr().unwrap());
        let app=axum::Router::new().route("/read", axum::routing::get({
            let unsigned=unsigned.clone();let signed=signed.clone();
            move |headers: axum::http::HeaderMap| {
                let unsigned=unsigned.clone();let signed=signed.clone();
                async move {
                    if headers.contains_key("payment-signature") {
                        signed.fetch_add(1, Ordering::SeqCst);
                        return "paid".into_response();
                    }
                    unsigned.fetch_add(1, Ordering::SeqCst);
                    let offer=json!({"x402Version":2,"resource":{"url":"https://fixture.example/read","description":"fixture","mimeType":"text/plain"},"accepts":[{"scheme":"exact","network":"eip155:8453","asset":crate::payment::USDC,"amount":"100","payTo":"0x0000000000000000000000000000000000000003","maxTimeoutSeconds":60,"extra":{"name":"USD Coin","version":"2"}}]});
                    (axum::http::StatusCode::PAYMENT_REQUIRED, [("payment-required", STANDARD.encode(offer.to_string()))]).into_response()
                }
            }
        })).fallback({
            let price=price.clone();let catalogs=catalogs.clone();let metadata=metadata.clone();let metadata_validations=metadata_validations.clone();let arrived=arrived.clone();let release=release.clone();let base=base.clone();
            move |request:axum::extract::Request| {
                let price=price.clone();let catalogs=catalogs.clone();let metadata=metadata.clone();let metadata_validations=metadata_validations.clone();let arrived=arrived.clone();let release=release.clone();let base=base.clone();
                async move {
                    assert!(!request.headers().contains_key("payment-signature"));
                    if request.uri().path()=="/spec" {
                        catalogs.fetch_add(1,Ordering::SeqCst);
                        if request.headers().contains_key("if-none-match") {
                            (axum::http::StatusCode::NOT_MODIFIED,[("etag","\"same\"")],"").into_response()
                        } else {
                            ([("etag","\"same\"")],axum::Json(json!({"openapi":"3.0.3","paths":{"/read":{"get":{}}}}))).into_response()
                        }
                    } else {
                        assert_eq!(request.uri().path(),"/prices");
                        metadata.fetch_add(1,Ordering::SeqCst);
                        if request.headers().contains_key("if-none-match"){metadata_validations.fetch_add(1,Ordering::SeqCst);}
                        if price.load(Ordering::SeqCst)==2000 {arrived.notify_one();release.notified().await;}
                        ([("etag","\"price\"")],axum::Json(json!({"x402Version":2,"items":[{"resource":format!("{base}/read"),"accepts":[{"scheme":"exact","network":"eip155:8453","asset":crate::payment::USDC,"amount":price.load(Ordering::SeqCst).to_string()}]}]}))).into_response()
                    }
                }
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let definition:SourceConfig=toml::from_str(&format!("spec='{base}/spec'\nbase_url='{base}'\nprefix='external'\ncatalog_cache_ttl_seconds=120\n[pricing]\nsource='{base}/prices'\nformat='x402-discovery'\n")).unwrap();
        let path = root.path().join("deployment.toml");
        let downloads = || Downloads {
            purpose: CatalogPurpose::Serving,
            cache_directory: Some(root.path().join("cache")),
            ..Default::default()
        };
        let first_downloads = downloads();
        let cfg = first_downloads
            .configure("source", &definition, &path, false)
            .await;
        let SourceLoad::Ready(first, _) = load_one("source", &definition, cfg, &first_downloads)
            .await
            .unwrap()
        else {
            panic!("ready source expected")
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while first.tools[0].advertised_pricing.amount() != Some(U256::from(1000)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for url in [format!("{base}/spec"), format!("{base}/prices")] {
            let slot = crate::http_cache::Slot::new(
                &first.config,
                &url,
                "catalog",
                first.config.max_spec_bytes,
            )
            .unwrap();
            let mut entry = slot.read().await.unwrap();
            entry.metadata.expires = 0;
            slot.write(Some(entry)).await;
        }
        price.store(2000, Ordering::SeqCst);
        let second_downloads = downloads();
        let cfg = second_downloads
            .configure("source", &definition, &path, false)
            .await;
        let SourceLoad::Ready(second, _) = load_one("source", &definition, cfg, &second_downloads)
            .await
            .unwrap()
        else {
            panic!("ready source expected")
        };
        arrived.notified().await;
        assert!(second.tools[0].advertised_pricing.amount().is_none());
        assert!(
            second.tools[0]
                .route(&second.base_url, &Default::default())
                .is_ok()
        );
        let mut state = Store::create(
            &root.path().join("wallet-state"),
            &root.path().join("wallet-key"),
            1,
            b"fixture",
        )
        .unwrap();
        let pool = crate::rotation::test_capacity::declare_and_allocate!(
            state,
            "external_prices",
            crate::rotation::test_capacity::two_reserves("0.01"),
            Some(U256::from(10000)),
            0
        )
        .unwrap();
        let jobs = state.funding_jobs().unwrap();
        for job in &jobs {
            state
                .record_credit(&job.wallet_id, "10000", "fixture", 100)
                .unwrap();
        }
        let db = rusqlite::Connection::open(root.path().join("wallet-state/state.sqlite")).unwrap();
        db.execute(
            "UPDATE wallets SET role='RETAINED' WHERE id=?1",
            [&jobs[0].wallet_id],
        )
        .unwrap();
        db.execute(
            "UPDATE wallets SET role='ACTIVE' WHERE id=?1",
            [&jobs[1].wallet_id],
        )
        .unwrap();
        // Model consumed reserve generations as well as the resulting roles.
        db.execute(
            "UPDATE reserve_claims SET wallet_id=NULL,generation=generation+1",
            [],
        )
        .unwrap();
        let (store, worker) = StoreHandle::spawn(state);
        let client = PaidClient::managed(Arc::new(
            ManagedPool::new(
                store.clone(),
                pool,
                BaseRpc::new(&format!("{base}/rpc-must-not-run")).unwrap(),
                SpendPolicy::dollars("0.01").unwrap(),
            )
            .unwrap(),
        ));
        let bound = crate::catalog_state::bind(vec![(
            second.tools[0].clone(),
            client.clone(),
            second.base_url.clone(),
        )])
        .remove(0);
        let observed = bound
            .tool
            .catalog_hints
            .as_ref()
            .unwrap()
            .operation("GET", "/read");
        // Optional metadata is still in flight. The first ordinary challenge is
        // fetched and signed by healthy ACTIVE, without waiting for publication.
        assert_eq!(
            bound.invoke_output(&Default::default()).await.unwrap().text,
            "paid"
        );
        assert_eq!(
            db.query_row("SELECT wallet_id FROM payment_attempts", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            jobs[1].wallet_id
        );
        assert_eq!(unsigned.load(Ordering::SeqCst), 1);
        assert_eq!(signed.load(Ordering::SeqCst), 1);
        assert_eq!(observed.get(), Some(U256::from(100)));
        // Remove this call's learned offer so the next call proves that later
        // advertised publication itself changes selection.
        observed.catalog.state.lock().unwrap().prices.clear();
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            while second.tools[0].advertised_pricing.amount() != Some(U256::from(2000)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            first.tools[0].advertised_pricing.amount(),
            Some(U256::from(1000))
        );
        assert_eq!(
            bound.invoke_output(&Default::default()).await.unwrap().text,
            "paid"
        );
        observed.catalog.state.lock().unwrap().prices.clear();
        // Expired advertisements must restore unknown-price ACTIVE selection.
        bound.tool.advertised_pricing.set_expires(0);
        assert!(bound.tool.advertised_pricing.amount().is_none());
        assert_eq!(
            bound.invoke_output(&Default::default()).await.unwrap().text,
            "paid"
        );
        let payers: Vec<String> = db
            .prepare("SELECT wallet_id FROM payment_attempts ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            payers,
            [
                jobs[1].wallet_id.clone(),
                jobs[0].wallet_id.clone(),
                jobs[1].wallet_id.clone()
            ]
        );
        assert_eq!(
            unsigned.load(Ordering::SeqCst),
            3,
            "one own unsigned challenge per call; no selection probes"
        );
        assert_eq!(signed.load(Ordering::SeqCst), 3);
        assert_eq!(
            db.query_row("SELECT count(*) FROM funding_jobs", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(catalogs.load(Ordering::SeqCst), 2);
        assert_eq!(metadata.load(Ordering::SeqCst), 2);
        assert_eq!(metadata_validations.load(Ordering::SeqCst), 0);
        client.drain().await;
        drop(bound);
        drop(client);
        drop(store);
        worker.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn catalog_progress_helpers_split_active_and_pending_and_bound_lists() {
        assert_eq!(format_bounded_list(std::iter::empty()), None);
        assert_eq!(
            format_bounded_list(["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]),
            Some("a,b,c,d,e,f,g,h,+2".to_owned())
        );
        let tor = crate::network::NetworkContext::new(crate::network::NetworkPolicy {
            mode: crate::network::Mode::Tor,
            socks_endpoint: Some("127.0.0.1:9150".parse().unwrap()),
            cover_traffic_enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
        let gate = std::sync::Arc::new(crate::network::DiscoveryCapacity::new(1));
        let active_url = "https://active.example.com/spec.json";
        let active_transport = tor
            .http_participating(
                &crate::network::IsolationId::discovery(active_url).unwrap(),
                active_url,
                None,
                true,
                crate::network::HttpPolicy::default(),
            )
            .unwrap();
        let guard = gate.acquire(&active_transport).await.unwrap();

        let active_catalog = catalog::CatalogPhase::new();
        active_catalog.set(catalog::CatalogStage::DownloadingOrigin);
        let queued_catalog = catalog::CatalogPhase::new();
        queued_catalog.set(catalog::CatalogStage::WaitingForTorSlot);
        // External pricing stage overrides completed catalog relay stage.
        let pricing_catalog = catalog::CatalogPhase::new();
        pricing_catalog.set(catalog::CatalogStage::RelayDownloading);
        let pricing_active = catalog::CatalogPhase::new();
        pricing_active.set(catalog::CatalogStage::WaitingForTorSlot);

        let mut remaining = BTreeMap::new();
        remaining.insert(
            "active".to_owned(),
            WarmProgress {
                catalog_phase: active_catalog,
                pricing_phase: catalog::CatalogPhase::new(),
            },
        );
        remaining.insert(
            "queued".to_owned(),
            WarmProgress {
                catalog_phase: queued_catalog,
                pricing_phase: catalog::CatalogPhase::new(),
            },
        );
        remaining.insert(
            "pricing".to_owned(),
            WarmProgress {
                catalog_phase: pricing_catalog,
                pricing_phase: pricing_active,
            },
        );
        assert_eq!(
            remaining["pricing"].effective_stage(),
            catalog::CatalogStage::WaitingForTorSlot
        );
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(logs.reopen().unwrap())
            .finish();
        let mut idle_stall_heartbeats = 0;
        tracing::subscriber::with_default(subscriber, || {
            report_warming_progress(
                2,
                5,
                &remaining,
                Some(&gate),
                true,
                &mut idle_stall_heartbeats,
            );
        });
        assert_eq!(idle_stall_heartbeats, 0);
        let text = std::fs::read_to_string(logs.path()).unwrap();
        assert!(
            text.contains("category=\"catalog_concurrency_ramped\""),
            "{text}"
        );
        assert!(
            text.contains("category=\"catalog_warm_progress\""),
            "{text}"
        );
        assert!(text.contains("completed=2"), "{text}");
        assert!(text.contains("total=5"), "{text}");
        assert!(text.contains("downloading=\"active\""), "{text}");
        assert!(text.contains("pending=\"pricing,queued\""), "{text}");
        assert!(
            text.contains("pending_stages=\"waiting_for_tor_slot=2\""),
            "{text}"
        );
        assert!(text.contains("active_tor_slots=1"), "{text}");
        // Saturated gate with queued WaitingForTorSlot sources ramped from 1 to 2.
        assert!(text.contains("tor_slot_limit=2"), "{text}");
        assert_eq!(gate.limit(), 2);

        // Release the Tor slot and simulate two consecutive idle heartbeats with
        // unparked pending sources: the 2nd heartbeat emits catalog_warm_stalled WARN.
        drop(guard);
        let stuck_phase = catalog::CatalogPhase::new();
        stuck_phase.set(catalog::CatalogStage::CacheCheck);
        let mut idle_remaining = BTreeMap::new();
        idle_remaining.insert(
            "stuck".to_owned(),
            WarmProgress {
                catalog_phase: stuck_phase,
                pricing_phase: catalog::CatalogPhase::new(),
            },
        );
        let idle_logs = tempfile::NamedTempFile::new().unwrap();
        let idle_subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(idle_logs.reopen().unwrap())
            .finish();
        tracing::subscriber::with_default(idle_subscriber, || {
            report_warming_progress(
                0,
                1,
                &idle_remaining,
                Some(&gate),
                true,
                &mut idle_stall_heartbeats,
            );
            assert_eq!(idle_stall_heartbeats, 1);
            let first = std::fs::read_to_string(idle_logs.path()).unwrap();
            assert!(!first.contains("catalog_warm_stalled"), "{first}");
            report_warming_progress(
                0,
                1,
                &idle_remaining,
                Some(&gate),
                true,
                &mut idle_stall_heartbeats,
            );
            assert_eq!(idle_stall_heartbeats, 2);
        });
        let second = std::fs::read_to_string(idle_logs.path()).unwrap();
        assert!(
            second.contains("WARN") && second.contains("category=\"catalog_warm_stalled\""),
            "{second}"
        );
        assert!(
            second.contains("pending_stages=\"cache_check=1\""),
            "{second}"
        );
        assert!(second.contains("active_tor_slots=0"), "{second}");

        // Idle stall cadence repeats every 60s (3rd silent, 4th warns) and resets
        // when non-idle or when only parked stages remain.
        assert!(!update_idle_stall(&mut idle_stall_heartbeats, true));
        assert_eq!(idle_stall_heartbeats, 3);
        assert!(update_idle_stall(&mut idle_stall_heartbeats, true));
        assert_eq!(idle_stall_heartbeats, 4);
        assert!(!update_idle_stall(&mut idle_stall_heartbeats, false));
        assert_eq!(idle_stall_heartbeats, 0);
        assert!(!has_unparked_pending_stage(&BTreeMap::from([
            (catalog::CatalogStage::RetryDelay, 1),
            (catalog::CatalogStage::AwaitingRelayFunds, 1),
            (catalog::CatalogStage::WaitingForSocks, 1),
        ])));
        assert!(has_unparked_pending_stage(&BTreeMap::from([(
            catalog::CatalogStage::WaitingForTorSlot,
            1,
        )])));

        // Coalesced warming aliases share one CatalogPhase from Downloads.
        let downloads = Downloads::default();
        let shared_cfg = catalog::Config {
            spec: "https://shared.example.com/spec.json".into(),
            ..Default::default()
        };
        let first_phase = downloads.catalog_phase(&shared_cfg);
        let second_phase = downloads.catalog_phase(&shared_cfg);
        first_phase.set(catalog::CatalogStage::RelayDownloading);
        assert_eq!(second_phase.get(), catalog::CatalogStage::RelayDownloading);
    }
}
