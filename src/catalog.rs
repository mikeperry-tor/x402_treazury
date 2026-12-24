#[cfg(test)]
mod contract_tests;
mod contracts;
mod credit_pricing;
mod input;
pub(crate) mod media;
mod overrides;
mod presentation;
#[cfg(test)]
pub(crate) use contracts::omission_instructions;
pub use contracts::{
    CatalogBuild, IncompleteCatalog, OperationIssue, SelectionNotice, Unsupported, append_omissions,
};
pub use input::BodyArgument;
pub(crate) mod diagnostics;
pub(crate) mod expansion;
#[cfg(test)]
mod expansion_tests;
mod sanitize;
pub use credit_pricing::CreditPricing;
pub(crate) use overrides::report_discarded;
pub(crate) use overrides::{OVERRIDE_PARAMS_FIELD, OVERRIDE_TEXT_FIELDS};
pub use overrides::{OverrideIssue, OverrideProblem};
pub use presentation::DescriptionRendering;

use crate::pricing::advertised::{NormalizedPrice, PricingConfig};
use anyhow::{Context, Result, bail, ensure};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const BUILTIN_TOOL_PREFIX: &str = "x402_treazury_";

/// Fixed, content-free context for catalog failures. Retains the original error
/// chain (including numeric HTTP status) without parsing human error messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadStage {
    Headers,
    Body,
    LocalRead,
    Parse,
    Configuration,
    Generation,
    Selection,
    Publication,
}
impl LoadStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Headers => "headers",
            Self::Body => "body",
            Self::LocalRead => "local_read",
            Self::Parse => "parse",
            Self::Configuration => "configuration",
            Self::Generation => "generation",
            Self::Selection => "selection",
            Self::Publication => "publication",
        }
    }
}
impl std::fmt::Display for LoadStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "catalog {} failed", self.label())
    }
}
impl std::error::Error for LoadStage {}

/// Authored selection/configuration errors cannot be suppressed as an optional
/// remote outage. Keep the detailed cause for the operator without classifying
/// failures by their human-readable text.
#[derive(Debug)]
pub(crate) struct ToolConfigurationError {
    error: anyhow::Error,
    reason: &'static str,
}
impl std::fmt::Display for ToolConfigurationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid provider tool configuration: {}", self.error)
    }
}
impl std::error::Error for ToolConfigurationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

/// A local acquisition setup fault, distinct from rejected remote content.
#[derive(Debug)]
pub(crate) struct LocalCatalogFailure;
impl std::fmt::Display for LocalCatalogFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("catalog transport configuration failed")
    }
}
impl std::error::Error for LocalCatalogFailure {}

const PATH_SEGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// Local snapshot lifetime. Zero seconds disables disk persistence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum CacheLifetime {
    #[default]
    Indefinite,
    Seconds(u64),
}

impl Serialize for CacheLifetime {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Indefinite => serializer.serialize_str("indefinite"),
            Self::Seconds(seconds) => serializer.serialize_u64(*seconds),
        }
    }
}
impl<'de> Deserialize<'de> for CacheLifetime {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Value {
            Seconds(u64),
            Name(String),
        }
        match Value::deserialize(deserializer)? {
            Value::Seconds(seconds) => Ok(Self::Seconds(seconds)),
            Value::Name(name) if name == "indefinite" => Ok(Self::Indefinite),
            _ => Err(serde::de::Error::custom(
                "expected nonnegative seconds or 'indefinite'",
            )),
        }
    }
}
impl From<u64> for CacheLifetime {
    fn from(seconds: u64) -> Self {
        Self::Seconds(seconds)
    }
}
impl CacheLifetime {
    pub(crate) fn disabled(self) -> bool {
        self == Self::Seconds(0)
    }
    pub(crate) fn expires(self, stored: u64, delay: std::time::Duration) -> u64 {
        match self {
            Self::Indefinite => crate::http_cache::INDEFINITE_EXPIRY,
            Self::Seconds(seconds) => stored
                .saturating_add(seconds.saturating_sub(delay.as_secs()))
                .min(crate::http_cache::INDEFINITE_EXPIRY - 1),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Runtime-only policy for ordinary deployment serving and warming.
    #[serde(skip)]
    #[doc(hidden)]
    pub allow_empty_selection: bool,
    #[serde(skip)]
    #[doc(hidden)]
    pub selection_notices: Vec<SelectionNotice>,
    /// Deployment source identity for discovery diagnostics, independent of tool prefixes.
    #[serde(skip)]
    pub discovery_source: Option<String>,
    #[serde(skip)]
    pub cache_revisions: std::collections::BTreeMap<String, String>,
    #[serde(skip)]
    pub relay_fallback: Option<std::sync::Arc<crate::discovery_relay::Relay>>,
    /// Only deferred serving discovery waits for its SOCKS prerequisite.
    #[serde(skip)]
    #[doc(hidden)]
    pub wait_for_startup_socks: bool,
    pub http_cache_enabled: bool,
    /// Local catalog snapshot lifetime; zero disables catalog disk caching.
    pub catalog_cache_ttl_seconds: CacheLifetime,
    /// Unconditional acquisition requested by explicit warm or source refresh.
    #[serde(skip)]
    pub catalog_cache_force_refresh: bool,
    #[serde(skip)]
    pub catalog_pricing_refresh: bool,
    #[serde(skip)]
    pub catalog_pricing_expires: Option<u64>,
    #[serde(skip)]
    #[doc(hidden)]
    pub http_cache_directory: Option<std::path::PathBuf>,
    /// Only the explicit cache-warming command sets this; serving never changes egress.
    #[serde(skip)]
    #[doc(hidden)]
    pub http_cache_direct_warm_target: Option<crate::network::NetworkPolicy>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reliability_tags: Vec<crate::provider_status::ReliabilityTag>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reliability_note: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub response_mappings: BTreeMap<String, crate::output::ResponseMapping>,
    #[serde(skip_serializing_if = "crate::output::ImageLimits::is_default")]
    pub image_limits: crate::output::ImageLimits,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_traffic: Option<crate::cover::Config>,
    /// Explicit provider/source opt-out, including inherited cover settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_traffic_enabled: Option<bool>,
    pub allow_http1: bool,
    pub allow_tls12: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x402_version: Option<crate::payment::X402Version>,
    pub read_timeout_seconds: Option<f64>,
    pub max_response_bytes: usize,
    pub max_help_bytes: usize,
    pub max_spec_bytes: usize,
    pub spec: String,
    /// Optional protocol metadata for providers selected as relay adapters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_format: Option<String>,
    pub name: Option<String>,
    /// Searchable provider capabilities, separate from agent instructions.
    pub description: Option<String>,
    pub base_url: Option<String>,
    /// Opt into absolute request URLs carried by an OpenAPI operation extension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_url_extension: Option<String>,
    pub prefix: Option<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub include_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_tools: Vec<String>,
    /// Advisory generated-name selectors; selection requires explicit opt-in.
    pub recommended_tools: Vec<String>,
    pub use_recommended_tools: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub include_operations: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_operations: Vec<String>,
    /// Internal escape hatch for integrations that need both same-path methods.
    pub prefer_post: bool,
    pub tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<crate::pricing::advertised::PricingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit_pricing: Option<CreditPricing>,
    pub overrides: Value,
    pub additional_properties: Option<bool>,
    pub instructions_text: Option<String>,
    pub help_url: Option<String>,
    pub max_description_chars: Option<usize>,
}

impl Config {
    pub(crate) fn diagnostic_source(&self) -> &str {
        self.discovery_source
            .as_deref()
            .or(self.prefix.as_deref())
            .and_then(crate::catalog::diagnostics::tool_pattern_label)
            .unwrap_or("standalone")
    }

    /// Inspect override tables and value types without loading a catalog.
    pub fn override_container_issues(&self) -> Vec<OverrideIssue> {
        overrides::container_issues(&self.overrides)
    }

    pub(crate) fn check_override_container(&self) -> Result<()> {
        overrides::check_issues(&self.override_container_issues())
    }

    /// Translate the standalone operation key into a complete pricing declaration.
    pub fn catalog_pricing(key: &str) -> Result<PricingConfig> {
        let pricing = PricingConfig::catalog(key);
        pricing.validate()?;
        Ok(pricing)
    }

    /// Compile advice once for an operator inventory; tool contracts stay unchanged.
    pub fn recommendation_matcher(&self) -> Result<impl Fn(&str) -> bool> {
        let patterns = self
            .recommended_tools
            .iter()
            .map(|selector| crate::deployment::pattern(selector))
            .collect::<Result<Vec<_>>>()?;
        Ok(move |name: &str| patterns.iter().any(|pattern| pattern.is_match(name)))
    }

    pub fn transport(&self) -> crate::network::HttpPolicy {
        crate::network::HttpPolicy {
            allow_http1: self.allow_http1,
            allow_tls12: self.allow_tls12,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            allow_empty_selection: false,
            selection_notices: Vec::new(),
            discovery_source: None,
            cache_revisions: Default::default(),
            relay_fallback: None,
            wait_for_startup_socks: false,
            http_cache_enabled: true,
            catalog_cache_ttl_seconds: CacheLifetime::Indefinite,
            catalog_cache_force_refresh: false,
            catalog_pricing_refresh: false,
            catalog_pricing_expires: None,
            http_cache_directory: None,
            http_cache_direct_warm_target: None,
            reliability_tags: vec![],
            reliability_note: String::new(),
            response_mappings: BTreeMap::new(),
            image_limits: Default::default(),
            cover_traffic: None,
            cover_traffic_enabled: None,
            allow_http1: false,
            allow_tls12: false,
            x402_version: None,
            read_timeout_seconds: None,
            max_response_bytes: crate::limits::RESPONSE_BYTES,
            max_help_bytes: crate::limits::HELP_BYTES,
            max_spec_bytes: crate::limits::SPEC_BYTES,
            spec: String::new(),
            relay_format: None,
            name: None,
            description: None,
            base_url: None,
            operation_url_extension: None,
            prefix: None,
            include: vec![],
            exclude: vec![],
            include_tools: vec![],
            exclude_tools: vec![],
            recommended_tools: vec![],
            use_recommended_tools: false,
            include_operations: vec![],
            exclude_operations: vec![],
            prefer_post: true,
            tags: vec![],
            exclude_tags: vec![],
            pricing: None,
            credit_pricing: None,
            overrides: json!({}),
            additional_properties: None,
            instructions_text: None,
            help_url: None,
            max_description_chars: None,
        }
    }
}

/// Operator-only metadata; MCP publication continues to use ToolSpec directly.
#[derive(Serialize)]
pub struct ToolInspection<'a> {
    #[serde(flatten)]
    pub tool: &'a ToolSpec,
    pub recommended: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeaderParameter {
    pub name: String,
    pub required: bool,
    pub explode: bool,
}

pub(crate) mod headers;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolSpec {
    #[serde(skip)]
    pub advertised_pricing: crate::pricing::advertised::AdvertisedPricing,
    #[serde(skip)]
    pub catalog_hints: Option<std::sync::Arc<crate::pricing::runtime::CatalogHints>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_mapping: Option<crate::output::ResponseMapping>,
    #[serde(
        default,
        skip_serializing_if = "crate::output::ImageLimits::is_default"
    )]
    pub image_limits: crate::output::ImageLimits,
    pub name: String,
    /// The uncollapsed name participates in exclusions and source routing only.
    #[serde(skip)]
    pub legacy_name: Option<String>,
    pub description: String,
    #[serde(skip)]
    pub description_rendering: Option<DescriptionRendering>,
    pub method: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_url: Option<String>,
    pub input_schema: Value,
    pub param_routes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub header_params: BTreeMap<String, HeaderParameter>,
    pub has_body: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help_url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub wire_names: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole_body: Option<BodyArgument>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub body_closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_media_type: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RoutedRequest {
    pub method: String,
    pub url: String,
    pub query: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    pub body: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_media_type: Option<String>,
}

impl ToolSpec {
    fn absolute_target(path: &str, overridden: bool) -> bool {
        overridden || path.starts_with("https://") || path.starts_with("http://")
    }

