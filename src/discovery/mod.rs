//! Operator-authorized source registration; all paid work stays in the common dispatcher.
mod coinbase;
mod curated;
mod directory;
mod import;
mod local;
pub mod policy;
mod publication;
pub(crate) mod raw;
mod refresh;
mod relevance;
mod remote;
pub(crate) mod source_details;
mod store;
pub mod tools;
use crate::{
    catalog_state::{BoundTool, CatalogSnapshot, CatalogState},
    deployment::ListenerConfig,
    discovery_relay::document::{Document, SharedFailure},
    payment::PaidClient,
};
use anyhow::{Context, Result, ensure};
#[cfg(test)]
use curated::AcceptedProvider;
pub(crate) use directory::SEARCH as PROVIDERS_SEARCH;
pub(crate) use import::{Candidate, Lifetime, Selection};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::sync::{OnceCell, Semaphore};
use uuid::Uuid;
const FORMAT: u32 = 1;
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct FetchKey {
    url: String,
    transport: crate::network::HttpPolicy,
    timeout: Option<Duration>,
    max_spec_bytes: usize,
    authority: crate::payment::Authority,
    policy: (bool, Option<usize>),
}
fn hash(bytes: &[u8]) -> String {
    alloy_primitives::hex::encode(Sha256::digest(bytes))
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "SavedRecord")]
struct Record {
    id: String,
    owner: String,
    #[serde(flatten, serialize_with = "serialize_candidate")]
    candidate: Candidate,
    targets: Vec<String>,
    revision: u64,
    document: String,
    hash: String,
    format: u32,
    accepted_at: u64,
    updated_at: u64,
    disabled: Option<String>,
    #[serde(skip)]
    built: Option<Arc<import::Built>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedRecord {
    id: String,
    owner: String,
    candidate: import::CandidateWire,
    targets: Vec<String>,
    revision: u64,
    document: String,
    hash: String,
    format: u32,
    accepted_at: u64,
    updated_at: u64,
    removed: bool,
    disabled: Option<String>,
}

fn serialize_candidate<S: serde::Serializer>(
    candidate: &Candidate,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Fields<'a> {
        candidate: &'a Candidate,
        removed: bool,
    }
    Fields {
        candidate,
        removed: matches!(candidate.source, import::CandidateSource::Removed { .. }),
    }
    .serialize(serializer)
}

impl TryFrom<SavedRecord> for Record {
    type Error = &'static str;
    fn try_from(saved: SavedRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: saved.id,
            owner: saved.owner,
            candidate: saved.candidate.decode(saved.removed)?,
            targets: saved.targets,
            revision: saved.revision,
            document: saved.document,
            hash: saved.hash,
            format: saved.format,
            accepted_at: saved.accepted_at,
            updated_at: saved.updated_at,
            disabled: saved.disabled,
            built: None,
        })
    }
}
impl Record {
    fn describe_provider(&self, output: &mut Value) {
        let Some(provider) = self.candidate.provider() else {
            return;
        };
        output["provider_id"] = json!(provider.id);
        if self.disabled.is_some() {
            return;
        }
        output["schema"] = json!({"kind": if self.candidate.remote_spec().is_some() { "remote" } else { "bundled" }});
        // A saved reference can contain credentials even in an otherwise valid URL.
        // Only publish the matching public reference from the shipped catalog.
        if let Some(public) = crate::providers::get(&provider.id)
            && public.config.spec == provider.settings.spec
        {
            output["schema"]["reference"] = json!(public.config.spec);
        }
    }

    fn removed(&self) -> bool {
        matches!(
            self.candidate.source,
            import::CandidateSource::Removed { .. }
        )
    }

    fn remove(&mut self) {
        use import::CandidateSource;
        let empty = CandidateSource::Removed {
            spec_url: String::new(),
            selection: Selection::default(),
        };
        if let CandidateSource::Remote {
            spec_url,
            selection,
        } = std::mem::replace(&mut self.candidate.source, empty)
        {
            self.candidate.source = CandidateSource::Removed {
                spec_url,
                selection,
            };
        }
        self.document.clear();
        self.built = None;
    }

    fn validate_for_listener(&self, owner: &str, listener: &ListenerConfig) -> Result<()> {
        ensure!(
            self.owner == owner && self.targets == [owner],
            "source_scope_must_be_endpoint_local"
        );
        validate_listener_candidate(listener, &self.candidate)
    }

    fn prepare_pricing(
        &mut self,
        client: PaidClient,
    ) -> Result<Option<tokio::sync::oneshot::Sender<()>>> {
        if self.built.is_some() {
            return Ok(None);
        }
        self.prepare()?;
        let expires = self.advertised_expires();
        let Some(provider) = self.candidate.provider() else {
            return Ok(None);
        };
        let Some(pricing) = &provider.settings.pricing else {
            return Ok(None);
        };
        pricing.validate()?;
        if pricing.source == "catalog" {
            return Ok(None);
        }
        let root = Arc::new(crate::catalog::parse_document(self.document.as_bytes())?);
        let built = Arc::get_mut(self.built.as_mut().expect("prepared source"))
            .expect("newly prepared source");
        let mut settings = provider.settings.clone();
        settings.catalog_pricing_expires = expires;
        Ok(crate::pricing::discovery::prepare_dynamic(
            &settings,
            &root,
            &built.base,
            &mut built.tools,
            client,
        ))
    }
    // Candidate/document setters invalidate this process-local result before reuse.
    fn prepare(&mut self) -> Result<()> {
        if self.built.is_none() {
            let built = import::build(&self.candidate, self.document.as_bytes())?;
            // Accepted remote bytes keep their acquisition age across restart.
            // Rebuilding a saved source is not a metadata revalidation.
            if let Some(expires) = self.advertised_expires() {
                let until = crate::http_cache::advertised_until(expires);
                for tool in &built.tools {
                    tool.advertised_pricing.set_fresh_until(until);
                }
            }
            self.built = Some(Arc::new(built));
        }
        Ok(())
    }

    fn advertised_expires(&self) -> Option<u64> {
        self.candidate.remote_spec().map(|_| {
            let lifetime = self
                .candidate
                .provider()
                .map(|provider| provider.settings.catalog_cache_ttl_seconds)
                .unwrap_or_default();
            if lifetime.disabled() {
                crate::http_cache::INDEFINITE_EXPIRY
            } else {
                lifetime.expires(self.updated_at, Duration::ZERO)
            }
        })
    }
}
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RegistrationIdentity {
    Provider(String),
    Specification(String),
}
impl RegistrationIdentity {
    fn borrowed(&self) -> import::RegistrationKey<'_> {
        match self {
            Self::Provider(id) => import::RegistrationKey::Provider(id),
            Self::Specification(url) => import::RegistrationKey::Specification(url),
        }
    }
}
impl From<import::RegistrationKey<'_>> for RegistrationIdentity {
    fn from(key: import::RegistrationKey<'_>) -> Self {
        match key {
            import::RegistrationKey::Provider(id) => Self::Provider(id.into()),
            import::RegistrationKey::Specification(url) => Self::Specification(url.into()),
        }
    }
}
#[derive(Clone)]
pub(crate) struct PublishedRegistration {
    name: String,
    identity: RegistrationIdentity,
    result: Value,
}
fn published_registration<'a>(
    snapshot: &'a CatalogSnapshot,
    owner: &str,
    key: import::RegistrationKey<'_>,
) -> Result<Option<&'a Value>> {
    let mut matches = snapshot
        .registrations
        .owners
        .get(owner)
        .into_iter()
        .flatten()
        .filter(|row| row.identity.borrowed() == key);
    let first = matches.next();
    ensure!(matches.next().is_none(), "ambiguous registration identity");
    Ok(first.map(|row| &row.result))
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    generation: u64,
    records: BTreeMap<String, Record>,
}
struct Inner {
    base: CatalogSnapshot,
    generation: u64,
    states: BTreeMap<String, State>,
    stores: BTreeMap<String, store::Store>,
}

