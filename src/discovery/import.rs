use crate::{
    catalog::{self, Config, ToolSpec},
    network::{self, IsolationId},
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Lifetime {
    Process,
    Persistent,
}
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Selection {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub include_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_tools: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "CandidateWire")]
pub(crate) struct Candidate {
    pub name: String,
    pub lifetime: Lifetime,
    #[serde(flatten)]
    pub(super) source: CandidateSource,
}

#[derive(Clone, Serialize)]
#[serde(untagged)]
pub(super) enum CandidateSource {
    Remote {
        spec_url: String,
        #[serde(skip_serializing_if = "Selection::is_empty")]
        selection: Selection,
    },
    Bundled {
        provider: Box<super::curated::AcceptedProvider>,
    },
    Removed {
        #[serde(skip_serializing_if = "String::is_empty")]
        spec_url: String,
        #[serde(skip_serializing_if = "Selection::is_empty")]
        selection: Selection,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum LegacyVisibility {
    Server,
}

// The version-one registry stores the removal flag alongside the candidate.
// Legacy `main` fields (`base_url`, `visibility`, `targets`, and matching
// bundled `spec_url`) are tolerated on read for automatic upgrade and omitted
// on save; future retirement is tracked in docs/plans/deferred/release_followups.md.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CandidateWire {
    name: String,
    lifetime: Lifetime,
    #[serde(default)]
    spec_url: String,
    #[serde(default, rename = "base_url")]
    _base_url: Option<()>,
    provider: Option<Box<super::curated::AcceptedProvider>>,
    #[serde(default)]
    selection: Selection,
    #[serde(default, rename = "visibility")]
    _visibility: Option<LegacyVisibility>,
    #[serde(default)]
    targets: Vec<String>,
}

impl TryFrom<CandidateWire> for Candidate {
    type Error = &'static str;
    fn try_from(wire: CandidateWire) -> Result<Self, Self::Error> {
        wire.decode(false)
    }
}

impl CandidateWire {
    pub(super) fn decode(self, removed: bool) -> Result<Candidate, &'static str> {
        let Self {
            name,
            lifetime,
            spec_url,
            _base_url: _,
            provider,
            selection,
            _visibility: _,
            targets,
        } = self;
        if !targets.is_empty() {
            return Err("invalid saved source fields");
        }
        let source = match (removed, provider) {
            (true, None) => CandidateSource::Removed {
                spec_url,
                selection,
            },
            (false, Some(provider))
                if selection.is_empty()
                    && (spec_url.is_empty() || spec_url == provider.settings.spec) =>
            {
                CandidateSource::Bundled { provider }
            }
            (false, None) if !spec_url.is_empty() => CandidateSource::Remote {
                spec_url,
                selection,
            },
            _ => return Err("invalid saved source fields"),
        };
        Ok(Candidate {
            name,
            lifetime,
            source,
        })
    }
}
impl Selection {
    pub(super) fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}
#[derive(Clone, Debug)]
pub struct Built {
    pub tools: Vec<ToolSpec>,
    pub base: String,
    pub instructions: Option<String>,
    pub issues: Vec<catalog::OperationIssue>,
    tool_tags: BTreeMap<String, BTreeSet<String>>,
}
fn rejected(reason: &'static str) -> anyhow::Error {
    tracing::warn!(reason, "source import validation rejected");
    anyhow::anyhow!(reason)
}

fn require(condition: bool, reason: &'static str) -> Result<()> {
    if !condition {
        return Err(rejected(reason));
    }
    Ok(())
}