    /// URL supplying the destination origin for a prepared inventory entry.
    /// Help takes precedence over the operation that would otherwise be routed.
    pub fn target_origin<'a>(
        base: Option<&'a str>,
        path: Option<&'a str>,
        request: Option<&'a str>,
        help: Option<&'a str>,
    ) -> Result<&'a str> {
        if let Some(url) = help {
            return Ok(url);
        }
        let path = request.or(path).context("tool path missing")?;
        if Self::absolute_target(path, request.is_some()) {
            Ok(path)
        } else {
            base.context("source base URL missing")
        }
    }

    pub(crate) fn matches_selector(&self, pattern: &Regex, exclusion: bool) -> bool {
        matches_name(
            pattern,
            &self.name,
            self.legacy_name.as_deref().filter(|_| exclusion),
        )
    }

    pub fn route(&self, base_url: &str, args: &Map<String, Value>) -> Result<RoutedRequest> {
        let mut path = self.request_url.as_ref().unwrap_or(&self.path).clone();
        let mut query = BTreeMap::new();
        let mut body = Map::new();
        let mut whole_body = None;
        let mut assigned = BTreeSet::new();
        let headers = headers::route(&self.header_params, args)?;
        for (key, value) in args {
            if self
                .whole_body
                .as_ref()
                .is_some_and(|body| body.name == *key)
            {
                whole_body = Some(value.clone());
                continue;
            }
            if (self.whole_body.is_some() || self.body_closed)
                && !self.param_routes.contains_key(key)
                && !self.header_params.contains_key(key)
            {
                bail!("unknown argument outside the declared JSON body and parameters");
            }
            if self.header_params.contains_key(key) {
                continue;
            }
            let wire = self.wire_names.get(key).unwrap_or(key);
            let location = self
                .param_routes
                .get(key)
                .map(String::as_str)
                .unwrap_or(if self.has_body { "body" } else { "query" });
            ensure!(
                matches!(location, "path" | "query" | "body"),
                "unsupported routed parameter location"
            );
            ensure!(
                location != "body" || self.has_body,
                "body route has no request body"
            );
            ensure!(
                assigned.insert((location, wire)),
                "duplicate routed parameter identity"
            );
            match location {
                "path" => {
                    if value.is_null() {
                        continue;
                    }
                    ensure!(
                        value.is_string() || value.is_number() || value.is_boolean(),
                        "path parameter values must be scalars"
                    );
                    let value = arg_text(value);
                    // URL parsing removes dot segments, including percent-encoded
                    // dots. Reject them before they can escape the selected route.
                    ensure!(value != "." && value != "..", "dot path parameter rejected");
                    path = path.replace(
                        &format!("{{{wire}}}"),
                        &utf8_percent_encode(&value, PATH_SEGMENT).to_string(),
                    )
                }
                "query" => {
                    if !value.is_null() {
                        query.insert(wire.clone(), value.clone());
                    }
                }
                _ => {
                    body.insert(wire.clone(), value.clone());
                }
            }
        }
        ensure!(
            self.whole_body
                .as_ref()
                .is_none_or(|body| !body.required || whole_body.is_some()),
            "required JSON body argument is missing"
        );
        ensure!(
            !path.contains('{'),
            "missing path parameter for {}",
            diagnostics::tool_label(&self.name)
        );
        // A template literal and an empty argument can also form a dot
        // segment. Inspect the assembled path, with one URL decoding pass.
        ensure!(
            !path
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .split('/')
                .any(|segment| {
                    let decoded = percent_encoding::percent_decode_str(segment).collect::<Vec<_>>();
                    decoded == b"." || decoded == b".."
                }),
            "dot path segment rejected"
        );
        // httpx appends relative paths to base_url, including a gateway prefix.
        let url = if Self::absolute_target(&path, self.request_url.is_some()) {
            path
        } else {
            format!(
                "{}/{}",
                base_url.trim_end_matches('/'),
                path.trim_start_matches('/')
            )
        };
        reqwest::Url::parse(&url).context("invalid request URL")?;
        Ok(RoutedRequest {
            headers,
            method: self.method.clone(),
            url,
            query,
            body: if self.whole_body.is_some() {
                whole_body
            } else {
                self.has_body.then_some(Value::Object(body))
            },
            json_media_type: self.json_media_type.clone(),
        })
    }
}

pub fn arg_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        _ => value.to_string(),
    }
}

pub fn slug(text: &str) -> String {
    static RE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new("[^0-9a-z]+").expect("constant regex"));
    RE.replace_all(&text.to_lowercase(), "_")
        .trim_matches('_')
        .to_string()
}

fn path_suffix(path: &str) -> String {
    let mut segments = Vec::new();
    for segment in path.split('/') {
        let part = slug(segment);
        if !part.is_empty() && segments.last() != Some(&part) {
            segments.push(part);
        }
    }
    segments.join("_")
}

pub fn default_prefix(base: &str) -> Result<String> {
    let url = reqwest::Url::parse(base)?;
    let mut labels: Vec<_> = url.host_str().unwrap_or("api").split('.').collect();
    if labels.len() > 1 && matches!(labels[0], "api" | "www") {
        labels.remove(0);
    }
    if labels.len() > 1 {
        labels.pop();
    }
    Ok(slug(&labels.join(".")))
}

fn anchor<'a>(path: &str, prefixes: &'a [String]) -> Option<&'a str> {
    prefixes
        .iter()
        .filter(|p| path == p.as_str() || path.starts_with(&format!("{p}/")))
        .max_by_key(|p| p.len())
        .map(String::as_str)
}

pub async fn load_json(source: &str, http: &reqwest::Client) -> Result<Value> {
    load_json_with_limit(source, http, crate::limits::SPEC_BYTES).await
}
pub async fn load_json_with_limit(
    source: &str,
    http: &reqwest::Client,
    limit: usize,
) -> Result<Value> {
    if !source.starts_with("https://") && !source.starts_with("http://") {
        tracing::debug!(cache = "local_file", "Catalog loading local file");
        let bytes = tokio::fs::read(source)
            .await
            .context(LoadStage::LocalRead)?;
        return parse_document(&bytes);
    }
    crate::network::provider_url(source)?;
    let started = std::time::Instant::now();
    let response = crate::http_cache::discovery_get(http, source)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context(LoadStage::Headers)?
        .error_for_status()
        .map_err(reqwest::Error::without_url)
        .context(LoadStage::Headers)?;
    tracing::debug!(target: "x402_treazury::startup",
        headers_ms = started.elapsed().as_millis() as u64,
        "Catalog response headers received; reading body");
    crate::network::log_http(&response, "catalog");
    let (_, _, bytes) = read_catalog_body(response, limit)
        .await
        .context(LoadStage::Body)?;
    parse_document(&bytes)
}
/// An unsigned load can retain its exact relay continuation without repeating
/// origin I/O. The continuation owns its configuration and shared relay state.
#[derive(Clone, Debug)]
pub struct LoadedCatalog {
    pub document: std::sync::Arc<Value>,
    pub hints: Option<std::sync::Arc<crate::pricing::runtime::CatalogHints>>,
    /// None is an authored local document; remote expiry is independent of storage.
    pub advertised_expires: Option<u64>,
    pub(crate) pending: Option<std::sync::Arc<PendingCatalog>>,
    pub(crate) refresh_pricing: bool,
}
#[derive(Debug)]
pub(crate) struct PendingCatalog {
    slot: crate::http_cache::Slot,
    entry: Option<crate::http_cache::Entry>,
    committed: tokio::sync::OnceCell<Option<std::sync::Arc<crate::pricing::runtime::CatalogHints>>>,
}
impl LoadedCatalog {
    /// Bind optional pricing acquisition to this catalog generation and expiry.
    pub fn configure_pricing(&self, config: &mut Config) {
        config.catalog_pricing_refresh = self.refresh_pricing;
        config.catalog_pricing_expires = self.advertised_expires;
    }

    /// Persist acquired bytes only after the caller accepts their content.
    /// API sources must validate generation, routing and required completeness first.
    /// Cache failure is best effort; accepted content remains usable.
    pub async fn commit(&mut self) {
        self.commit_if_current(None).await;
    }