#[cfg(test)]
impl Inner {
    fn all_records(&self) -> Vec<&Record> {
        self.states
            .values()
            .flat_map(|state| state.records.values())
            .collect()
    }

    fn record(&self, id: &str) -> &Record {
        self.states
            .values()
            .find_map(|state| state.records.get(id))
            .expect("missing test record")
    }

    fn record_mut(&mut self, id: &str) -> &mut Record {
        self.states
            .values_mut()
            .find_map(|state| state.records.get_mut(id))
            .expect("missing test record")
    }
}
#[derive(Debug)]
struct Fetched {
    completed: Instant,
    result: std::result::Result<Arc<Document>, SharedFailure>,
}

fn should_cache_import_failure(failure: &SharedFailure) -> bool {
    failure.possible_payment()
        || !matches!(
            failure.exchange.cause,
            crate::payment::error::Cause::Authority | crate::payment::error::Cause::Draining
        )
}
type FetchCell = Arc<OnceCell<Fetched>>;
type AdditionOwners = BTreeMap<(String, RegistrationIdentity), Weak<tokio::sync::Mutex<()>>>;
#[cfg(test)]
type CommitBarrier = (tokio::sync::oneshot::Sender<()>, Arc<Semaphore>);

#[cfg(test)]
#[derive(Clone)]
enum DirectoryFixture {
    LocalTls(String),
    Public(String),
}