pub fn endpoint(url: &str) -> Result<reqwest::Url> {
    network::public_url(url).inspect_err(|_| {
        tracing::warn!(
            reason = "public_destination_rejected",
            "source import destination rejected"
        );
    })
}
pub(super) fn read_timeout(
    provider: Option<&super::curated::AcceptedProvider>,
) -> Option<Duration> {
    provider.and_then(|p| p.settings.read_timeout_seconds.map(Duration::from_secs_f64))
}
pub(super) fn max_spec_bytes(provider: Option<&super::curated::AcceptedProvider>) -> usize {
    provider.map_or(crate::limits::SPEC_BYTES, |p| p.settings.max_spec_bytes)
}
/// An authored help URL grants its own documentation destination, not API routes.
pub(super) fn help_origins(
    provider: Option<&super::curated::AcceptedProvider>,
) -> Result<Vec<String>> {
    provider
        .and_then(|p| p.settings.help_url.as_deref())
        .map(|url| endpoint(url).map(|url| vec![url.origin().ascii_serialization()]))
        .unwrap_or_else(|| Ok(Vec::new()))
}
pub(super) fn options(
    url: &str,
    provider: Option<&super::curated::AcceptedProvider>,
) -> Result<crate::discovery_relay::document::Options> {
    endpoint(url)?;
    let mut options = crate::discovery_relay::document::Options::new(
        url,
        IsolationId::discovery(url)?,
        max_spec_bytes(provider),
        "max_spec_bytes",
    );
    options.transport = provider.map(|p| p.settings.transport()).unwrap_or_default();
    options.timeout = read_timeout(provider);
    Ok(options)
}
pub(super) async fn fetch_with(
    url: &str,
    provider: Option<&super::curated::AcceptedProvider>,
    client: &crate::payment::PaidClient,
) -> Result<crate::discovery_relay::document::Document> {
    crate::discovery_relay::document::read(client, &options(url, provider)?).await
}
#[cfg(test)]
pub async fn fixture_fetch(
    url: &str,
    max_spec_bytes: usize,
    timeout: Option<Duration>,
) -> Result<crate::discovery_relay::document::Document> {
    let mut options = crate::discovery_relay::document::Options::new(
        url,
        IsolationId::discovery("https://api.example.com")?,
        max_spec_bytes,
        "max_spec_bytes",
    );
    options.public_only = false;
    options.transport = crate::network::HttpPolicy::COMPATIBLE;
    options.timeout = timeout;
    crate::discovery_relay::document::read(&crate::payment::PaidClient::unsigned(), &options).await
}

fn matches(tool: &ToolSpec, include: &[String], exclude: &[String]) -> Result<bool> {
    let any = |patterns: &[String], exclusion: bool| -> Result<bool> {
        for p in patterns {
            let pattern = crate::deployment::pattern(p)?;
            if tool.matches_selector(&pattern, exclusion) {
                return Ok(true);
            }
        }
        Ok(false)
    };
    Ok((include.is_empty() || any(include, false)?) && !any(exclude, true)?)
}
/// Readable default; collision suffixes are allocated under the registration lock.
pub(super) fn default_source_name(spec_url: &str) -> String {
    let url = reqwest::Url::parse(spec_url).expect("validated specification URL");
    url.host_str()
        .unwrap_or("api")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(64)
        .collect()
}

/// Source names are used verbatim; reserve the source/operation delimiter.
pub(super) fn validate_source_name(name: &str) -> Result<()> {
    require(
        !name.contains("__"),
        "source_name_contains_reserved_double_underscore",
    )?;
    crate::limits::check(
        name.len(),
        64,
        "invalid source name",
        "hardcoded_source_name_bytes",
    )?;
    require(
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "invalid source name",
    )?;
    Ok(())
}

pub(super) fn tool_prefix(name: &str) -> Result<String> {
    validate_source_name(name)?;
    Ok(format!("dyn_{name}__"))
}

#[cfg(test)]
pub(super) type BuildObserver = Box<dyn Fn(&Candidate) + Send + Sync>;
#[cfg(test)]
pub(super) static BUILD_OBSERVER: std::sync::OnceLock<BuildObserver> = std::sync::OnceLock::new();