    pub(crate) async fn commit_if_current(
        &mut self,
        advertisement: Option<crate::pricing::advertised::AdvertisedPricing>,
    ) {
        if let Some(pending) = self.pending.take() {
            self.hints = pending
                .committed
                .get_or_init(|| {
                    pending
                        .slot
                        .write_if_current(pending.entry.clone(), advertisement)
                })
                .await
                .clone();
        }
    }
}
fn stage_catalog(
    document: Value,
    slot: Option<crate::http_cache::Slot>,
    entry: Option<crate::http_cache::Entry>,
    expires: u64,
) -> LoadedCatalog {
    let mut document = loaded(document, None, Some(expires));
    document.refresh_pricing = true;
    if let Some(slot) = slot {
        document.pending = Some(std::sync::Arc::new(PendingCatalog {
            slot,
            entry,
            committed: tokio::sync::OnceCell::new(),
        }));
    }
    document
}
impl std::ops::Deref for LoadedCatalog {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.document
    }
}
impl From<std::sync::Arc<LoadedCatalog>> for LoadedCatalog {
    fn from(value: std::sync::Arc<LoadedCatalog>) -> Self {
        (*value).clone()
    }
}
impl From<std::sync::Arc<Value>> for LoadedCatalog {
    fn from(document: std::sync::Arc<Value>) -> Self {
        Self {
            document,
            hints: None,
            advertised_expires: None,
            pending: None,
            refresh_pricing: false,
        }
    }
}
fn loaded(
    document: Value,
    hints: Option<std::sync::Arc<crate::pricing::runtime::CatalogHints>>,
    advertised_expires: Option<u64>,
) -> LoadedCatalog {
    LoadedCatalog {
        document: std::sync::Arc::new(document),
        hints,
        advertised_expires,
        pending: None,
        refresh_pricing: false,
    }
}
pub(crate) enum CatalogLoad {
    Ready(LoadedCatalog),
    RelayPending(Box<RelayContinuation>),
}
pub(crate) struct RelayContinuation {
    config: Config,
    origin_error: anyhow::Error,
    retry_after: Option<crate::network::RetryAfter>,
}
impl RelayContinuation {
    #[cfg(test)]
    pub(crate) async fn resume(&self) -> Result<LoadedCatalog> {
        self.resume_mode(
            None,
            None,
            None,
            crate::discovery_relay::document::RequestKind::Document,
        )
        .await
    }
    async fn resume_bounded(
        &self,
        gate: std::sync::Arc<crate::network::DiscoveryCapacity>,
        phase: Option<CatalogPhase>,
    ) -> Result<LoadedCatalog> {
        self.resume_mode(
            Some(gate),
            None,
            phase,
            crate::discovery_relay::document::RequestKind::Document,
        )
        .await
    }
    pub(crate) async fn resume_when_ready(
        &self,
        gate: std::sync::Arc<crate::network::DiscoveryCapacity>,
        readiness: crate::discovery_relay::CatalogReadiness,
    ) -> Result<LoadedCatalog> {
        self.resume_mode(
            Some(gate),
            Some(readiness),
            None,
            crate::discovery_relay::document::RequestKind::Document,
        )
        .await
    }
    #[tracing::instrument(name = "catalog_relay", skip_all, fields(
        source = self.config.diagnostic_source()
    ))]
    async fn resume_mode(
        &self,
        gate: Option<std::sync::Arc<crate::network::DiscoveryCapacity>>,
        readiness: Option<crate::discovery_relay::CatalogReadiness>,
        phase: Option<CatalogPhase>,
        kind: crate::discovery_relay::document::RequestKind,
    ) -> Result<LoadedCatalog> {
        let cfg = &self.config;
        let error = &self.origin_error;
        let http_error = error.downcast_ref::<reqwest::Error>();
        let reason = if let Some(http) = http_error {
            if http.status().is_some() {
                "http_status"
            } else {
                crate::payment::diagnostics::transport_reason(http)
            }
        } else {
            error
                .downcast_ref::<LoadStage>()
                .map(|s| s.label())
                .unwrap_or("fetch")
        };
        if kind != crate::discovery_relay::document::RequestKind::Pricing {
            crate::discovery_relay::log_fallback(
                cfg,
                "catalog",
                reason,
                http_error
                    .and_then(reqwest::Error::status)
                    .map(|s| s.as_u16()),
            );
        }
        let relay = cfg.relay_fallback.as_ref().expect("captured relay");
        let response = if cfg.catalog_cache_force_refresh {
            relay
                .fetch_static(
                    &cfg.spec,
                    cfg.max_spec_bytes,
                    "max_spec_bytes",
                    gate.into_iter().collect(),
                    self.retry_after,
                    Some(std::time::Instant::now()),
                    None,
                    phase,
                )
                .await
        } else if let Some(readiness) = readiness {
            relay
                .fetch_when_ready_bounded(
                    &cfg.spec,
                    cfg.max_spec_bytes,
                    "max_spec_bytes",
                    gate,
                    readiness,
                    self.retry_after,
                )
                .await
        } else {
            relay
                .fetch_static(
                    &cfg.spec,
                    cfg.max_spec_bytes,
                    "max_spec_bytes",
                    gate.into_iter().collect(),
                    self.retry_after,
                    None,
                    None,
                    phase,
                )
                .await
        }
        .inspect_err(|error| {
            // The deferred catalog owner reports authored configuration problems
            // with the source and operator action.
            if kind != crate::discovery_relay::document::RequestKind::Pricing
                && !error.is::<diagnostics::Problem>()
            {
                crate::discovery_relay::log_failure(cfg, "catalog", error);
            }
        })?;
        // The relay has already validated complete JSON before caching the response.
        let document = parse_document(&response.body)?;
        let expires = crate::http_cache::advertised_expiry(
            cfg.catalog_cache_ttl_seconds,
            response.catalog_cache_age(),
        );
        let slot = crate::discovery_relay::slot_for(
            cfg,
            &cfg.spec,
            "catalog",
            cfg.max_spec_bytes,
            &response.cache_key,
        );
        let entry = crate::http_cache::Metadata::from_relay_headers(
            &response.headers,
            response.catalog_cache_age(),
            Some(cfg.catalog_cache_ttl_seconds),
        )
        .filter(|m| m.fresh())
        .map(|metadata| crate::http_cache::Entry {
            hints: None,
            metadata,
            data: response.body.clone(),
        });
        Ok(stage_catalog(
            document,
            slot.map(|slot| slot.replacement()),
            entry,
            expires,
        ))
    }
}

#[cfg(test)]
pub(crate) async fn load_and_commit_json_discovery(
    cfg: &Config,
    network: &crate::network::NetworkContext,
) -> Result<Value> {
    let mut document = load_json_discovery_bounded(cfg, network, None).await?;
    // These tests accept the document as soon as it parses.
    document.commit().await;
    Ok((*document.document).clone())
}

/// Acquire a document without persisting newly downloaded or revalidated bytes.
/// Call [`LoadedCatalog::commit`] after accepting the document for its intended use.
pub async fn load_json_discovery_bounded(
    cfg: &Config,
    network: &crate::network::NetworkContext,
    gate: Option<std::sync::Arc<crate::network::DiscoveryCapacity>>,
) -> Result<LoadedCatalog> {
    load_json_discovery_tracked(cfg, network, gate, None).await
}

pub(crate) async fn load_json_discovery_tracked(
    cfg: &Config,
    network: &crate::network::NetworkContext,
    gate: Option<std::sync::Arc<crate::network::DiscoveryCapacity>>,
    phase: Option<&CatalogPhase>,
) -> Result<LoadedCatalog> {
    match prepare_json_discovery_tracked(cfg, network, gate.clone(), phase).await? {
        CatalogLoad::Ready(document) => Ok(document),
        CatalogLoad::RelayPending(pending) => match gate {
            Some(gate) => pending.resume_bounded(gate, phase.cloned()).await,
            None => {
                pending
                    .resume_mode(
                        None,
                        None,
                        phase.cloned(),
                        crate::discovery_relay::document::RequestKind::Document,
                    )
                    .await
            }
        },
    }
}

/// Optional pricing shares acquisition and financial ownership with catalogs;
/// its source-generation owner reports terminal availability at INFO.
#[cfg(test)]
pub(crate) async fn load_json_pricing(
    cfg: &Config,
    network: &crate::network::NetworkContext,
    gate: Option<std::sync::Arc<crate::network::DiscoveryCapacity>>,
) -> Result<LoadedCatalog> {
    load_json_pricing_tracked(cfg, network, gate, None).await
}