pub struct Manager {
    self_weak: Weak<Self>,
    refresh_tasks: tokio_util::task::TaskTracker,
    refresh_bindings: Mutex<BTreeMap<(String, String, u64), Weak<crate::catalog_refresh::Binding>>>,
    #[cfg(test)]
    recheck_started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    #[cfg(test)]
    commit_barrier: Mutex<Option<CommitBarrier>>,
    #[cfg(test)]
    fixture_endpoint: Mutex<Option<String>>,
    #[cfg(test)]
    pricing_prepared: Mutex<Option<tokio::sync::oneshot::Sender<Vec<crate::catalog::ToolSpec>>>>,
    #[cfg(test)]
    fixture_directory: Mutex<Option<DirectoryFixture>>,
    #[cfg(test)]
    fixture_coinbase: Mutex<Option<String>>,
    #[cfg(test)]
    fail_after_commit: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    crash_after_commit: std::sync::atomic::AtomicBool,
    search_relay: Option<Arc<crate::discovery_relay::SearchRelay>>,
    listeners: BTreeMap<String, ListenerConfig>,
    payers: BTreeMap<String, PaidClient>,
    catalog: Arc<CatalogState>,
    inner: Mutex<Inner>,
    fetches: Mutex<BTreeMap<FetchKey, FetchCell>>,
    additions: Mutex<AdditionOwners>,
    mutations: Arc<Semaphore>,
    // Keep last: sender closure acknowledges destruction of every Store/lock.
    #[cfg(test)]
    release_test_hook: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Add {
    spec_url: Option<String>,
    provider_id: Option<String>,
    name: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Query {
    source_name: Option<String>,
    query: Option<String>,
    cursor: Option<String>,
    limit: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub tool_id: String,
    pub arguments: serde_json::Map<String, Value>,
}
fn require_management(listener: &ListenerConfig) -> Result<()> {
    ensure!(
        policy::EndpointPolicy::from(listener).management(),
        "provider_management_disabled"
    );
    Ok(())
}
fn validate_listener_candidate(listener: &ListenerConfig, c: &Candidate) -> Result<()> {
    import::validate_source_name(&c.name)?;
    if let import::CandidateSource::Remote { selection, .. } = &c.source {
        for selector in selection
            .include_tools
            .iter()
            .chain(&selection.exclude_tools)
        {
            crate::deployment::pattern(selector)?;
        }
    }
    ensure!(
        c.lifetime != Lifetime::Persistent || listener.source_registry_file.is_some(),
        "persistent_registry_missing"
    );
    ensure!(!listener.sources.contains(&c.name), "source_name_reserved");
    Ok(())
}

impl Manager {
    pub fn policy(&self, owner: &str) -> policy::EndpointPolicy {
        self.listeners
            .get(owner)
            .map(policy::EndpointPolicy::from)
            .unwrap_or_default()
    }
    pub fn enabled(&self, owner: &str) -> bool {
        self.policy(owner).management()
    }
    pub fn capabilities_enabled(&self, owner: &str) -> bool {
        self.policy(owner).any()
    }
    pub(crate) fn validate_client(&self, owner: &str) -> Result<()> {
        ensure!(
            self.capabilities_enabled(owner),
            "provider_capabilities_disabled"
        );
        self.source_client(owner).map(drop)
    }
    fn targets(&self, owner: &str, c: &Candidate) -> Result<Vec<String>> {
        require_management(&self.listeners[owner])?;
        validate_listener_candidate(&self.listeners[owner], c)?;
        Ok(vec![owner.into()])
    }
    #[cfg(test)]
    pub(crate) fn find_tool(&self, owner: &str, tool_id: &str) -> Result<BoundTool> {
        ensure!(self.enabled(owner), "provider_management_disabled");
        find_catalog_tool(&self.catalog, owner, tool_id)
    }

    fn source_client(&self, owner: &str) -> Result<PaidClient> {
        ensure!(
            self.capabilities_enabled(owner),
            "provider_management_disabled"
        );
        let wallet = self.listeners[owner]
            .wallet
            .as_deref()
            .context("source management wallet unavailable")?;
        Ok(self
            .payers
            .get(wallet)
            .context("source management wallet unavailable")?
            .clone()
            .with_document_relay(self.search_relay.clone()))
    }

    fn document_client(&self, owner: &str) -> Result<PaidClient> {
        ensure!(
            self.capabilities_enabled(owner),
            "provider_management_disabled"
        );
        let wallet = self.listeners[owner]
            .wallet
            .as_deref()
            .context("source management wallet unavailable")?;
        if self.payers.contains_key(wallet) {
            self.source_client(owner)
        } else {
            Ok(PaidClient::unsigned().with_document_relay(self.search_relay.clone()))
        }
    }

    fn directory_client(
        &self,
        owner: &str,
        directory: policy::RemoteDirectory,
        base: &str,
    ) -> Result<(PaidClient, String)> {
        let policy = self.policy(owner);
        ensure!(
            policy.remote && policy.directories.contains(&directory),
            "remote_directory_disabled"
        );
        let client = self
            .source_client(owner)?
            .with_relay_purpose(crate::discovery_relay::Purpose::SourceDiscovery)
            .with_source_identity(&format!("builtin:{}", directory.key()));
        #[cfg(test)]
        if let Some(fixture) = self.fixture_directory.lock().unwrap().clone() {
            return Ok(match fixture {
                DirectoryFixture::LocalTls(base) => (client, base),
                DirectoryFixture::Public(base) => (client.public_destinations(), base),
            });
        }
        Ok((client.public_destinations(), base.to_owned()))
    }

    pub fn directory(&self, owner: &str) -> Result<BoundTool> {
        let (client, base) =
            self.directory_client(owner, policy::RemoteDirectory::X402List, directory::BASE)?;
        Ok(BoundTool {
            tool: directory::tool("/services").clone(),
            client: client.clone(),
            base,
            source: None,
            refresh: None,
            help: Arc::new(crate::catalog_state::HelpBinding::new(client.clone())),
        })
    }
    pub async fn invoke_directory(
        &self,
        owner: &str,
        name: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<crate::output::ToolOutput> {
        ensure!(
            self.policy(owner).remote && self.policy(owner).has_x402_list(),
            "remote_directory_disabled"
        );
        let (tool, args) = directory::request(name, args)?;
        let mut bound = self.directory(owner)?;
        bound.tool = tool.clone();
        bound.invoke_output(&args).await
    }
    pub async fn new(
        listeners: BTreeMap<String, ListenerConfig>,
        payers: BTreeMap<String, PaidClient>,
        catalog: Arc<CatalogState>,
        protected: Vec<PathBuf>,
    ) -> Result<Arc<Self>> {
        Self::new_with_search(listeners, payers, catalog, protected, None).await
    }
    pub(crate) async fn new_with_search(
        listeners: BTreeMap<String, ListenerConfig>,
        payers: BTreeMap<String, PaidClient>,
        catalog: Arc<CatalogState>,
        protected: Vec<PathBuf>,
        search_relay: Option<Arc<crate::discovery_relay::SearchRelay>>,
    ) -> Result<Arc<Self>> {
        let registries: Vec<_> = listeners
            .iter()
            .filter(|(_, listener)| policy::EndpointPolicy::from(*listener).management())
            .filter_map(|(owner, listener)| {
                listener
                    .source_registry_file
                    .as_ref()
                    .map(|file| (owner.clone(), file.clone()))
            })
            .collect();
        let (stores, states, generation) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut stores = BTreeMap::new();
            let mut states = BTreeMap::new();
            let mut generation = 0u64;
            for (owner, file) in registries {
                let (store, saved) = store::Store::open_and_load(&file, &protected)?;
                ensure!(
                    saved.records.values().all(|record| record.owner == owner),
                    "source registry belongs to another endpoint"
                );
                generation = generation.max(saved.generation);
                states.insert(owner.clone(), saved);
                stores.insert(owner, store);
            }
            for store in stores.values() {
                store.finish_recovery()?;
            }
            Ok((stores, states, generation))
        })
        .await??;
        let mut base = (*catalog.read()).clone();
        base.registrations = Default::default();
        let manager = Arc::new_cyclic(|self_weak| Self {
            self_weak: self_weak.clone(),
            refresh_tasks: tokio_util::task::TaskTracker::new(),
            refresh_bindings: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            recheck_started: Mutex::new(None),
            #[cfg(test)]
            fixture_endpoint: Mutex::new(None),
            #[cfg(test)]
            pricing_prepared: Mutex::new(None),
            #[cfg(test)]
            fixture_directory: Mutex::new(None),
            #[cfg(test)]
            fixture_coinbase: Mutex::new(None),
            #[cfg(test)]
            fail_after_commit: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            commit_barrier: Mutex::new(None),
            #[cfg(test)]
            crash_after_commit: std::sync::atomic::AtomicBool::new(false),
            search_relay,
            listeners,
            payers,
            inner: Mutex::new(Inner {
                base,
                generation,
                states,
                stores,
            }),
            catalog,
            fetches: Mutex::new(BTreeMap::new()),
            additions: Mutex::new(BTreeMap::new()),
            mutations: Arc::new(Semaphore::new(16)),
            #[cfg(test)]
            release_test_hook: Mutex::new(None),
        });
        let m = manager.clone();
        tokio::task::spawn_blocking(move || m.restore()).await??;
        Ok(manager)
    }
    fn restore(&self) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut states = inner.states.clone();
        let mut pricing = Vec::new();
        for (owner, state) in &mut states {
            for record in state.records.values_mut().filter(|r| !r.removed()) {
                let c = &record.candidate;
                record.built = None;
                record.disabled = if import::validate_source_name(&c.name).is_err() {
                    Some("invalid_source_name".into())
                } else if record.format != FORMAT {
                    Some("catalog_format_changed: explicit refresh required".into())
                } else if !self.listeners.contains_key(&record.owner) {
                    Some("owner_removed".into())
                } else {
                    require_management(&self.listeners[&record.owner])
                        .and_then(|_| {
                            record.validate_for_listener(
                                &record.owner,
                                &self.listeners[&record.owner],
                            )
                        })
                        .and_then(|_| {
                            let client = self
                                .document_client(&record.owner)
                                .unwrap_or_else(|_| PaidClient::unsigned());
                            if let Some(ready) = record.prepare_pricing(client)? {
                                pricing.push((owner.clone(), record.id.clone(), ready));
                            }
                            #[cfg(test)]
                            self.observe_pricing_prepared(record);
                            Ok(())
                        })
                        .err()
                        .map(|_| "policy_or_catalog_invalid".into())
                };
            }
            self.disable_restore_conflicts(owner, state, &inner.base)?;
        }
        let generation = inner.generation.max(self.catalog.read().generation);
        let snapshot = self.snapshot(&states, &inner.base, generation)?;
        inner.states = states;
        inner.generation = generation;
        self.catalog.publish(snapshot);
        for (owner, id, ready) in pricing {
            if inner
                .states
                .get(&owner)
                .and_then(|s| s.records.get(&id))
                .is_some_and(|r| r.disabled.is_none())
            {
                let _ = ready.send(());
            }
        }
        Ok(())
    }
    #[cfg(test)]
    fn observe_pricing_prepared(&self, record: &Record) {
        if let Some(prepared) = self.pricing_prepared.lock().unwrap().take() {
            let _ = prepared.send(record.built.as_ref().unwrap().tools.clone());
        }
    }
    // Collect all claimants before disabling any of them. A collision
    // chain must not depend on the order of saved registration IDs.
    fn disable_restore_conflicts(
        &self,
        owner: &str,
        state: &mut State,
        base: &CatalogSnapshot,
    ) -> Result<()> {
        let mut conflicts = BTreeSet::new();
        let mut sources = BTreeMap::new();
        let mut identities = BTreeMap::new();
        let mut names: BTreeMap<&str, Option<&str>> = base
            .views
            .get(owner)
            .into_iter()
            .flatten()
            .map(|tool| (tool.tool.name.as_str(), None))
            .collect();
        for record in state.records.values().filter(|r| !r.removed()) {
            let id = record.id.as_str();
            if let Some(previous) = identities.insert(record.candidate.registration_key(), id) {
                conflicts.extend([previous, id]);
            }
            if let Some(previous) = sources.insert(&record.candidate.name, id) {
                conflicts.extend([previous, id]);
            }
            if record.disabled.is_some() {
                continue;
            }
            let built = record
                .built
                .as_ref()
                .context("registered catalog was not prepared")?;
            let listener = self
                .listeners
                .get(&record.owner)
                .context("target_missing")?;
            for tool in import::visible_tools(built, listener)? {
                if let Some(previous) = names.insert(tool.name.as_str(), Some(id)) {
                    conflicts.insert(id);
                    conflicts.extend(previous);
                }
            }
        }
        let conflicts: Vec<_> = conflicts.into_iter().map(str::to_owned).collect();
        for id in conflicts {
            let record = state.records.get_mut(&id).context("missing registration")?;
            record
                .disabled
                .get_or_insert_with(|| "registration_conflict_or_invalid_state".into());
        }
        Ok(())
    }