pub fn build(c: &Candidate, bytes: &[u8]) -> Result<Built> {
    #[cfg(test)]
    if let Some(observe) = BUILD_OBSERVER.get() {
        observe(c);
    }

    let spec_limit = max_spec_bytes(c.provider());
    if bytes.len() > spec_limit {
        return Err(
            crate::limits::exceeded("imported spec", "max_spec_bytes", spec_limit)
                .context("spec_too_large"),
        );
    }
    validate_source_name(&c.name)?;
    let spec = c.remote_spec().map(endpoint).transpose()?;
    let root = parse_document(c, bytes)?;
    let paths = root["paths"]
        .as_object()
        .context("OpenAPI paths required")?;
    crate::limits::check(
        paths.len(),
        10000,
        "operation_count_limit",
        "hardcoded_path_count",
    )?;
    let (base, base_url) = resolve_base(c, spec.as_ref(), &root)?;
    validate_paths(paths)?;
    let (catalog, instructions) = selected_tools(c, &root)?;
    let tools = catalog.tools;
    let issues = catalog.issues;
    validate_tools(&tools, &base, &base_url, &help_origins(c.provider())?).map_err(|error| {
        if issues.is_empty() {
            error
        } else {
            error.context(catalog::IncompleteCatalog(issues.clone()))
        }
    })?;
    // Only the operation keys recognized by the catalog inventory contribute tags.
    // Import rejects path references; schemas/annotations need no second traversal.
    let tool_tags = tools
        .iter()
        .map(|tool| {
            let method = tool.method.to_ascii_lowercase();
            let tags = if ["get", "post", "put", "patch", "delete"].contains(&method.as_str()) {
                paths
                    .get(&tool.path)
                    .and_then(|item| item.get(&method))
                    .and_then(|op| op.get("tags"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            } else {
                BTreeSet::new()
            };
            (tool.name.clone(), tags)
        })
        .collect();
    Ok(Built {
        tools,
        base,
        instructions,
        issues,
        tool_tags,
    })
}

/// Project current listener filters over an immutable, fully validated import.
pub(super) fn visible_tools<'a>(
    built: &'a Built,
    listener: &crate::deployment::ListenerConfig,
) -> Result<Vec<&'a ToolSpec>> {
    let unfiltered_tags = listener.tags.is_empty() && listener.exclude_tags.is_empty();
    built
        .tools
        .iter()
        .filter_map(|tool| {
            let tags_match = unfiltered_tags
                || built.tool_tags.get(&tool.name).is_some_and(|tags| {
                    (listener.tags.is_empty() || listener.tags.iter().any(|tag| tags.contains(tag)))
                        && !listener.exclude_tags.iter().any(|tag| tags.contains(tag))
                });
            if !tags_match {
                return None;
            }
            match matches(tool, &listener.include_tools, &listener.exclude_tools) {
                Ok(true) => Some(Ok(tool)),
                Ok(false) => None,
                Err(error) => Some(Err(error)),
            }
        })
        .collect()
}

// Existing component tests exercise full validation followed by projection.
#[cfg(test)]
pub(super) fn build_visible(
    candidate: &Candidate,
    bytes: &[u8],
    listener: &crate::deployment::ListenerConfig,
) -> Result<Built> {
    let mut built = build(candidate, bytes)?;
    built.tools = visible_tools(&built, listener)?
        .into_iter()
        .cloned()
        .collect();
    Ok(built)
}

// Inspect reference expansion before deriving any catalog from untrusted JSON.
fn parse_document(c: &Candidate, bytes: &[u8]) -> Result<Value> {
    let root: Value =
        crate::strict_json::value(bytes).map_err(|_| rejected("invalid OpenAPI JSON"))?;
    if let Err(error) = catalog::expansion::import(&root) {
        // Structural budget rejection already warns at the shared guard. This
        // terminal reference-policy rejection has no remaining fallback either.
        // Never include submitted reference text, schemas or URLs.
        if !error.is::<catalog::expansion::ComplexityLimit>()
            && let Some(problem) = error.downcast_ref::<catalog::diagnostics::Problem>()
        {
            tracing::warn!(
                source = %c.name,
                provider_id = c.provider().map(|p| catalog::diagnostics::tool_label(&p.id)),
                reason = problem.0,
                "Source import rejected because a schema reference violates its local reference contract"
            );
        }
        return Err(error);
    }
    require(
        root["openapi"]
            .as_str()
            .is_some_and(|v| v.starts_with("3.")),
        "OpenAPI 3 JSON required",
    )?;
    Ok(root)
}