pub(crate) async fn load_json_pricing_tracked(
    cfg: &Config,
    network: &crate::network::NetworkContext,
    gate: Option<std::sync::Arc<crate::network::DiscoveryCapacity>>,
    phase: Option<&CatalogPhase>,
) -> Result<LoadedCatalog> {
    match prepare_json_discovery_tracked(cfg, network, gate.clone(), phase).await? {
        CatalogLoad::Ready(document) => Ok(document),
        CatalogLoad::RelayPending(pending) => {
            pending
                .resume_mode(
                    gate,
                    None,
                    phase.cloned(),
                    crate::discovery_relay::document::RequestKind::Pricing,
                )
                .await
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum CatalogStage {
    Starting = 0,
    CacheCheck = 1,
    WaitingForSocks = 2,
    WaitingForTorSlot = 3,
    DownloadingOrigin = 4,
    RetryDelay = 5,
    RelayQueued = 6,
    RelayDownloading = 7,
    AwaitingRelayFunds = 8,
}

impl CatalogStage {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::CacheCheck,
            2 => Self::WaitingForSocks,
            3 => Self::WaitingForTorSlot,
            4 => Self::DownloadingOrigin,
            5 => Self::RetryDelay,
            6 => Self::RelayQueued,
            7 => Self::RelayDownloading,
            8 => Self::AwaitingRelayFunds,
            _ => Self::Starting,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::CacheCheck => "cache_check",
            Self::WaitingForSocks => "waiting_for_socks",
            Self::WaitingForTorSlot => "waiting_for_tor_slot",
            Self::DownloadingOrigin => "downloading_origin",
            Self::RetryDelay => "retry_delay",
            Self::RelayQueued => "relay_queued",
            Self::RelayDownloading => "relay_downloading",
            Self::AwaitingRelayFunds => "awaiting_relay_funds",
        }
    }

    pub(crate) fn is_downloading(self) -> bool {
        matches!(self, Self::DownloadingOrigin | Self::RelayDownloading)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CatalogPhase(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl CatalogPhase {
    pub(crate) fn new() -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicU8::new(
            CatalogStage::Starting as u8,
        )))
    }

    pub(crate) fn set(&self, stage: CatalogStage) {
        self.0
            .store(stage as u8, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> CatalogStage {
        CatalogStage::from_u8(self.0.load(std::sync::atomic::Ordering::Relaxed))
    }
}

fn set_phase(phase: Option<&CatalogPhase>, stage: CatalogStage) {
    if let Some(phase) = phase {
        phase.set(stage);
    }
}

#[cfg(test)]
pub(crate) async fn prepare_json_discovery_with(
    cfg: &Config,
    network: &crate::network::NetworkContext,
) -> Result<CatalogLoad> {
    prepare_json_discovery_tracked(cfg, network, None, None).await
}

#[tracing::instrument(name = "catalog", skip_all, fields(source = cfg.discovery_source.as_deref().unwrap_or("standalone")))]
pub(crate) async fn prepare_json_discovery_tracked(
    cfg: &Config,
    network: &crate::network::NetworkContext,
    gate: Option<std::sync::Arc<crate::network::DiscoveryCapacity>>,
    phase: Option<&CatalogPhase>,
) -> Result<CatalogLoad> {
    if cfg.spec.starts_with("http://") || cfg.spec.starts_with("https://") {
        crate::network::provider_url(&cfg.spec)?;
    }
    tracing::debug!(
        cache = crate::http_cache::Slot::availability(cfg, "catalog"),
        "Catalog disk cache configuration"
    );
    set_phase(phase, CatalogStage::CacheCheck);
    for slot in crate::discovery_relay::slots(cfg, &cfg.spec, "catalog", cfg.max_spec_bytes) {
        if cfg.catalog_cache_force_refresh {
            continue;
        }
        slot.check_revision().await;
        let Some(entry) = slot.read().await.filter(|e| e.metadata.fresh()) else {
            continue;
        };
        if let Ok(document) = parse_document(&entry.data) {
            tracing::debug!(
                cache = "relay_disk_hit",
                "Catalog JSON read from fresh relay cache; content supplied by configured relay; tool generation and validation still required"
            );
            let expires = entry.metadata.expires;
            return Ok(CatalogLoad::Ready(loaded(
                document,
                entry.hints,
                Some(expires),
            )));
        }
        slot.write(None).await;
    }
    let result = load_json_discovery_origin(
        cfg,
        network,
        crate::http_cache::Slot::new(cfg, &cfg.spec, "catalog", cfg.max_spec_bytes),
        gate.as_ref(),
        phase,
    )
    .await;
    let failure = match result {
        Ok(doc) => return Ok(CatalogLoad::Ready(doc)),
        Err(failure) => failure,
    };
    if !failure.fallback {
        if failure.kind == crate::network::acquisition::FailureKind::Local
            && !failure.error.is::<crate::limits::DownloadLimit>()
        {
            return Err(failure.error.context(LocalCatalogFailure));
        }
        if failure
            .error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_builder)
        {
            return Err(failure.error.context(LocalCatalogFailure));
        }
        return Err(failure.error);
    }
    let error = failure.error;
    let retry_after = failure.retry_after;
    let Some(_) = &cfg.relay_fallback else {
        return Err(error);
    };
    if !(cfg.spec.starts_with("https://") || cfg.spec.starts_with("http://")) {
        return Err(error);
    }
    Ok(CatalogLoad::RelayPending(Box::new(RelayContinuation {
        config: cfg.clone(),
        origin_error: error,
        retry_after,
    })))
}

async fn load_json_discovery_origin(
    cfg: &Config,
    network: &crate::network::NetworkContext,
    slot: Option<crate::http_cache::Slot>,
    gate: Option<&std::sync::Arc<crate::network::DiscoveryCapacity>>,
    phase: Option<&CatalogPhase>,
) -> std::result::Result<LoadedCatalog, crate::network::acquisition::Failure> {
    let source = &cfg.spec;
    if !source.starts_with("https://") && !source.starts_with("http://") {
        tracing::debug!(cache = "local_file", "Catalog loading local file");
        let bytes = tokio::fs::read(source)
            .await
            .context(LoadStage::LocalRead)
            .map_err(crate::network::acquisition::Failure::local)?;
        return Ok(loaded(
            parse_document(&bytes).map_err(crate::network::acquisition::Failure::validation)?,
            None,
            None,
        ));
    }

    if let Some(slot) = &slot {
        slot.check_revision().await;
    }
    let cached = if cfg.catalog_cache_force_refresh {
        None
    } else {
        read_cached_catalog(slot.as_ref()).await
    };
    if cached
        .as_ref()
        .is_some_and(|(entry, _)| entry.metadata.fresh())
    {
        tracing::debug!(
            cache = "disk_hit",
            "Catalog JSON read from fresh HTTP disk cache; tool generation and validation still required"
        );
        return Ok({
            let (entry, document) = cached.expect("fresh cached document");
            let expires = entry.metadata.expires;
            loaded(document, entry.hints, Some(expires))
        });
    }

    if cfg.wait_for_startup_socks {
        set_phase(phase, CatalogStage::WaitingForSocks);
        network.wait_for_startup_socks().await;
    }
    let conditional = cached
        .as_ref()
        .map(|(entry, _)| entry)
        .filter(|e| e.metadata.has_validator());
    let cache = if slot.is_none() {
        "unavailable"
    } else if conditional.is_some() {
        "revalidate"
    } else if cached.is_some() {
        "expired"
    } else {
        "miss"
    };
    tracing::debug!(
        cache,
        conditional = conditional.is_some(),
        "Catalog fetching origin"
    );

    fetch_catalog_origin(cfg, network, conditional, slot.as_ref(), gate, phase).await
}

async fn fetch_catalog_origin(
    cfg: &Config,
    network: &crate::network::NetworkContext,
    conditional: Option<&crate::http_cache::Entry>,
    slot: Option<&crate::http_cache::Slot>,
    gate: Option<&std::sync::Arc<crate::network::DiscoveryCapacity>>,
    phase: Option<&CatalogPhase>,
) -> std::result::Result<LoadedCatalog, crate::network::acquisition::Failure> {
    use crate::network::acquisition::{self, Failure};
    let source = &cfg.spec;
    let id = crate::network::IsolationId::discovery(source).map_err(Failure::local)?;
    let timeout = cfg
        .read_timeout_seconds
        .map(std::time::Duration::from_secs_f64);
    let selected = network
        .http_participating(&id, source, timeout, false, cfg.transport())
        .map_err(Failure::local)?;
    let acquired = acquisition::run(
        network,
        selected.clone(),
        cfg.http_cache_direct_warm_target.is_some(),
        |current, number, max| async move {
            let outcome: std::result::Result<LoadedCatalog, Failure> = async {
                let _permit = match gate {
                    Some(gate) => {
                        if current.uses_tor() {
                            set_phase(phase, CatalogStage::WaitingForTorSlot);
                        }
                        gate.acquire(&current).await.expect("owned catalog gate")
                    }
                    None => None,
                };
                set_phase(phase, CatalogStage::DownloadingOrigin);
                let started = std::time::Instant::now();
                let response = catalog_request(&current.client, source, conditional)
                    .send()
                    .await
                    .map_err(reqwest::Error::without_url)
                    .map_err(|error| {
                        let mut failure = Failure::transport(error);
                        failure.error = failure.error.context(LoadStage::Headers);
                        failure
                    })?;
                tracing::debug!(target: "x402_treazury::startup",
                    headers_ms = started.elapsed().as_millis() as u64,
                    "Catalog response headers received; reading body");
                crate::network::log_http(&response, "catalog");
                let status = response.status();
                if status == reqwest::StatusCode::NOT_MODIFIED {
                    if response
                        .headers()
                        .contains_key(reqwest::header::CONTENT_RANGE)
                    {
                        return Err(Failure::validation(
                            anyhow::Error::new(crate::payment::IncompleteResponse::Catalog(
                                status.as_u16(),
                            ))
                            .context(LoadStage::Body),
                        ));
                    }
                    let headers = response.headers().clone();
                    drop(response);
                    drop(_permit);
                    let expires = crate::http_cache::advertised_expiry(
                        cfg.catalog_cache_ttl_seconds,
                        std::time::Duration::ZERO,
                    );
                    return revalidate_cached_catalog(&headers, conditional, slot, expires)
                        .map_err(Failure::validation);
                }
                // An unfollowed redirect may still carry a valid legacy catalog body.
                if status.is_client_error() || status.is_server_error() {
                    let headers = response.headers().clone();
                    let error = response
                        .error_for_status()
                        .expect_err("non-success status")
                        .without_url();
                    return Err(Failure::status(
                        anyhow::Error::new(error).context(LoadStage::Headers),
                        status,
                        &headers,
                    ));
                }
                let (status, headers, bytes) = read_catalog_body(response, cfg.max_spec_bytes)
                    .await
                    .map_err(|error| {
                        let mut failure = if error.is::<crate::payment::IncompleteResponse>() {
                            Failure::validation(error)
                        } else {
                            Failure::body(error)
                        };
                        failure.error = failure.error.context(LoadStage::Body);
                        failure
                    })?;
                // Tor I/O is complete; local parsing/cache publication owns no slot.
                drop(_permit);
                let document = parse_remote_document(&bytes)?;
                let expires = crate::http_cache::advertised_expiry(
                    cfg.catalog_cache_ttl_seconds,
                    std::time::Duration::ZERO,
                );
                let entry = (status == reqwest::StatusCode::OK)
                    .then(|| {
                        crate::http_cache::Metadata::from_catalog_headers(
                            &headers,
                            std::time::Duration::ZERO,
                            None,
                            cfg.catalog_cache_ttl_seconds,
                        )
                        .map(|metadata| crate::http_cache::Entry {
                            hints: None,
                            metadata,
                            data: bytes,
                        })
                    })
                    .flatten();
                Ok(stage_catalog(
                    document,
                    slot.map(|slot| slot.replacement()),
                    entry,
                    expires,
                ))
            }
            .await;
            if let Err(ref failure) = outcome
                && failure.retry
                && number < max
                && failure.retry_after.is_some()
            {
                set_phase(phase, CatalogStage::RetryDelay);
            }
            outcome
        },
    )
    .await?;
    network.promote_http(&selected, &acquired.current);
    Ok(acquired.value)
}

fn catalog_request(
    http: &reqwest::Client,
    url: &str,
    conditional: Option<&crate::http_cache::Entry>,
) -> reqwest::RequestBuilder {
    let request = crate::http_cache::discovery_get(http, url);
    match conditional {
        Some(entry) => entry.metadata.conditional(request),
        None => request,
    }
}

async fn read_catalog_body(
    response: reqwest::Response,
    limit: usize,
) -> Result<(reqwest::StatusCode, reqwest::header::HeaderMap, Vec<u8>)> {
    let status = response.status();
    let headers = response.headers().clone();
    if status == reqwest::StatusCode::PARTIAL_CONTENT
        || headers.contains_key(reqwest::header::CONTENT_RANGE)
    {
        return Err(crate::payment::IncompleteResponse::Catalog(status.as_u16()).into());
    }
    let body_started = std::time::Instant::now();
    let bytes = crate::limits::read(response, limit, "static URL spec", "max_spec_bytes")
        .await
        .map_err(|error| crate::payment::ResponseFacts::provider(status).attach(error))?;
    tracing::debug!(target: "x402_treazury::startup",
        body_ms = body_started.elapsed().as_millis() as u64, bytes = bytes.len(),
        "Catalog response body complete");
    Ok((status, headers, bytes))
}

async fn read_cached_catalog(
    slot: Option<&crate::http_cache::Slot>,
) -> Option<(crate::http_cache::Entry, Value)> {
    let slot = slot?;
    let entry = slot.read().await?;
    match parse_document(&entry.data) {
        Ok(document) => Some((entry, document)),
        Err(_) => {
            tracing::debug!("Invalid HTTP cached catalog; fetching origin");
            slot.write(None).await;
            None
        }
    }
}

fn revalidate_cached_catalog(
    headers: &reqwest::header::HeaderMap,
    conditional: Option<&crate::http_cache::Entry>,
    slot: Option<&crate::http_cache::Slot>,
    expires: u64,
) -> Result<LoadedCatalog> {
    let Some(entry) = conditional else {
        return Err(anyhow::anyhow!("unsolicited catalog HTTP 304"))
            .context(diagnostics::Problem(
                "The catalog server returned HTTP 304 but there is no cached document to validate",
            ))
            .context(LoadStage::Headers);
    };
    if !entry.metadata.matches_validation(headers) {
        return Err(anyhow::anyhow!(
            "catalog HTTP 304 did not validate cached representation"
        ))
        .context(diagnostics::Problem(
            "The catalog server's HTTP 304 response does not match the cached document",
        ))
        .context(LoadStage::Headers);
    }
    // A 304 may refresh only a representation that still meets the catalog contract.
    let document = parse_document(&entry.data)?;
    let metadata = crate::http_cache::Metadata::from_catalog_headers(
        headers,
        std::time::Duration::ZERO,
        Some(&entry.metadata),
        slot.map_or(CacheLifetime::Seconds(0), |s| s.catalog_ttl),
    );
    tracing::debug!(
        cache_policy = crate::http_cache::Metadata::policy_label(headers, metadata.as_ref()),
        "Catalog revalidation response cache policy"
    );
    tracing::debug!(
        cache = "revalidated",
        http_status = 304,
        "Catalog HTTP representation revalidated; cache update awaits content acceptance"
    );
    Ok(stage_catalog(
        document,
        slot.cloned(),
        metadata.map(|metadata| crate::http_cache::Entry {
            hints: None,
            metadata,
            data: entry.data.clone(),
        }),
        expires,
    ))
}

/// The same content policy governs the first paid read and relay advancement.
pub(crate) fn parse_remote_document(
    bytes: &[u8],
) -> std::result::Result<Value, crate::network::acquisition::Failure> {
    use crate::network::acquisition::Failure;
    parse_document(bytes).map_err(|error| {
        if error.is::<expansion::ComplexityLimit>() {
            Failure::validation(error)
        } else {
            Failure::invalid_remote_content(error)
        }
    })
}

#[test]
fn duplicate_routing_keys_fail_before_operation_selection() {
    assert!(parse_document(br#"{"paths":{"/a":{},"/a":{}}}"#).is_err());
}

pub(crate) fn parse_document(bytes: &[u8]) -> Result<Value> {
    let started = std::time::Instant::now();
    let document: Value = match crate::strict_json::from_slice(bytes) {
        Ok(document) => document,
        Err(error) => {
            expansion::check_decode_depth(bytes)?;
            return Err(error).context(LoadStage::Parse);
        }
    };
    // Validate actual conversion before cache publication, preserving the original
    // document and accepting generic JSON used by the shared document loader.
    if document.get("paths").is_some() || document.get("operations").is_some() {
        operations_with_credits(&document, None, None)?;
    } else {
        expansion::shape(&document)?;
    }
    tracing::debug!(target: "x402_treazury::startup", parse_ms = started.elapsed().as_millis() as u64,
        bytes = bytes.len(), "Catalog JSON parse complete");
    Ok(document)
}

pub fn sanitize(node: &Value) -> Value {
    sanitize::sanitize(node)
}

pub fn operations(root: &Value, pricing_key: Option<&str>) -> Result<Vec<Value>> {
    operations_with_credits(root, pricing_key, None)
}

const OPENAPI_METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

/// Borrow the original inventory without projecting request schemas or applying
/// compatibility, POST preference or tool filters. The loaded catalog owns input
/// validation; this identity-only view must not repeat schema expansion.
pub(crate) fn operation_identities(root: &Value) -> Result<Vec<(&str, &str, &Value)>> {
    if let Some(paths) = root.get("paths") {
        let mut identities = Vec::new();
        for (path, item) in paths.as_object().context("paths must be an object")? {
            for (method, operation) in item.as_object().context("invalid path item")? {
                if OPENAPI_METHODS.contains(&method.as_str()) {
                    identities.push((method.as_str(), path.as_str(), operation));
                }
            }
        }
        Ok(identities)
    } else {
        root.get("operations")
            .and_then(Value::as_array)
            .context("expected OpenAPI paths or operations digest")?
            .iter()
            .map(|operation| {
                Ok((
                    operation["method"]
                        .as_str()
                        .context("operation method missing")?,
                    operation["path"]
                        .as_str()
                        .context("operation path missing")?,
                    operation,
                ))
            })
            .collect()
    }
}

pub(crate) fn operations_with_credits(
    root: &Value,
    pricing_key: Option<&str>,
    credit_key: Option<&str>,
) -> Result<Vec<Value>> {
    expansion::shape(root)?;
    let mut budget = expansion::Budget::default();
    if root.get("paths").is_none() {
        return digest_operations(root, credit_key, &mut budget);
    }
    let mut ops = Vec::new();
    for (path, item) in root["paths"]
        .as_object()
        .context("paths must be an object")?
    {
        for (method, op) in item.as_object().context("invalid path item")? {
            if !OPENAPI_METHODS.contains(&method.as_str()) {
                continue;
            }
            ops.push(openapi_operation(
                root,
                path,
                method,
                op,
                pricing_key,
                credit_key,
                &mut budget,
            )?);
        }
    }
    Ok(ops)
}

// Copy opaque digest metadata once, excluding schemas that are projected below.
fn digest_fields(
    source: &Value,
    excluded: &[&str],
    budget: &mut expansion::Budget,
) -> Result<Map<String, Value>> {
    budget.schema_node(source, 0)?;
    let mut output = Map::new();
    for (key, value) in source.as_object().context("digest object required")? {
        if excluded.contains(&key.as_str()) {
            continue;
        }
        budget.copying(value)?;
        output.insert(key.clone(), value.clone());
    }
    Ok(output)
}
fn digest_parameter(root: &Value, source: &Value, budget: &mut expansion::Budget) -> Result<Value> {
    let source = match contracts::reference(root, source, budget) {
        Ok(source) => source,
        Err(error) => {
            let Some(reason) = error.downcast_ref::<Unsupported>() else {
                return Err(error);
            };
            return parameter_issue(source, *reason, budget);
        }
    };
    if !source.is_object() {
        return Ok(json!({"issue":Unsupported::InputSchema}));
    }
    let mut parameter = digest_fields(source, &["schema", "issue"], budget)?;
    parameter.entry("in").or_insert(json!("query"));
    if parameter.get("in") == Some(&Value::Null) {
        parameter.insert("in".into(), json!("query"));
    }
    if parameter["in"] == "cookie" {
        parameter.insert("issue".into(), json!(Unsupported::CookieParameter));
    } else if let Some(source) = source.get("schema") {
        match contracts::schema(root, source, budget) {
            Ok(schema) => {
                parameter.insert("schema".into(), schema);
            }
            Err(error) => {
                let Some(reason) = error.downcast_ref::<Unsupported>() else {
                    return Err(error);
                };
                parameter.insert("issue".into(), json!(reason));
            }
        }
    }
    Ok(Value::Object(parameter))
}
fn digest_body(root: &Value, source: &Value, budget: &mut expansion::Budget) -> Result<Value> {
    if !source.is_object() {
        return Ok(json!({"issue":Unsupported::InputSchema}));
    }
    let mut body = digest_fields(source, &["schema", "issue"], budget)?;
    let media = source
        .get("media_type")
        .and_then(Value::as_str)
        .unwrap_or("application/json");
    if media::json_type(media).is_err() {
        body.insert("issue".into(), json!(Unsupported::RequestMedia));
    } else {
        match contracts::schema(root, source.get("schema").unwrap_or(&json!({})), budget) {
            Ok(schema) => {
                body.insert("schema".into(), schema);
                body.insert("media_type".into(), json!(media));
            }
            Err(error) => {
                let Some(reason) = error.downcast_ref::<Unsupported>() else {
                    return Err(error);
                };
                body.insert("issue".into(), json!(reason));
            }
        }
    }
    Ok(Value::Object(body))
}
fn digest_operations(
    root: &Value,
    credit_key: Option<&str>,
    budget: &mut expansion::Budget,
) -> Result<Vec<Value>> {
    let source = root
        .get("operations")
        .and_then(Value::as_array)
        .context("expected OpenAPI paths or operations digest")?;
    let mut operations = Vec::new();
    for source in source {
        if !source.is_object() {
            budget.copying(source)?;
            operations.push(source.clone());
            continue;
        };
        let mut operation = digest_fields(source, &["params", "body"], budget)?;
        if let Some(params) = source.get("params") {
            let value = if let Some(params) = params.as_array() {
                Value::Array(
                    params
                        .iter()
                        .map(|p| digest_parameter(root, p, budget))
                        .collect::<Result<_>>()?,
                )
            } else {
                budget.copying(params)?;
                params.clone()
            };
            operation.insert("params".into(), value);
        }
        if let Some(body) = source.get("body") {
            operation.insert(
                "body".into(),
                if body.is_null() {
                    Value::Null
                } else {
                    digest_body(root, body, budget)?
                },
            );
        }
        if let Some(value) = credit_key.and_then(|key| source.get(key)) {
            budget.copying(value)?;
            operation.insert("credit_pricing".into(), value.clone());
        }
        operations.push(Value::Object(operation));
    }
    Ok(operations)
}

fn openapi_operation(
    root: &Value,
    path: &str,
    method: &str,
    op: &Value,
    pricing_key: Option<&str>,
    credit_key: Option<&str>,
    budget: &mut expansion::Budget,
) -> Result<Value> {
    // Operation parameters override inherited parameters by (location, name),
    // not by name alone. Resolve references before comparing their identities.
    let mut params: Vec<Value> = Vec::new();
    let mut positions = std::collections::HashMap::new();
    for parameter_source in root["paths"][path]["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(op["parameters"].as_array().into_iter().flatten())
    {
        let Some(parameter) = openapi_parameter(root, parameter_source, budget)? else {
            continue;
        };
        let name = if parameter["in"] == "header" {
            Value::String(
                parameter["name"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase(),
            )
        } else {
            parameter["name"].clone()
        };
        // Keep the first position and last definition, including original wire
        // spelling. The transient index avoids rescanning all prior parameters.
        let position = positions
            .entry((parameter["in"].clone(), name))
            .or_insert(params.len());
        if *position < params.len() {
            params[*position] = parameter;
        } else {
            params.push(parameter);
        }
    }
    let body = op
        .get("requestBody")
        .filter(|value| !value.is_null())
        .map(|source| media::body(root, source, budget))
        .transpose()?;
    budget.generated_node(
        &[
            "path",
            "method",
            "summary",
            "description",
            "tags",
            "pricing",
            "credit_pricing",
            "params",
            "body",
        ],
        0,
    )?;
    budget.copying_text(path, 1)?;
    budget.copying_text(method, 1)?;
    let tags = op.get("tags").unwrap_or(&Value::Null);
    for value in [
        &op["summary"],
        &op["description"],
        tags,
        pricing_key
            .and_then(|key| op.get(key))
            .unwrap_or(&Value::Null),
        credit_key
            .and_then(|key| op.get(key))
            .unwrap_or(&Value::Null),
    ] {
        budget.copying_at(value, 1)?;
    }
    // Parameters and body have already been charged while projected; move them.
    budget.generated_node(&[], 1)?; // params array
    if body.is_none() {
        budget.copying_at(&Value::Null, 1)?;
    }
    let mut operation = json!({"path":path,"method":method,"summary":op["summary"],"description":op["description"],
        "tags":op.get("tags").unwrap_or(&json!([])),"pricing":pricing_key.and_then(|key|op.get(key)),"credit_pricing":credit_key.and_then(|key|op.get(key))});
    operation["params"] = Value::Array(params);
    operation["body"] = body.unwrap_or(Value::Null);
    Ok(operation)
}

fn parameter_issue(
    source: &Value,
    reason: Unsupported,
    budget: &mut expansion::Budget,
) -> Result<Value> {
    budget.generated_node(&["name", "in", "issue"], 0)?;
    budget.copying_at(&source["name"], 1)?;
    budget.copying_at(&source["in"], 1)?;
    let issue = serde_json::to_value(reason)?;
    budget.copying_at(&issue, 1)?;
    Ok(json!({"name":source["name"],"in":source["in"],"issue":issue}))
}

fn openapi_parameter(
    root: &Value,
    parameter_source: &Value,
    budget: &mut expansion::Budget,
) -> Result<Option<Value>> {
    let raw = match contracts::reference(root, parameter_source, budget) {
        Ok(raw) => raw,
        Err(error) => {
            let Some(reason) = error.downcast_ref::<Unsupported>() else {
                return Err(error);
            };
            return parameter_issue(parameter_source, *reason, budget).map(Some);
        }
    };
    if raw["in"] == "cookie" {
        return parameter_issue(raw, Unsupported::CookieParameter, budget).map(Some);
    }
    let p = raw;
    if !p["name"].is_string() {
        return Ok(None);
    }
    let ignored = p["in"] == "header"
        && p["name"].as_str().is_some_and(|name| {
            headers::ignored(&name.to_ascii_lowercase())
                || headers::payment(&name.to_ascii_lowercase())
        });
    let s = match if ignored {
        let schema = p.get("schema").unwrap_or(&Value::Null);
        budget.copying(schema).map(|_| schema.clone())
    } else {
        contracts::schema(
            root,
            p.get("schema").unwrap_or(&json!({"type":"string"})),
            budget,
        )
    } {
        Ok(schema) => schema,
        Err(error) => {
            let Some(reason) = error.downcast_ref::<Unsupported>() else {
                return Err(error);
            };
            return parameter_issue(p, *reason, budget).map(Some);
        }
    };
    let description = p
        .get("description")
        .filter(|v| !v.is_null())
        .unwrap_or(&s["description"]);
    let serialization = ["style", "explode", "content", "allowReserved"];
    let mut keys = vec!["name", "in", "required", "description", "schema"];
    keys.extend(
        serialization
            .iter()
            .copied()
            .filter(|key| p.get(*key).is_some()),
    );
    budget.generated_node(&keys, 0)?;
    budget.copying_at(description, 1)?;
    budget.copying_at(&Value::Bool(p["required"].as_bool().unwrap_or(false)), 1)?;
    budget.copying_at(&p["name"], 1)?;
    budget.copying_at(&p["in"], 1)?;
    // Copy only emitted parameter metadata; schema annotations move below.
    for key in serialization {
        if let Some(value) = p.get(key) {
            budget.copying_at(value, 1)?;
        }
    }
    let mut parameter = json!({"name": p["name"], "in": p["in"],
    "required": p["required"].as_bool().unwrap_or(false),
    "description": description,
    });
    parameter["schema"] = s;
    // Serialization belongs to the original parameter contract.
    {
        for key in serialization {
            if let Some(value) = p.get(key) {
                parameter[key] = value.clone();
            }
        }
    }
    if p["in"] == "header"
        && p["name"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("idempotency-key"))
    {
        // This managed header never becomes a caller argument. Keep its authored
        // constraints instead of the lossy tool-schema projection so automatic
        // generation and digest input use the same authoritative schema field.
        let original = headers::original_key_schema(root, parameter_source, budget)?;
        budget.copying(original)?;
        parameter["schema"] = original.clone();
    }
    Ok(Some(parameter))
}

/// Listener tags match the exact path and case-insensitive HTTP method. Tag values
/// are case-sensitive; exclusions win, and positive filters reject untagged tools.
/// Keep listener name selectors and wallet binding at the call site.
#[cfg(test)]
pub(crate) fn matches_operation_tags(
    operations: &[Value],
    tool: &ToolSpec,
    include: &[String],
    exclude: &[String],
) -> bool {
    matches_path_tags(operations, &tool.path, &tool.method, include, exclude)
}

pub(crate) fn matches_path_tags(
    operations: &[Value],
    path: &str,
    method: &str,
    include: &[String],
    exclude: &[String],
) -> bool {
    if include.is_empty() && exclude.is_empty() {
        return true;
    }
    let tags: BTreeSet<_> = operations
        .iter()
        .filter(|op| {
            op["path"] == path
                && op["method"]
                    .as_str()
                    .is_some_and(|verb| verb.eq_ignore_ascii_case(method))
        })
        .flat_map(|op| {
            op["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    (include.is_empty() || include.iter().any(|tag| tags.contains(tag.as_str())))
        && !exclude.iter().any(|tag| tags.contains(tag.as_str()))
}

/// Counts from the source before selection, including tags on excluded operations.
pub fn tag_counts(root: &Value) -> Result<BTreeMap<String, usize>> {
    let mut counts = BTreeMap::new();
    for op in operations(root, None)? {
        let tags: BTreeSet<_> = op["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if tags.is_empty() {
            *counts.entry("(untagged)".into()).or_default() += 1;
        }
        for tag in tags {
            *counts.entry(tag.to_owned()).or_default() += 1;
        }
    }
    Ok(counts)
}

pub fn build_tools(cfg: &Config, root: &Value, prefix: &str) -> Result<Vec<ToolSpec>> {
    build_catalog(cfg, root, prefix)?.complete()
}

/// Start optional pricing enrichment under the catalog's acquisition authority.
/// Cloned tools retain the source-generation owner; publication never waits here.
pub fn enrich_pricing(
    cfg: &Config,
    root: &std::sync::Arc<Value>,
    base: &str,
    tools: &mut [ToolSpec],
    gate: Option<std::sync::Arc<crate::network::DiscoveryCapacity>>,
) {
    crate::pricing::discovery::attach_static(cfg, root, base, tools, gate);
}

pub fn build_catalog(cfg: &Config, root: &Value, prefix: &str) -> Result<CatalogBuild> {
    let mut built = compile_catalog(cfg, root, prefix)?;
    built.render_descriptions();
    Ok(built)
}

/// Compare authored edits against the same compiled inventory before and after name filtering.
pub struct CatalogComparison {
    pub baseline: Result<CatalogBuild>,
    pub operations: Vec<Value>,
    pub catalog_key: Option<String>,
    pub override_issues: Vec<OverrideIssue>,
    effective_check: Result<()>,
    tools: Vec<ToolSpec>,
}

impl CatalogComparison {
    /// Match production error precedence and keep the unfiltered view independent.
    pub fn effective(&self) -> std::result::Result<&[ToolSpec], &anyhow::Error> {
        self.effective_check.as_ref()?;
        self.baseline.as_ref()?;
        Ok(&self.tools)
    }
}

pub fn compare_catalog(cfg: &Config, root: &Value, prefix: &str) -> Result<CatalogComparison> {
    let mut effective_check = validate_catalog_selectors(cfg);
    let pricing = embedded_pricing(cfg, root)?;
    let operations = project_operations(cfg, root, pricing.as_ref())?;
    let catalog_key = pricing
        .as_ref()
        .and_then(PricingConfig::catalog_key)
        .map(|key| {
            if root.get("paths").is_some() {
                key
            } else {
                "pricing"
            }
        })
        .map(str::to_owned);
    let mut tools = Vec::new();
    let mut override_issues = Vec::new();
    let baseline = validate_credit_pricing(cfg)
        .and_then(|()| build_catalog_inventory(cfg, root, prefix, &operations, pricing.as_ref()))
        .map(|(mut baseline, _)| {
            tools = baseline.tools.clone();
            override_issues = apply_tool_overrides(cfg, &mut tools);
            if effective_check.is_ok() {
                effective_check = select_catalog_tools(
                    cfg,
                    prefix,
                    &mut tools,
                    &baseline.issues,
                    &mut Vec::new(),
                )
                .and_then(|_| {
                    if baseline.issues.is_empty() {
                        Ok(())
                    } else {
                        Err(IncompleteCatalog(baseline.issues.clone()).into())
                    }
                });
                if effective_check.is_ok() {
                    contracts::render_descriptions(&mut tools);
                }
            }
            baseline.render_descriptions();
            baseline
        });
    if baseline.is_err() {
        override_issues = cfg.override_container_issues();
    }
    Ok(CatalogComparison {
        baseline,
        operations,
        catalog_key,
        override_issues,
        effective_check,
        tools,
    })
}

/// Compile tools so registrations can assign their final names before rendering.
pub(crate) fn compile_catalog(cfg: &Config, root: &Value, prefix: &str) -> Result<CatalogBuild> {
    let result = build_catalog_inner(cfg, root, prefix);
    match &result {
        Ok(built) => {
            diagnostics::report_omissions(&built.issues);
            report_discarded(
                cfg.discovery_source.as_deref(),
                prefix,
                &built.override_issues,
            );
        }
        // The structural guard already owns its unconditional rejection WARN.
        Err(error) if !error.is::<expansion::ComplexityLimit>() => {
            diagnostics::report_build_failure(error);
        }
        Err(_) => {}
    }
    result
}

/// The deployment owner reports final source outcomes after admission.
pub(crate) fn build_catalog_unreported(
    cfg: &Config,
    root: &Value,
    prefix: &str,
) -> Result<CatalogBuild> {
    let mut built = build_catalog_inner(cfg, root, prefix)?;
    built.render_descriptions();
    Ok(built)
}

fn build_catalog_inner(cfg: &Config, root: &Value, prefix: &str) -> Result<CatalogBuild> {
    validate_catalog_selectors(cfg)?;
    let pricing = embedded_pricing(cfg, root)?;
    validate_credit_pricing(cfg)?;
    let operations = project_operations(cfg, root, pricing.as_ref())?;
    let (mut built, credit_diagnostics) =
        build_catalog_inventory(cfg, root, prefix, &operations, pricing.as_ref())?;
    built.override_issues = apply_tool_overrides(cfg, &mut built.tools);
    built.legacy_bindings = select_catalog_tools(
        cfg,
        prefix,
        &mut built.tools,
        &built.issues,
        &mut built.selection_notices,
    )?;
    if let Some(credits) = &cfg.credit_pricing {
        credit_diagnostics.report(prefix, credits, &built.tools);
    }
    Ok(built)
}

fn validate_catalog_selectors(cfg: &Config) -> Result<()> {
    validate_tool_selection(cfg).map_err(|error| ToolConfigurationError {
        error,
        reason: "Provider tool-name selector syntax is invalid; review inclusions, exclusions and recommendations",
    }.into())
}

fn embedded_pricing(cfg: &Config, root: &Value) -> Result<Option<PricingConfig>> {
    Ok(match &cfg.pricing {
        Some(pricing) => {
            pricing.validate()?;
            pricing.catalog_key().map(|_| pricing.clone())
        }
        None if root.get("paths").is_none() => Some(PricingConfig::catalog("pricing")),
        _ => None,
    })
}

fn project_operations(
    cfg: &Config,
    root: &Value,
    pricing: Option<&PricingConfig>,
) -> Result<Vec<Value>> {
    operations_with_credits(
        root,
        pricing.and_then(PricingConfig::catalog_key),
        cfg.credit_pricing
            .as_ref()
            .map(|credits| credits.credit_cost_key.as_str()),
    )
}

fn validate_credit_pricing(cfg: &Config) -> Result<()> {
    if let Some(credits) = &cfg.credit_pricing {
        credits.validate().map_err(|error| ToolConfigurationError {
            error,
            reason: "Provider credit-pricing settings are invalid",
        })?;
    }
    Ok(())
}

fn build_catalog_inventory(
    cfg: &Config,
    root: &Value,
    prefix: &str,
    operations: &[Value],
    embedded_pricing: Option<&PricingConfig>,
) -> Result<(CatalogBuild, credit_pricing::Diagnostics)> {
    let OperationSelection {
        operations: selected,
        issues,
    } = selected_operations(cfg, operations, prefix)?;
    // A help document cannot disguise the absence of every selected API contract.
    if selected.is_empty() && (!issues.is_empty() || cfg.allow_empty_selection) {
        let selection_notices = if issues.is_empty() {
            vec![SelectionNotice {
                setting: "operation_filters",
                selector: "*".into(),
            }]
        } else {
            Vec::new()
        };
        return Ok((
            CatalogBuild {
                legacy_bindings: Vec::new(),
                tools: Vec::new(),
                issues,
                selection_notices,
                override_issues: Vec::new(),
            },
            credit_pricing::Diagnostics::default(),
        ));
    }
    let mut credit_diagnostics = credit_pricing::Diagnostics::default();
    let mut tools = selected
        .into_iter()
        .map(|(op, name, input)| {
            let price = embedded_pricing.map_or_else(NormalizedPrice::unknown, |pricing| {
                NormalizedPrice::parse(pricing, &op["pricing"])
            });
            operation_tool(cfg, root, op, name, input, price, &mut credit_diagnostics)
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(url) = &cfg.help_url {
        tools.push(ToolSpec {
            advertised_pricing: Default::default(),
            catalog_hints: None,
            response_mapping: None,
            image_limits: cfg.image_limits.clone(),
            name: format!("{prefix}_help"),
            legacy_name: None,
            description: String::new(),
            description_rendering: Some(DescriptionRendering::help(
                cfg,
                "Read the provider's guide to API usage, pricing, and workflows.".into(),
            )),
            method: "GET".into(),
            path: url.clone(),
            request_url: None,
            input_schema: json!({"type":"object","properties":{}}),
            param_routes: BTreeMap::new(),
            header_params: BTreeMap::new(),
            has_body: false,
            help_url: Some(url.clone()),
            wire_names: BTreeMap::new(),
            whole_body: None,
            body_closed: false,
            json_media_type: None,
        });
    }
    if let Some(allowed) = cfg.additional_properties {
        for tool in &mut tools {
            let accepts_extra =
                tool.whole_body.is_none() && !tool.body_closed && tool.help_url.is_none();
            tool.input_schema["additionalProperties"] = json!(allowed && accepts_extra);
        }
    }
    Ok((
        CatalogBuild {
            legacy_bindings: Vec::new(),
            tools,
            issues,
            selection_notices: Vec::new(),
            override_issues: Vec::new(),
        },
        credit_diagnostics,
    ))
}

fn apply_tool_overrides(cfg: &Config, tools: &mut [ToolSpec]) -> Vec<OverrideIssue> {
    let mut issues = cfg.override_container_issues();
    for tool in tools {
        overrides::apply(&cfg.overrides, tool, &mut issues);
    }
    issues
}

fn select_catalog_tools(
    cfg: &Config,
    prefix: &str,
    tools: &mut Vec<ToolSpec>,
    issues: &[OperationIssue],
    notices: &mut Vec<SelectionNotice>,
) -> Result<Vec<LegacyBinding>> {
    if tools.is_empty()
        && (issues.is_empty() || cfg.include_tools.is_empty() && !cfg.use_recommended_tools)
    {
        return Ok(Vec::new());
    }
    filter_tool_names(cfg, tools, prefix, !issues.is_empty(), notices).map_err(|error| ToolConfigurationError {
        error: if issues.is_empty() {error} else {error.context(IncompleteCatalog(issues.to_vec()))},
        reason: if issues.is_empty() {"Provider tool-name filters are invalid or match no tools; check include_tools, exclude_tools and recommendation settings"} else {"Provider tool-name selector matches no compatible tools; inspect omitted operations and operation selections"},
    }.into())
}

fn filter_tool_names(
    cfg: &Config,
    tools: &mut Vec<ToolSpec>,
    prefix: &str,
    partial: bool,
    notices: &mut Vec<SelectionNotice>,
) -> Result<Vec<LegacyBinding>> {
    // Every selector sees the same compatible named inventory, including help.
    let prefix = crate::catalog::diagnostics::tool_pattern_label(prefix);
    let mut compile = |selectors: &[String],
                       advisory: bool,
                       exclusion: bool,
                       setting: &'static str|
     -> Result<Vec<regex::Regex>> {
        selectors.iter().enumerate().map(|(index, selector)| {
            let pattern = crate::deployment::pattern(selector)?;
            if !tools.iter().any(|tool| tool.matches_selector(&pattern, exclusion)) {
                let wildcard = selector.contains(['*', '?']);
                let selector = crate::deployment::selector_label(selector, setting, index);
                if exclusion {
                    tracing::info!(source=cfg.discovery_source.as_deref(), prefix, selector, setting="exclude_tools",
                        "Provider exclusion selector matches no compatible tools; exclusion has no current effect");
                } else if advisory {
                    tracing::info!(source=cfg.discovery_source.as_deref(), prefix, selector, setting, advisory,
                        "Unused provider recommendation matches no compatible tools; recommendation has no current effect");
                } else if cfg.allow_empty_selection {
                    notices.push(SelectionNotice {setting, selector});
                } else if wildcard {
                    tracing::warn!(source=cfg.discovery_source.as_deref(), prefix, selector, setting, "Provider tool selector matches nothing");
                } else {
                    if partial {bail!("provider tool selector {selector} matches no compatible tools; inspect omitted operations and operation selections");}
                    bail!("unknown provider tool selector {selector}; check path, operation and tag filters");
                }
            }
            Ok(pattern)
        }).collect()
    };
    let include = compile(&cfg.include_tools, false, false, "include_tools")?;
    let exclude = compile(&cfg.exclude_tools, false, true, "exclude_tools")?;
    let recommended = compile(
        &cfg.recommended_tools,
        !cfg.use_recommended_tools,
        false,
        "recommended_tools",
    )?;
    if cfg.use_recommended_tools && !cfg.allow_empty_selection {
        ensure!(
            tools
                .iter()
                .any(|tool| recommended.iter().any(|p| p.is_match(&tool.name))),
            "no tools matched recommended_tools; supply recommendations or disable use_recommended_tools"
        );
    }
    let selected = |name: &str, legacy: Option<&str>| {
        selected_tool_name(
            name,
            legacy,
            &include,
            &exclude,
            cfg.use_recommended_tools.then_some(recommended.as_slice()),
        )
    };
    let legacy_bindings = original_bindings(tools, selected);
    tools.retain(|tool| selected(&tool.name, tool.legacy_name.as_deref()));
    ensure!(
        !tools.is_empty() || cfg.allow_empty_selection,
        "no tools matched provider tool-name filters"
    );
    if tools.is_empty() && notices.is_empty() {
        notices.push(SelectionNotice {
            setting: "tool_filters",
            selector: "*".into(),
        });
    }
    Ok(legacy_bindings)
}

pub(crate) fn matches_name(pattern: &Regex, name: &str, legacy: Option<&str>) -> bool {
    pattern.is_match(name) || legacy.is_some_and(|old| pattern.is_match(old))
}

// Keep only the identity needed to check for listener conflicts. A source
// filter can remove a renamed tool before the listener sees its old name.
#[derive(Clone, Debug)]
pub(crate) struct LegacyBinding {
    pub name: String,
    pub method: String,
    pub path: String,
}

fn original_bindings(
    tools: &[ToolSpec],
    selected: impl Fn(&str, Option<&str>) -> bool,
) -> Vec<LegacyBinding> {
    tools
        .iter()
        .filter_map(|tool| {
            let name = tool.legacy_name.as_ref()?;
            selected(name, None).then(|| LegacyBinding {
                name: name.clone(),
                method: tool.method.clone(),
                path: tool.path.clone(),
            })
        })
        .collect()
}

fn selected_tool_name(
    name: &str,
    legacy: Option<&str>,
    include: &[Regex],
    exclude: &[Regex],
    recommended: Option<&[Regex]>,
) -> bool {
    (include.is_empty() || include.iter().any(|p| p.is_match(name)))
        && !exclude.iter().any(|p| matches_name(p, name, legacy))
        && recommended.is_none_or(|patterns| patterns.iter().any(|p| p.is_match(name)))
}

/// Validate selector syntax without predicting a provider's current inventory.
pub(crate) fn validate_tool_selection(cfg: &Config) -> Result<()> {
    for name in cfg
        .include_tools
        .iter()
        .chain(&cfg.exclude_tools)
        .chain(&cfg.recommended_tools)
    {
        crate::deployment::pattern(name)?;
    }
    Ok(())
}

/// Names after operation selection and collision naming, before tool-name filters.
/// Uses the same compatible inventory; no pricing/tool-description generation.
pub(crate) fn tool_names_before_filtering(
    cfg: &Config,
    root: &Value,
    prefix: &str,
) -> Result<Vec<OperationName>> {
    let pricing = embedded_pricing(cfg, root)?;
    let operations = project_operations(cfg, root, pricing.as_ref())?;
    let OperationSelection {
        operations: selected,
        issues,
    } = selected_operations(cfg, &operations, prefix)?;
    if !issues.is_empty() {
        return Err(IncompleteCatalog(issues).into());
    }
    let mut names: Vec<_> = selected.into_iter().map(|(_, name, _)| name).collect();
    if cfg.help_url.is_some() {
        names.push(OperationName {
            name: format!("{prefix}_help"),
            legacy: None,
        });
    }
    Ok(names)
}

#[derive(Debug)]
pub(crate) struct OperationName {
    pub name: String,
    pub legacy: Option<String>,
}

// Collision naming depends on the entire sorted inventory.
struct OperationSelection<'a> {
    operations: Vec<SelectedOperation<'a>>,
    issues: Vec<OperationIssue>,
}

fn selected_operations<'a>(
    cfg: &Config,
    operations: &'a [Value],
    prefix: &str,
) -> Result<OperationSelection<'a>> {
    for op in operations {
        ensure!(
            op["path"].is_string() && op["method"].is_string(),
            "invalid operation"
        );
    }
    let mut ops: Vec<_> = operations.iter().collect();
    ops.sort_by_key(|&o| (o["path"].as_str().unwrap(), o["method"].as_str().unwrap()));
    let mut selected = Vec::new();
    let had_operations = !ops.is_empty();
    for op in ops {
        if let Some(base) = selected_operation_base(cfg, op, prefix) {
            selected.push((op, base));
        }
    }
    if selected.is_empty() && !cfg.allow_empty_selection {
        let error = anyhow::anyhow!("no operations matched");
        return Err(if had_operations {
            ToolConfigurationError {
                error,
                reason: "Provider path, method or tag filters select no API operations",
            }
            .into()
        } else {
            error
        });
    }
    let mut issues = Vec::new();
    let mut compatible = Vec::new();
    for (op, base) in selected {
        match input::prepare(op) {
            Ok(input) => compatible.push((op, base, input)),
            Err(error) => {
                let Some(reason) = error.downcast_ref::<Unsupported>() else {
                    return Err(error);
                };
                issues.push(OperationIssue {
                    method: op["method"].as_str().unwrap().to_ascii_uppercase(),
                    path: op["path"].as_str().unwrap().into(),
                    reason: *reason,
                });
            }
        }
    }
    let mut selected = compatible;
    // Exact wire paths define twins; later name filters cannot resurrect GET.
    if cfg.prefer_post {
        let post_paths: BTreeSet<_> = selected
            .iter()
            .filter(|(op, _, _)| op["method"].as_str().unwrap().eq_ignore_ascii_case("POST"))
            .map(|(op, _, _)| op["path"].as_str().unwrap().to_owned())
            .collect();
        selected.retain(|(op, _, _)| {
            !op["method"].as_str().unwrap().eq_ignore_ascii_case("GET")
                || !post_paths.contains(op["path"].as_str().unwrap())
        });
        // Intentionally suppressed GET twins are outside the selected inventory,
        // including its omissions; unsupported POSTs never enter post_paths.
        issues.retain(|issue| {
            !issue.method.eq_ignore_ascii_case("GET") || !post_paths.contains(&issue.path)
        });
    }
    let help = cfg.help_url.as_ref().map(|_| format!("{prefix}_help"));
    Ok(OperationSelection {
        operations: name_selected_operations(selected, help)?,
        issues,
    })
}

// Filters precede collision counting and retain the most specific include anchor.
fn selected_operation_base(cfg: &Config, op: &Value, prefix: &str) -> Option<OperationName> {
    let path = op["path"].as_str().unwrap();
    let operation = format!(
        "{} {path}",
        op["method"].as_str().unwrap().to_ascii_uppercase()
    );
    if cfg.exclude_operations.contains(&operation)
        || (!cfg.include_operations.is_empty() && !cfg.include_operations.contains(&operation))
    {
        return None;
    }
    if anchor(path, &cfg.exclude).is_some() {
        return None;
    }
    let anchored = anchor(path, &cfg.include);
    if !cfg.include.is_empty() && anchored.is_none() {
        return None;
    }
    let tags: BTreeSet<_> = op["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if cfg.exclude_tags.iter().any(|t| tags.contains(t.as_str())) {
        return None;
    }
    if !cfg.tags.is_empty() && !cfg.tags.iter().any(|t| tags.contains(t.as_str())) {
        return None;
    }
    let relative = path.strip_prefix(anchored.unwrap_or("")).unwrap_or(path);
    let base = |suffix: String| {
        format!(
            "{prefix}_{}",
            if suffix.is_empty() { "root" } else { &suffix }
        )
    };
    let name = base(path_suffix(relative));
    let original = base(slug(relative));
    Some(OperationName {
        legacy: (name != original).then_some(original),
        name,
    })
}

type SelectedOperation<'a> = (&'a Value, OperationName, input::OperationInput);

fn method_names<'a>(
    selected: &'a [SelectedOperation<'_>],
    base: impl Fn(&'a OperationName) -> &'a str,
) -> Vec<String> {
    let mut counts = BTreeMap::new();
    for (_, names, _) in selected {
        *counts.entry(base(names)).or_insert(0usize) += 1;
    }
    let mut result = Vec::with_capacity(selected.len());
    for (op, names, _) in selected {
        let base = base(names);
        let stem = if counts[base] > 1 {
            format!("{base}_{}", op["method"].as_str().unwrap().to_lowercase())
        } else {
            base.to_owned()
        };
        result.push(stem);
    }
    result
}

fn number_duplicates(stems: &[String]) -> Vec<String> {
    let mut seen = BTreeMap::new();
    stems
        .iter()
        .map(|stem| {
            let count = seen.entry(stem).or_insert(0usize);
            *count += 1;
            if *count == 1 {
                stem.clone()
            } else {
                format!("{stem}_{count}")
            }
        })
        .collect()
}

fn name_selected_operations(
    mut selected: Vec<SelectedOperation<'_>>,
    help: Option<String>,
) -> Result<Vec<SelectedOperation<'_>>> {
    // Reserve complete names before shortening so a method or numeric suffix
    // cannot displace an existing selector, even if its owner sorts later.
    let stems = method_names(&selected, |n| n.legacy.as_deref().unwrap_or(&n.name));
    let original = number_duplicates(&stems);
    let mut reserved: BTreeSet<_> = help.into_iter().collect();
    for name in &original {
        ensure!(
            reserved.insert(name.clone()),
            "duplicate generated tool names"
        );
    }
    let shortened = if selected.iter().any(|(_, n, _)| n.legacy.is_some()) {
        let compact = method_names(&selected, |n| &n.name);
        let mut candidates = number_duplicates(&compact);
        // An unchanged stem keeps its number even when a newly shortened
        // path sorts ahead of it.
        for (i, name) in candidates.iter_mut().enumerate() {
            if compact[i] == stems[i] || !reserved.insert(name.clone()) {
                name.clone_from(&original[i]);
            }
        }
        candidates
    } else {
        Vec::new()
    };
    let mut candidates = shortened.into_iter();
    for ((_, names, _), old) in selected.iter_mut().zip(original) {
        if let Some(new) = candidates.next().filter(|new| new != &old) {
            names.name = new;
            names.legacy = Some(old);
        } else {
            names.name = old;
            names.legacy = None;
        }
    }
    Ok(selected)
}

fn operation_tool(
    cfg: &Config,
    root: &Value,
    op: &Value,
    names: OperationName,
    input: input::OperationInput,
    normalized: NormalizedPrice,
    credit_diagnostics: &mut credit_pricing::Diagnostics,
) -> Result<ToolSpec> {
    let method = op["method"].as_str().unwrap();
    let credit_estimate = cfg.credit_pricing.as_ref().and_then(|credits| {
        match credits.describe(&op["credit_pricing"], &op["pricing"]) {
            Ok(estimate) => Some(estimate),
            Err(reason) => {
                credit_diagnostics.record(&names.name, reason);
                None
            }
        }
    });
    let (credit_estimate, covered_credit_tariff) =
        credit_estimate.map_or((None, false), |(text, covered)| (Some(text), covered));
    let description_rendering = DescriptionRendering::operation(
        cfg,
        op,
        credit_estimate,
        &normalized,
        covered_credit_tariff,
    );
    let advertised_pricing = crate::pricing::advertised::AdvertisedPricing::new(
        normalized,
        (cfg.spec.starts_with("http://") || cfg.spec.starts_with("https://"))
            .then(std::time::Instant::now),
    );
    Ok(ToolSpec {
        advertised_pricing,
        catalog_hints: None,
        response_mapping: cfg
            .response_mappings
            .get(&format!(
                "{} {}",
                method.to_uppercase(),
                op["path"].as_str().unwrap()
            ))
            .cloned(),
        image_limits: cfg.image_limits.clone(),
        name: names.name,
        legacy_name: names.legacy,
        description: String::new(),
        description_rendering: Some(description_rendering),
        method: method.to_uppercase(),
        path: op["path"].as_str().unwrap().into(),
        request_url: operation_request_url(cfg, root, op)?,
        input_schema: input.schema,
        param_routes: input.routes,
        header_params: input.header_params,
        has_body: input.has_body,
        help_url: None,
        wire_names: input.wire_names,
        whole_body: input.whole_body,
        body_closed: input.body_closed,
        json_media_type: input.json_media_type,
    })
}

fn operation_request_url(cfg: &Config, root: &Value, op: &Value) -> Result<Option<String>> {
    let Some(key) = &cfg.operation_url_extension else {
        return Ok(None);
    };
    let source = if root.get("paths").is_some() {
        &root["paths"][op["path"].as_str().unwrap()][op["method"].as_str().unwrap()]
    } else {
        op
    };
    let Some(value) = source.get(key) else {
        return Ok(None);
    };
    let template = value
        .as_str()
        .context("operation URL extension must contain a URL string")?;
    let url = crate::network::public_url(template)?;
    ensure!(
        !url.host_str().unwrap_or_default().contains(['{', '}']),
        "operation URL authority must not contain parameters"
    );
    Ok(Some(template.into()))
}

#[cfg(test)]
mod operation_url_tests;
#[cfg(test)]
mod selection_tests;

#[cfg(test)]
#[path = "catalog/advertised_tests.rs"]
mod advertised_tests;

#[cfg(test)]
#[path = "catalog/description_tests.rs"]
mod description_tests;

#[cfg(test)]
#[path = "catalog/conversion_tests.rs"]
mod conversion_tests;

#[cfg(test)]
#[path = "catalog/input_tests.rs"]
mod input_tests;

#[cfg(test)]
#[path = "catalog/recommendation_tests.rs"]
mod recommendation_tests;