    fn snapshot(
        &self,
        states: &BTreeMap<String, State>,
        base: &CatalogSnapshot,
        generation: u64,
    ) -> Result<CatalogSnapshot> {
        for state in states.values() {
            check_owner_document_limit(&state.records, 128 * 1024 * 1024)?;
        }
        let live: Vec<_> = states
            .values()
            .flat_map(|state| state.records.values())
            .filter(|r| !r.removed())
            .collect();
        let mut result = base.clone();
        result.registrations = Default::default();
        result.generation = generation;
        let previous = self.catalog.read();
        let previous_names: BTreeMap<_, BTreeMap<_, _>> = previous
            .views
            .iter()
            .map(|(owner, tools)| {
                (
                    owner.as_str(),
                    tools
                        .iter()
                        .map(|tool| (tool.tool.name.as_str(), tool))
                        .collect(),
                )
            })
            .collect();
        let mut names: BTreeMap<_, BTreeSet<_>> = result
            .views
            .iter()
            .map(|(owner, tools)| {
                (
                    owner.clone(),
                    tools.iter().map(|tool| tool.tool.name.clone()).collect(),
                )
            })
            .collect();
        for record in live {
            if record.disabled.is_some() {
                result
                    .registrations
                    .owners
                    .entry(record.owner.clone())
                    .or_default()
                    .push(Self::registration(record, 0));
                continue;
            }
            let target = &record.owner;
            let cfg = self.listeners.get(target).context("target_missing")?;
            let built = record
                .built
                .as_ref()
                .context("registered catalog was not prepared")?;
            let visible = import::visible_tools(built, cfg)?;
            let visible_count = visible.len();
            let wallet = cfg
                .wallet
                .as_deref()
                .context("source management wallet unavailable")?;
            let payer = self
                .payers
                .get(wallet)
                .cloned()
                .unwrap_or_else(PaidClient::unsigned)
                .with_document_relay(self.search_relay.clone())
                .with_transport(
                    record
                        .candidate
                        .provider()
                        .map(|p| p.settings.transport())
                        .unwrap_or_default(),
                )
                .with_timeout(import::read_timeout(record.candidate.provider()))
                .with_x402_version(
                    record
                        .candidate
                        .provider()
                        .and_then(|p| p.settings.x402_version),
                )
                .with_download_limits(
                    record
                        .candidate
                        .provider()
                        .map(|p| p.settings.max_response_bytes)
                        .unwrap_or(crate::limits::RESPONSE_BYTES),
                    record
                        .candidate
                        .provider()
                        .map(|p| p.settings.max_help_bytes)
                        .unwrap_or(crate::limits::HELP_BYTES),
                )
                .public_destinations();
            let view = result.views.get_mut(target).context("target_missing")?;
            let initial_count = view.len();
            let help_origins = import::help_origins(record.candidate.provider())?;
            for tool in visible {
                let help = Arc::new(crate::catalog_state::HelpBinding::with_origins(
                    payer.clone().public_destinations(),
                    help_origins.clone(),
                ));
                ensure!(
                    names
                        .get_mut(target)
                        .context("target_missing")?
                        .insert(tool.name.clone()),
                    "tool_name_collision"
                );
                view.push(BoundTool {
                    tool: tool.clone(),
                    client: payer.clone(),
                    base: built.base.clone(),
                    source: Some((record.id.clone(), record.revision)),
                    refresh: Some(self.refresh_binding(record)),
                    help: previous_names
                        .get(target.as_str())
                        .and_then(|tools| tools.get(tool.name.as_str()).copied())
                        .filter(|bound| {
                            bound.tool.help_url == tool.help_url
                                && bound.help.compatible(&help)
                                && bound.source.as_ref().is_some_and(|(id, revision)| {
                                    id == &record.id && *revision == record.revision
                                })
                        })
                        .map(|bound| bound.help.clone())
                        .unwrap_or(help),
                });
            }
            if view.len() > initial_count
                && cfg.instructions_text.is_none()
                && let Some(instructions) = built.instructions.as_ref().filter(|s| !s.is_empty())
            {
                let text = result
                    .instructions
                    .entry(target.clone())
                    .or_default()
                    .get_or_insert_default();
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&format!("[{}]\n{instructions}", record.candidate.name));
            }
            crate::catalog::append_omissions(
                result.instructions.entry(target.clone()).or_default(),
                &record.candidate.name,
                &built.issues,
            );
            result
                .registrations
                .owners
                .entry(record.owner.clone())
                .or_default()
                .push(Self::registration(record, visible_count));
        }
        Ok(result)
    }
    fn registration(r: &Record, tool_count: usize) -> PublishedRegistration {
        let next = if r.disabled.is_some() {
            "This registration is disabled. Ask the operator to inspect its reason, repair its configuration and refresh the source where applicable. Repeating registration returns the same disabled registration. Use tools_search without source_name to look for other available tools on this MCP endpoint."
        } else if tool_count == 0 {
            "This registration has no visible tools on this MCP endpoint. Ask the operator to inspect source selections and listener tool filters. Use tools_search without source_name to look for other available endpoint tools; removing that search filter does not change operator filters."
        } else {
            "Search tools with source_name=name on this same MCP endpoint, then invoke tool_id with arguments through x402_treazury_tool_call. Optional provider help explains request contracts and advertised prices."
        };
        let mut result = json!({
            "name": r.candidate.name,
            "tool_prefix": import::tool_prefix(&r.candidate.name).ok(),
            "tool_count": tool_count,
            "status": if r.disabled.is_some() { "disabled" } else { "available" },
            "next": next
        });
        if r.disabled.is_none()
            && let Some(issues) = r
                .built
                .as_ref()
                .map(|built| &built.issues)
                .filter(|issues| !issues.is_empty())
        {
            result["omitted_operations"] = json!(issues);
        }
        r.describe_provider(&mut result);
        if let Some(reason) = &r.disabled {
            result["reason"] = json!(reason);
        }
        PublishedRegistration {
            name: r.candidate.name.clone(),
            identity: r.candidate.registration_key().into(),
            result,
        }
    }

    #[cfg(test)]
    async fn document(&self, owner: &str, url: &str) -> Result<Arc<Document>> {
        self.document_with(owner, url, None).await
    }
    async fn source_document(&self, owner: &str, candidate: &Candidate) -> Result<Arc<Document>> {
        match candidate.remote_spec() {
            Some(url) => self.document_with(owner, url, candidate.provider()).await,
            None => Ok(Arc::new(Document::local(curated::local_document(
                candidate.provider().context("provider_required")?,
            )?))),
        }
    }
    fn prune_fetches(&self) {
        let mut cache = self.fetches.lock().unwrap();
        cache.retain(|_, cell| match cell.get() {
            None => Arc::strong_count(cell) > 1,
            Some(done) => {
                let retention = if done.result.is_ok() { 300 } else { 1 };
                done.completed.elapsed() < Duration::from_secs(retention)
            }
        });
        // Active acquisitions have owners and cannot be evicted or reject new work.
        // Only optional completed retention uses the existing byte/count allowance.
        let max = (128 * 1024 * 1024 / crate::limits::SPEC_BYTES).min(8);
        let mut completed: Vec<_> = cache
            .iter()
            .filter_map(|(key, cell)| cell.get().map(|done| (key.clone(), done.completed)))
            .collect();
        completed.sort_unstable_by_key(|(_, time)| *time);
        let excess = completed.len().saturating_sub(max);
        if excess > 0 {
            tracing::debug!(
                limit_entries = max,
                evicted_entries = excess,
                "Completed import cache capacity reached; oldest completed entries evicted; active work retained"
            );
        }
        for (key, _) in completed.into_iter().take(excess) {
            cache.remove(&key);
        }
    }

    async fn document_with(
        &self,
        owner: &str,
        url: &str,
        provider: Option<&curated::AcceptedProvider>,
    ) -> Result<Arc<Document>> {
        let canonical = import::endpoint(url)?.to_string();
        let url = canonical.as_str();
        let (client, authority) = self.document_client(owner)?.pin_document_authority();
        let key = FetchKey {
            url: canonical.clone(),
            authority,
            policy: client.document_policy_key(),
            transport: provider.map(|p| p.settings.transport()).unwrap_or_default(),
            timeout: import::read_timeout(provider),
            max_spec_bytes: import::max_spec_bytes(provider),
        };
        self.prune_fetches();
        let cell = {
            let mut cache = self.fetches.lock().unwrap();
            cache
                .entry(key)
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };
        let result = cell
            .get_or_try_init(|| async {
                if crate::server::work::is_draining() {
                    return Err(anyhow::Error::new(crate::server::work::WorkDraining(
                        "work owner is draining; document import cancelled",
                    )));
                }
                match self.fetch_document(url, provider, &client).await {
                    Ok(document) => Ok(Fetched {
                        completed: Instant::now(),
                        result: Ok(Arc::new(document)),
                    }),
                    Err(error) => {
                        let failure =
                            SharedFailure::capture(&error, "source_fetch_failed_or_rejected");
                        if should_cache_import_failure(&failure) {
                            Ok(Fetched {
                                completed: Instant::now(),
                                result: Err(failure),
                            })
                        } else {
                            Err(failure.error())
                        }
                    }
                }
            })
            .await
            .and_then(|done| done.result.clone().map_err(|failure| failure.error()));
        drop(cell);
        // Completed retention must not turn active coalescing into admission.
        // Trim after completion too, so a burst leaves no oversized idle cache.
        self.prune_fetches();
        result
    }

    async fn fetch_document(
        &self,
        url: &str,
        provider: Option<&curated::AcceptedProvider>,
        client: &PaidClient,
    ) -> Result<Document> {
        #[cfg(test)]
        {
            let fixture = self.fixture_endpoint.lock().unwrap().clone();
            if let Some(url) = fixture {
                return import::fixture_fetch(
                    &url,
                    import::max_spec_bytes(provider),
                    import::read_timeout(provider),
                )
                .await;
            }
        }
        import::fetch_with(url, provider, client).await
    }
    pub async fn invoke(self: &Arc<Self>, owner: &str, name: &str, args: Value) -> Result<Value> {
        check_management_args(&args)?;
        let policy = self.policy(owner);
        match name {
            "x402_treazury_providers_add_local" => {
                ensure!(policy.local, "local_provider_management_disabled");
                ensure!(
                    args.get("provider_id").is_some() && args.get("spec_url").is_none(),
                    "provide provider_id for local registration"
                );
                self.add_source(owner, args).await
            }
            "x402_treazury_providers_add_remote" => {
                ensure!(policy.remote, "remote_provider_management_disabled");
                ensure!(
                    args.get("spec_url").is_some() && args.get("provider_id").is_none(),
                    "provide spec_url for remote registration"
                );
                self.add_source(owner, args).await
            }
            local::NAME => {
                ensure!(policy.local, "local_provider_management_disabled");
                local::list(args.as_object().context("arguments must be an object")?)
            }
            "x402_treazury_tools_search" => {
                ensure!(
                    policy.management()
                        || self
                            .listeners
                            .get(owner)
                            .is_some_and(|l| l.discover_on_demand),
                    "tool_search_disabled"
                );
                self.search_tools(owner, name, args)
            }
            _ => anyhow::bail!("unknown management tool"),
        }
    }

    fn existing_registration(
        &self,
        owner: &str,
        key: import::RegistrationKey<'_>,
    ) -> Result<Option<Value>> {
        let snapshot = self.catalog.read();
        Ok(published_registration(&snapshot, owner, key)?.cloned())
    }

    // Registration identity outlives optional fetch retention and payer replacement.
    // Keep only live add owners/waiters; publication itself stays serialized by inner.
    async fn addition_owner(
        &self,
        owner: &str,
        key: import::RegistrationKey<'_>,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let gate = {
            let mut additions = self.additions.lock().unwrap();
            additions.retain(|_, gate| gate.strong_count() > 0);
            let slot = additions.entry((owner.into(), key.into())).or_default();
            match slot.upgrade() {
                Some(gate) => gate,
                None => {
                    let gate = Arc::new(tokio::sync::Mutex::new(()));
                    *slot = Arc::downgrade(&gate);
                    gate
                }
            }
        };
        #[cfg(test)]
        if let Some(started) = self.recheck_started.lock().unwrap().take() {
            let _ = started.send(());
        }
        gate.lock_owned().await
    }

    async fn add_source(self: &Arc<Self>, owner: &str, args: Value) -> Result<Value> {
        let client = self.document_client(owner)?;
        let this = self.clone();
        let owner = owner.to_owned();
        client
            .run_owned(async move { this.add_source_owned(&owner, args).await })
            .await?
    }
    async fn add_source_owned(self: &Arc<Self>, owner: &str, args: Value) -> Result<Value> {
        ensure!(self.enabled(owner), "provider_management_disabled");
        match (args.get("provider_id"), args.get("spec_url")) {
            (Some(Value::String(_)), None) | (None, Some(Value::String(_))) => {}
            _ => anyhow::bail!("provide exactly one string provider_id or spec_url"),
        }
        let a: Add = serde_json::from_value(args)?;
        let spec_url = a
            .spec_url
            .as_deref()
            .map(|url| import::endpoint(url).map(|url| url.to_string()))
            .transpose()?;
        let key = match a.provider_id.as_deref() {
            Some(id) => import::RegistrationKey::Provider(id),
            None => import::RegistrationKey::Specification(spec_url.as_deref().unwrap()),
        };
        // Preserve accepted generic URL imports and stable provider identities;
        // re-adding never refreshes configuration or schema bytes implicitly.
        if let Some(result) = self.existing_registration(owner, key)? {
            return Ok(result);
        }
        let provider = match a.provider_id.as_deref() {
            Some(id) => Some(curated::AcceptedProvider::current(id)?),
            None => {
                let matches = crate::providers::matching_spec(spec_url.as_deref().unwrap())?;
                curated::select_spec_match(&matches, self.policy(owner).local)?
            }
        };
        let generated_name = a.name.is_none();
        let name = a.name.unwrap_or_else(|| {
            provider
                .as_ref()
                .map(|p| p.id.clone())
                .unwrap_or_else(|| import::default_source_name(spec_url.as_deref().unwrap()))
        });
        let candidate = Candidate {
            name,
            source: match provider {
                Some(provider) => import::CandidateSource::Bundled {
                    provider: Box::new(provider),
                },
                None => import::CandidateSource::Remote {
                    spec_url: spec_url.unwrap(),
                    selection: Selection::default(),
                },
            },
            lifetime: if self.listeners[owner].source_registry_file.is_some() {
                Lifetime::Persistent
            } else {
                Lifetime::Process
            },
        };
        let _addition = self
            .addition_owner(owner, candidate.registration_key())
            .await;
        if let Some(result) = self.existing_registration(owner, candidate.registration_key())? {
            return Ok(result);
        }
        if !generated_name {
            self.targets(owner, &candidate)?;
        }
        let document = self.source_document(owner, &candidate).await?;
        let result = async {
            let id = Uuid::new_v4().to_string();
            let record = Record {
                built: None,
                id,
                owner: owner.into(),
                candidate,
                targets: vec![],
                revision: 1,
                document: String::from_utf8((*document.body).clone())?,
                hash: hash(&document.body),
                format: FORMAT,
                accepted_at: epoch(),
                updated_at: epoch(),
                disabled: None,
            };
            self.commit(owner.to_owned(), generated_name, record).await
        }
        .await;
        // The blocking commit validates once under the final name before saving.
        document.validate(|_, _, _| result)
    }

    fn search_tools(self: &Arc<Self>, owner: &str, name: &str, args: Value) -> Result<Value> {
        self.search_tools_checked(owner, name, args, &[])
    }

    pub(crate) fn search_tools_with_firstparty(
        self: &Arc<Self>,
        owner: &str,
        name: &str,
        args: Value,
        firstparty: &[rmcp::model::Tool],
    ) -> Result<Value> {
        check_management_args(&args)?;
        self.search_tools_checked(owner, name, args, firstparty)
    }

    fn search_tools_checked(
        self: &Arc<Self>,
        owner: &str,
        name: &str,
        args: Value,
        firstparty: &[rmcp::model::Tool],
    ) -> Result<Value> {
        ensure!(
            self.policy(owner).management()
                || self
                    .listeners
                    .get(owner)
                    .is_some_and(|l| l.discover_on_demand),
            "tool_search_disabled"
        );
        let query: Query = serde_json::from_value(args)?;
        let snapshot = self.catalog.read();
        if let Some(source) = &query.source_name {
            import::validate_source_name(source)?;
            ensure!(
                snapshot
                    .registrations
                    .owners
                    .get(owner)
                    .is_some_and(|rows| rows.iter().any(|row| &row.name == source)),
                "source_name_unknown"
            );
        }
        search_catalog_query(
            &snapshot,
            self.catalog.instance(),
            owner,
            name,
            query,
            firstparty,
        )
    }

    async fn commit(
        self: &Arc<Self>,
        owner: String,
        generated_name: bool,
        mut record: Record,
    ) -> Result<Value> {
        #[cfg(test)]
        {
            let barrier = self.commit_barrier.lock().unwrap().take();
            if let Some((entered, release)) = barrier {
                let _ = entered.send(());
                release
                    .acquire()
                    .await
                    .context("test commit gate closed")?
                    .forget();
            }
        }
        let permit = self
            .mutations
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow::anyhow!(crate::limits::busy("mutation_queue_full", 16)))?;
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut inner = this.inner.lock().unwrap();
            // Recheck duplicate URLs under the publication lock, including racing adds.
            if let Some(r) = inner.states.get(&owner).and_then(|state| {
                state.records.values().find(|r| {
                    !r.removed()
                        && r.candidate.registration_key() == record.candidate.registration_key()
                })
            }) {
                let snapshot = this.catalog.read();
                return published_registration(&snapshot, &owner, r.candidate.registration_key())?
                    .cloned()
                    .context("registered source publication missing");
            }
            let mut states = inner.states.clone();
            let owner_state = states.entry(owner.clone()).or_default();
            if generated_name {
                let base = record.candidate.name.clone();
                let mut suffix = 1usize;
                let occupied: BTreeSet<_> = this.listeners[&owner]
                    .sources
                    .iter()
                    .map(String::as_str)
                    .chain(
                        owner_state
                            .records
                            .values()
                            .filter(|r| !r.removed())
                            .map(|r| r.candidate.name.as_str()),
                    )
                    .collect();
                while occupied.contains(record.candidate.name.as_str()) {
                    suffix += 1;
                    let tail = format!("-{suffix}");
                    record.candidate.name =
                        format!("{}{}", &base[..base.len().min(64 - tail.len())], tail);
                }
            }
            ensure!(
                !owner_state
                    .records
                    .values()
                    .any(|r| !r.removed() && r.candidate.name == record.candidate.name),
                "source_name_reserved"
            );
            record.targets = this.targets(&owner, &record.candidate)?;
            let client = this
                .document_client(&owner)
                .unwrap_or_else(|_| PaidClient::unsigned());
            let pricing = record.prepare_pricing(client)?;
            #[cfg(test)]
            this.observe_pricing_prepared(&record);
            let id = record.id.clone();
            let registration_key = RegistrationIdentity::from(record.candidate.registration_key());
            owner_state.records.insert(id, record);
            let generation = inner
                .generation
                .max(this.catalog.read().generation)
                .checked_add(1)
                .context("generation exhausted")?;
            owner_state.generation = generation;
            let snapshot = this.snapshot(&states, &inner.base, generation)?;
            let result = published_registration(&snapshot, &owner, registration_key.borrowed())?
                .cloned()
                .context("registered source publication missing")?;
            if let Some(store) = inner.stores.get_mut(&owner) {
                store.save_owner(&owner, &states[&owner])?;
            }
            #[cfg(test)]
            if this
                .crash_after_commit
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                std::process::exit(43);
            }
            #[cfg(test)]
            ensure!(
                !this
                    .fail_after_commit
                    .load(std::sync::atomic::Ordering::SeqCst),
                "injected crash after durable commit"
            );
            inner.states = states;
            inner.generation = generation;
            this.catalog.publish(snapshot);
            if let Some(pricing) = pricing {
                let _ = pricing.send(());
            }
            Ok(result)
        })
        .await?
    }
}
pub(crate) fn find_catalog_tool(
    catalog: &CatalogState,
    owner: &str,
    tool_id: &str,
) -> Result<BoundTool> {
    crate::catalog_state::find(&catalog.read(), owner, tool_id).cloned()
}
#[cfg(test)]
pub(crate) fn search_catalog(
    catalog: &CatalogState,
    owner: &str,
    name: &str,
    args: Value,
) -> Result<Value> {
    search_catalog_with_firstparty(catalog, owner, name, args, &[])
}