fn resolve_base(
    c: &Candidate,
    spec: Option<&reqwest::Url>,
    root: &Value,
) -> Result<(String, reqwest::Url)> {
    let configured = c.provider().and_then(|p| p.settings.base_url.as_ref());
    let base = if let Some(base) = configured {
        base.clone()
    } else {
        let server = root["servers"][0]["url"]
            .as_str()
            .context("base_url or OpenAPI server required")?;
        spec.map(|spec| spec.join(server))
            .unwrap_or_else(|| reqwest::Url::parse(server))
            .context("invalid OpenAPI server URL")?
            .to_string()
    };
    let base_url = endpoint(&base)?;
    require(
        base_url.query().is_none(),
        "base_url must not contain query parameters",
    )?;
    Ok((base, base_url))
}

fn validate_paths(paths: &serde_json::Map<String, Value>) -> Result<()> {
    // Do not silently ignore per-operation server changes supported differently by providers.
    let mut operation_count = 0;
    for item in paths.values() {
        require(item.get("$ref").is_none(), "path references unsupported")?;
        require(
            item.get("servers").is_none(),
            "per-path servers unsupported",
        )?;
        if let Some(obj) = item.as_object() {
            for (method, op) in obj {
                if [
                    "get", "post", "put", "delete", "patch", "head", "options", "trace",
                ]
                .contains(&method.as_str())
                {
                    operation_count += 1;
                    crate::limits::check(
                        operation_count,
                        10000,
                        "operation_count_limit",
                        "hardcoded_operation_count",
                    )?;
                    require(
                        op.get("servers").is_none(),
                        "per-operation servers unsupported",
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RegistrationKey<'a> {
    Provider(&'a str),
    Specification(&'a str),
}

impl Candidate {
    pub(super) fn provider(&self) -> Option<&super::curated::AcceptedProvider> {
        match &self.source {
            CandidateSource::Bundled { provider } => Some(provider),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(super) fn provider_mut(&mut self) -> &mut super::curated::AcceptedProvider {
        let CandidateSource::Bundled { provider } = &mut self.source else {
            panic!("expected bundled fixture")
        };
        provider
    }
    #[cfg(test)]
    pub(super) fn selection_mut(&mut self) -> &mut Selection {
        let CandidateSource::Remote { selection, .. } = &mut self.source else {
            panic!("expected remote fixture")
        };
        selection
    }
    #[cfg(test)]
    pub(super) fn set_url(&mut self, url: String) {
        let CandidateSource::Remote { spec_url, .. } = &mut self.source else {
            panic!("expected remote fixture")
        };
        *spec_url = url;
    }
    pub(super) fn remote_spec(&self) -> Option<&str> {
        match &self.source {
            CandidateSource::Remote { spec_url, .. } => Some(spec_url),
            CandidateSource::Bundled { provider } => {
                let spec = &provider.settings.spec;
                spec.split_once(':')
                    .filter(|(scheme, _)| {
                        scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
                    })
                    .map(|_| spec.as_str())
            }
            CandidateSource::Removed { .. } => None,
        }
    }
    pub(super) fn registration_key(&self) -> RegistrationKey<'_> {
        match &self.source {
            CandidateSource::Bundled { provider } => RegistrationKey::Provider(&provider.id),
            CandidateSource::Remote { spec_url, .. } => RegistrationKey::Specification(spec_url),
            CandidateSource::Removed { .. } => unreachable!("only active registrations have keys"),
        }
    }
}

fn selected_tools(c: &Candidate, root: &Value) -> Result<(catalog::CatalogBuild, Option<String>)> {
    let (spec_url, selection) = match &c.source {
        CandidateSource::Bundled { provider } => {
            return super::curated::build(provider, &c.name, root);
        }
        CandidateSource::Remote {
            spec_url,
            selection,
        } => (spec_url, selection),
        CandidateSource::Removed { .. } => anyhow::bail!("source_removed"),
    };
    let cfg = Config {
        spec: spec_url.clone(),
        include: selection.include.clone(),
        exclude: selection.exclude.clone(),
        tags: selection.tags.clone(),
        exclude_tags: selection.exclude_tags.clone(),
        pricing: Some(Config::catalog_pricing("x-payment-info")?),
        ..Default::default()
    };
    validate_source_name(&c.name)?;
    let prefix = format!("dyn_{}_", c.name);
    let mut built = catalog::build_catalog(&cfg, root, &prefix)?;
    built.tools = built
        .tools
        .into_iter()
        .filter_map(
            |t| match matches(&t, &selection.include_tools, &selection.exclude_tools) {
                Ok(true) => Some(Ok(t)),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            },
        )
        .collect::<Result<Vec<_>>>()?;
    Ok((built, None))
}

fn validate_tools(
    tools: &[ToolSpec],
    base: &str,
    base_url: &reqwest::Url,
    help_origins: &[String],
) -> Result<()> {
    require(!tools.is_empty(), "no tools selected")?;
    for tool in tools {
        crate::limits::check(
            tool.name.len(),
            512,
            "tool_name_too_long",
            "hardcoded_tool_name_bytes",
        )?;
        crate::limits::check(
            serde_json::to_vec(&tool.input_schema)?.len(),
            262144,
            "schema_size_limit",
            "hardcoded_schema_bytes",
        )?;
        let url = if let Some(url) = &tool.request_url {
            url.clone()
        } else if tool.path.starts_with("https://") || tool.path.starts_with("http://") {
            tool.path.clone()
        } else {
            format!(
                "{}/{}",
                base.trim_end_matches('/'),
                tool.path.trim_start_matches('/')
            )
        };
        let url = endpoint(&url)?;
        require(
            url.origin() == base_url.origin()
                || tool.request_url.is_some()
                || (tool.help_url.is_some()
                    && help_origins.contains(&url.origin().ascii_serialization())),
            "cross_origin_operation_rejected",
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod complexity_tests {
    use super::*;
    fn check(value: &Value) -> Result<()> {
        catalog::expansion::import(value)
    }
    #[test]
    fn exact_depth_node_and_expanded_byte_limits() {
        let mut nested = Value::Null;
        for _ in 0..64 {
            nested = serde_json::json!([nested]);
        }
        check(&nested).unwrap();
        assert!(
            check(&serde_json::json!([nested]))
                .unwrap_err()
                .to_string()
                .contains("complexity")
        );
    }
    #[test]
    fn repeated_acyclic_refs_escape_pointers_and_reject_bad_documents() {
        let doc = serde_json::json!({"components":{"schemas":{"a/b~c":{"type":"string"}}},
        "paths":{"/test":{"get":{"parameters":[
            {"name":"a","in":"query","schema":{"$ref":"#/components/schemas/a~1b~0c"}},
            {"name":"b","in":"query","schema":{"$ref":"#/components/schemas/a~1b~0c"}}
        ]}}}});
        check(&doc).unwrap();
        let tools = catalog::build_tools(&Config::default(), &doc, "t").unwrap();
        assert_eq!(tools[0].input_schema["properties"]["a"]["type"], "string");
        assert_eq!(tools[0].input_schema["properties"]["b"]["type"], "string");
        for doc in [
            serde_json::json!({"$ref":"#/missing"}),
            serde_json::json!({"loop":{"$ref":"#/loop"}}),
            serde_json::json!({"$ref":"https://example.com"}),
        ] {
            assert!(check(&doc).is_err());
        }
    }
}