pub(crate) fn search_catalog_with_firstparty(
    catalog: &CatalogState,
    owner: &str,
    name: &str,
    args: Value,
    firstparty: &[rmcp::model::Tool],
) -> Result<Value> {
    check_management_args(&args)?;
    let q: Query = serde_json::from_value(args)?;
    ensure!(q.source_name.is_none(), "source_name_unknown");
    let snapshot = catalog.read();
    search_catalog_query(&snapshot, catalog.instance(), owner, name, q, firstparty)
}

fn check_owner_document_limit(records: &BTreeMap<String, Record>, limit: usize) -> Result<()> {
    let mut bytes_by_owner: BTreeMap<&str, usize> = BTreeMap::new();
    for record in records.values().filter(|r| !r.removed()) {
        *bytes_by_owner.entry(record.owner.as_str()).or_default() += record.document.len();
    }
    for bytes in bytes_by_owner.into_values() {
        crate::limits::check(
            bytes,
            limit,
            "registry_document_limit",
            "hardcoded_registry_document_bytes",
        )?;
    }
    Ok(())
}

fn check_management_args(args: &Value) -> Result<()> {
    crate::limits::check(
        serde_json::to_vec(args)?.len(),
        65536,
        "management_request_too_large",
        "hardcoded_management_request_bytes",
    )
}

// Resolve source names before projection without reserializing the caller's request.
fn search_catalog_query(
    snapshot: &CatalogSnapshot,
    instance: &str,
    owner: &str,
    name: &str,
    q: Query,
    firstparty: &[rmcp::model::Tool],
) -> Result<Value> {
    let mut candidates: Vec<_> = snapshot
        .views
        .get(owner)
        .into_iter()
        .flatten()
        .filter(|t| {
            q.source_name.as_ref().is_none_or(|name| {
                t.source.is_some()
                    && t.tool
                        .name
                        .strip_prefix("dyn_")
                        .and_then(|n| n.rsplit_once("__"))
                        .is_some_and(|(registered, _)| registered == name)
            })
        })
        .map(relevance::SearchCandidate::Api)
        .collect();
    let firstparty: Vec<_> = firstparty
        .iter()
        .filter(|_| q.source_name.is_none())
        .collect();
    candidates.extend(
        firstparty
            .iter()
            .map(|tool| relevance::SearchCandidate::FirstParty(tool)),
    );
    let available = candidates.len();
    let values = relevance::rank_candidates(candidates, q.query.as_deref().unwrap_or_default());
    let result = page(
        values,
        &q,
        snapshot.generation,
        available,
        &format!(
            "{}:{owner}:{name}:{:?}:{:?}",
            instance,
            q.source_name,
            (
                q.query.as_ref(),
                firstparty
                    .iter()
                    .map(|t| t.name.as_ref())
                    .collect::<Vec<_>>()
            )
        ),
    )?;
    Ok(result)
}
fn epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn page(
    values: Vec<relevance::SearchCandidate<'_>>,
    query: &Query,
    generation: u64,
    available: usize,
    scope: &str,
) -> Result<Value> {
    let limit = query
        .limit
        .unwrap_or(crate::limits::DEFAULT_PAGE_SIZE as u64);
    ensure!(limit > 0, "invalid page size");
    let limit = limit.min(values.len() as u64) as usize;
    let prefix = format!("{}:{generation}:", hash(scope.as_bytes()));
    let offset = if let Some(cursor) = &query.cursor {
        cursor
            .strip_prefix(&prefix)
            .context("stale_cursor: restart listing")?
            .parse::<usize>()?
    } else {
        0
    };
    ensure!(offset <= values.len(), "invalid cursor");
    let end = offset.saturating_add(limit).min(values.len());
    let items: Vec<_> = values[offset..end]
        .iter()
        .map(relevance::SearchCandidate::render)
        .collect();
    let mut result = json!({
        "items":items,
        "available":available,
        "total":values.len(),
        "catalog_generation":generation,
        "next_cursor":(end<values.len()).then(||format!("{prefix}{end}")),
    });
    if values.is_empty()
        && available > 0
        && query.query.as_ref().is_some_and(|q| !q.trim().is_empty())
    {
        result["hint"] = json!(
            "No tools matched in this scope. Try different keywords, or omit query to enumerate available tools and page with next_cursor."
        );
    }
    Ok(result)
}
async fn inspect_registries(path: &std::path::Path) -> Result<BTreeMap<String, Value>> {
    let cfg = crate::deployment::Deployment::registry_config(path, None).await?;
    let listeners = crate::deployment::routing::EffectiveBindings::project(&cfg).listeners(&cfg);
    tokio::task::spawn_blocking(move || {
        let mut registries = BTreeMap::new();
        for (owner, listener) in listeners {
            if let Some(file) = &listener.source_registry_file {
                let report = store::inspect_for_listener(file, &owner, &listener)?;
                registries.insert(owner, report);
            }
        }
        ensure!(!registries.is_empty(), "persistent registry not configured");
        Ok(registries)
    })
    .await?
}

pub async fn inspect_cli(meta_config: &std::path::Path) -> Result<()> {
    let value = inspect_registries(meta_config).await?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

enum Maintenance {
    Refresh(String),
    Remove(String),
    RemoveAll,
}

fn resolve_source(state: &State, source: &str) -> Result<String> {
    if let Some(record) = state.records.get(source) {
        ensure!(!record.removed(), "source_not_manageable");
        return Ok(source.to_owned());
    }
    let mut matches = state
        .records
        .iter()
        .filter(|(_, record)| !record.removed() && record.candidate.name == source);
    let (id, _) = matches.next().context("source_not_manageable")?;
    ensure!(
        matches.next().is_none(),
        "source name is ambiguous; use its ID"
    );
    Ok(id.clone())
}

fn advance_record(record: &mut Record) -> Result<Value> {
    record.revision = record
        .revision
        .checked_add(1)
        .context("revision exhausted")?;
    record.updated_at = epoch();
    Ok(
        json!({"source_id":record.id,"name":record.candidate.name,"server":record.owner,"revision":record.revision,"removed":record.removed()}),
    )
}

fn remove_sources(state: &mut State, source: Option<&str>) -> Result<Vec<Value>> {
    let selected = match source {
        Some(source) => vec![resolve_source(state, source)?],
        None => state
            .records
            .iter()
            .filter(|(_, record)| !record.removed())
            .map(|(id, _)| id.clone())
            .collect(),
    };
    selected
        .into_iter()
        .map(|id| {
            let record = state.records.get_mut(&id).unwrap();
            record.remove();
            advance_record(record)
        })
        .collect()
}

/// Operator-only registry maintenance. Exclusive ownership requires serving to be stopped.
pub async fn maintain_cli(
    path: &std::path::Path,
    owner: &str,
    source: &str,
    refresh: bool,
) -> Result<()> {
    maintain_cli_with_network(path, owner, source, refresh, None).await
}
pub async fn maintain_cli_with_network(
    path: &std::path::Path,
    owner: &str,
    source: &str,
    refresh: bool,
    network_override: Option<&crate::network::NetworkConfig>,
) -> Result<()> {
    let operation = if refresh {
        Maintenance::Refresh(source.to_owned())
    } else {
        Maintenance::Remove(source.to_owned())
    };
    maintain_cli_action(path, owner, operation, network_override).await
}

/// Tombstone every unremoved registration on the selected endpoint atomically.
pub async fn remove_all_cli(path: &std::path::Path, owner: &str) -> Result<()> {
    maintain_cli_action(path, owner, Maintenance::RemoveAll, None).await
}

async fn maintain_cli_action(
    path: &std::path::Path,
    owner: &str,
    operation: Maintenance,
    network_override: Option<&crate::network::NetworkConfig>,
) -> Result<()> {
    let path = path.to_owned();
    let owner = owner.to_owned();
    let network_override = network_override.cloned();
    PaidClient::unsigned()
        .run_owned(async move {
            maintain_cli_owned(&path, &owner, operation, network_override.as_ref()).await
        })
        .await?
}
async fn acquire_cli_refresh_document(
    cfg: &crate::deployment::MetaConfig,
    path: &std::path::Path,
    owner: &str,
    candidate: &Candidate,
    authority: &mut Option<crate::deployment::existing_read::ExistingRead>,
) -> Result<Document> {
    match candidate.remote_spec() {
        Some(url) => {
            let options = import::options(url, candidate.provider())?;
            async {
                match crate::discovery_relay::document::origin(&options).await {
                    Ok(document) => Ok(document),
                    Err(failure) if failure.fallback => {
                        let relay_policy = cfg
                            .relay_fallback
                            .as_ref()
                            .filter(|relay| relay.provider_metadata && relay.has_method("GET"));
                        let Some(relay_policy) = relay_policy else {
                            return Err(failure.error);
                        };
                        let relay = Arc::new(
                            crate::discovery_relay::SearchRelay::load(relay_policy, path).await?,
                        );
                        let Ok(Some(prepared)) =
                            crate::discovery_relay::document::prepare_fallback(&relay, &options)
                        else {
                            return Err(failure.error);
                        };
                        *authority = Some(
                            crate::deployment::existing_read::ExistingRead::load(cfg, owner)
                                .await?,
                        );
                        let client = authority
                            .as_ref()
                            .unwrap()
                            .client()
                            .with_document_relay(Some(relay));
                        prepared.acquire(&client, failure).await
                    }
                    Err(failure) => Err(failure.error),
                }
            }
            .await
            .inspect_err(|error| {
                crate::discovery_relay::document::log_failure(&options, error);
            })
        }
        None => Ok(Document::local(curated::local_document(
            candidate.provider().context("provider_required")?,
        )?)),
    }
}

async fn maintain_cli_owned(
    path: &std::path::Path,
    owner: &str,
    operation: Maintenance,
    network_override: Option<&crate::network::NetworkConfig>,
) -> Result<()> {
    maintain_cli_owned_with_limit(path, owner, operation, network_override, 128 * 1024 * 1024).await
}

async fn maintain_cli_owned_with_limit(
    path: &std::path::Path,
    owner: &str,
    operation: Maintenance,
    network_override: Option<&crate::network::NetworkConfig>,
    live_document_limit: usize,
) -> Result<()> {
    let (cfg, bindings) = if matches!(operation, Maintenance::Refresh(_)) {
        let (cfg, resolution) =
            crate::deployment::Deployment::validate_config_with_network(path, network_override)
                .await?;
        (cfg, Some(resolution.source_bindings))
    } else {
        let cfg = crate::deployment::Deployment::registry_config(path, network_override).await?;
        (cfg, None)
    };
    let listener = cfg.servers.get(owner).context("unknown source endpoint")?;
    let file = listener
        .source_registry_file
        .as_ref()
        .context("persistent registry not configured")?;
    ensure!(file.is_file(), "source registry does not exist");
    let (mut store, mut state) =
        store::Store::open_and_load(file, &policy::protected_paths(&cfg, path)?)?;
    ensure!(
        state.records.values().all(|record| record.owner == owner),
        "source registry belongs to another endpoint"
    );
    let mut authority = None;
    let mut possible_payment = false;
    let result: Result<Value> = async {
        let all = matches!(&operation, Maintenance::RemoveAll);
        let is_refresh = matches!(&operation, Maintenance::Refresh(_));
        let mut results = match operation {
            Maintenance::Remove(source) => remove_sources(&mut state, Some(&source))?,
            Maintenance::RemoveAll => remove_sources(&mut state, None)?,
            Maintenance::Refresh(source) => {
                let source_id = resolve_source(&state, &source)?;
                let record = state.records.get_mut(&source_id).unwrap();
                // Pending send_tools targets reserve names just as they do during restore.
                let bindings = bindings.expect("validated refresh bindings");
                require_management(listener)?;
                record.validate_for_listener(owner, &bindings.listeners(&cfg)[owner])?;
                crate::network::install(cfg.network.clone())?;
                let mut candidate = record.candidate.clone();
                if let import::CandidateSource::Bundled { provider } = &mut candidate.source {
                    **provider = curated::AcceptedProvider::current(&provider.id)?;
                }
                let document =
                    acquire_cli_refresh_document(&cfg, path, owner, &candidate, &mut authority)
                        .await?;
                possible_payment = document.payment_may_have_occurred;
                document.validate(|_, _, bytes| import::build(&candidate, bytes))?;
                let bytes = (*document.body).clone();
                record.built = None;
                record.candidate = candidate;
                record.hash = hash(&bytes);
                record.document = String::from_utf8(bytes)?;
                record.format = FORMAT;
                record.disabled = None;
                vec![advance_record(record)?]
            }
        };
        if results.is_empty() {
            return Ok(json!({"server":owner,"removed_count":0,"sources":[]}));
        }
        if is_refresh {
            check_owner_document_limit(&state.records, live_document_limit)?;
        }
        state.generation = state
            .generation
            .checked_add(1)
            .context("generation exhausted")?;
        store.save(&state)?;
        if all {
            Ok(json!({"server":owner,"removed_count":results.len(),"sources":results}))
        } else {
            Ok(results.pop().unwrap())
        }
    }
    .await;
    let cleanup = match authority {
        Some(authority) => authority.close().await,
        None => Ok(()),
    };
    let result = match (result, cleanup) {
        (Err(error), Err(_)) => Err(error.context("existing authority cleanup failed")),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Ok(result), Ok(())) => Ok(result),
    };
    let result = crate::discovery_relay::document::with_payment_context(possible_payment, result)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests;
