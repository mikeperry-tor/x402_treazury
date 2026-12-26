//! Lossless evidence differences plus production compiler projections.
use super::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use x402_treazury::catalog;

fn changes(before: &Value, after: &Value, path: &str, out: &mut Vec<Value>) {
    if before == after {
        return;
    }
    if let (Some(old), Some(new)) = (before.as_object(), after.as_object()) {
        for key in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
            let pointer = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
            match (old.get(key), new.get(key)) {
                (Some(a), Some(b)) => changes(a, b, &pointer, out),
                (a, b) => out.push(json!({"pointer":pointer,"before":a,"after":b,"kind":if a.is_none(){"added"}else{"removed"}})),
            }
        }
    } else {
        out.push(json!({"pointer":path,"before":before,"after":after,"kind":"changed"}));
    }
}
fn diff(before: &Value, after: &Value) -> Vec<Value> {
    let mut result = vec![];
    changes(before, after, "", &mut result);
    result
}
fn document(raw: &[u8]) -> Value {
    x402_treazury::config_io::parse_json(raw)
        .unwrap_or_else(|_| json!({"text": String::from_utf8_lossy(raw), "sha256": hash(raw)}))
}
fn redact_tool(tool: &catalog::ToolSpec) -> std::borrow::Cow<'_, catalog::ToolSpec> {
    let bad_help = tool
        .help_url
        .as_deref()
        .is_some_and(|url| display_source(url).is_none());
    let bad_request = tool
        .request_url
        .as_deref()
        .is_some_and(|url| display_source(url).is_none());
    if bad_help || bad_request {
        let mut redacted = tool.clone();
        if bad_help {
            redacted.help_url = None;
            if display_source(&redacted.path).is_none() {
                redacted.path = "[omitted rejected help_url]".into();
            }
        }
        if bad_request {
            redacted.request_url = None;
        }
        std::borrow::Cow::Owned(redacted)
    } else {
        std::borrow::Cow::Borrowed(tool)
    }
}

fn tool_view(
    items: std::result::Result<&[catalog::ToolSpec], &anyhow::Error>,
    recommended: &impl Fn(&str) -> bool,
    include: impl Fn(&catalog::ToolSpec) -> bool,
) -> Result<Value> {
    match items {
        Ok(items) => items
            .iter()
            .filter(|tool| include(tool))
            .map(|tool| {
                let view = redact_tool(tool);
                Ok((
                    format!("{} {}", view.method.to_uppercase(), view.path),
                    serde_json::to_value(catalog::ToolInspection {
                        tool: &view,
                        recommended: recommended(&view.name),
                    })?,
                ))
            })
            .collect::<Result<serde_json::Map<String, Value>>>()
            .map(Value::Object),
        Err(error) => Ok(json!({"compiler_error":error.to_string()})),
    }
}

fn index_tools(items: &[catalog::ToolSpec]) -> BTreeMap<&str, &catalog::ToolSpec> {
    items
        .iter()
        .map(|tool| (tool.name.as_str(), tool))
        .collect()
}

fn projection(cfg: &Config, root: &Value) -> Result<Value> {
    let prefix = cfg.prefix.clone().map(Ok).unwrap_or_else(|| {
        catalog::default_prefix(cfg.base_url.as_deref().context("missing base_url/prefix")?)
    })?;
    let mut comparison = catalog::compare_catalog(cfg, root, &prefix)?;
    let operations: serde_json::Map<String, Value> = std::mem::take(&mut comparison.operations)
        .into_iter()
        .map(|op| {
            (
                format!(
                    "{} {}",
                    op["method"].as_str().unwrap_or("").to_uppercase(),
                    op["path"].as_str().unwrap_or("")
                ),
                op,
            )
        })
        .collect();
    let total_operations = operations.len();
    // Count the metadata that the compiler reads, including display-only shapes.
    let pricing_metadata_operations = operations
        .values()
        .filter(|operation| comparison.catalog_key.is_some() && !operation["pricing"].is_null())
        .count();
    let diagnostic = comparison
        .baseline
        .as_ref()
        .map(|view| view.tools.as_slice());
    let effective = comparison.effective();
    let omissions = comparison.baseline.as_ref().ok().map(|view| &view.issues);
    let mut issues_by_tool: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for issue in &comparison.override_issues {
        issues_by_tool
            .entry(issue.tool.as_deref())
            .or_default()
            .push(issue);
    }
    let baseline_tools = index_tools(diagnostic.unwrap_or_default());
    let effective_tools = index_tools(effective.unwrap_or_default());
    let diagnostics = cfg
        .overrides
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, patch)| {
            let tool = baseline_tools.get(name.as_str()).copied();
            let missing = if tool.is_some() {
                Some(false)
            } else {
                omissions
                    .filter(|issues| issues.is_empty())
                    .map(|_| true)
                    .or_else(|| operations.is_empty().then_some(true))
            };
            let published = effective_tools.get(name.as_str()).copied();
            let masked = tool.is_some() && effective.is_ok() && published.is_none();
            let issues = issues_by_tool
                .get(&Some(name.as_str()))
                .map_or(&[][..], Vec::as_slice);
            let missing_params: Vec<_> = if missing == Some(true) {
                patch["params"]
                    .as_object()
                    .into_iter()
                    .flat_map(|notes| notes.keys().map(String::as_str))
                    .collect()
            } else {
                issues
                    .iter()
                    .filter(|issue| issue.problem == catalog::OverrideProblem::Missing)
                    .filter_map(|issue| issue.target.as_deref())
                    .collect()
            };
            json!({
                "name": name,
                "authored_override": patch,
                "missing_tool": missing,
                "masked_tool": masked,
                "missing_parameter_notes": missing_params,
                "issues": issues,
                "unoverridden": tool.map(redact_tool),
                "effective": published.map(redact_tool),
            })
        })
        .collect::<Vec<_>>();
    let recommendations = cfg.recommendation_matcher().ok();
    let recommended = |name: &str| {
        recommendations
            .as_ref()
            .is_some_and(|matches| matches(name))
    };
    let plain = effective.and(diagnostic);
    Ok(json!({
        "operations":operations,
        "pricing":{"catalog_key":comparison.catalog_key,"pricing_metadata_operations":pricing_metadata_operations,"total_operations":total_operations},
        "effective":tool_view(effective, &recommended, |_| true)?,
        "unoverridden":tool_view(plain, &recommended, |tool| effective_tools.contains_key(tool.name.as_str()))?,
        "override_diagnostic_inventory":tool_view(diagnostic, &recommended, |_| true)?,
        "omitted_operations":omissions,
        "override_map_issues":issues_by_tool.get(&None).map_or(&[][..], Vec::as_slice),
        "overrides":diagnostics,
        "config":sanitized_config(cfg)?,
    }))
}
fn projected(cfg: &Config, raw: &[u8]) -> Value {
    match x402_treazury::config_io::parse_json(raw)
        .map_err(anyhow::Error::from)
        .and_then(|root| projection(cfg, &root))
    {
        Ok(value) => value,
        Err(error) => {
            let mut report = json!({"compiler_error":error.to_string()});
            let issues = cfg.override_container_issues();
            if !issues.is_empty() {
                report["override_container_issues"] = json!(issues);
            }
            report
        }
    }
}
fn schema(provider: &Provider) -> Option<&Read> {
    let mut sources = provider.inputs.iter().filter(|r| r.purpose == "schema");
    let first = sources.next()?;
    if sources.next().is_some() {
        None
    } else {
        Some(first)
    }
}
fn projected_input(run: &Path, provider: &Provider, read: Option<&Read>) -> Result<Value> {
    match (&provider.config, read.filter(|r| r.hash.is_some())) {
        (Some(cfg), Some(read)) => Ok(projected(cfg, &bytes(run, read)?)),
        _ => Ok(Value::Null),
    }
}
fn runtime_input(provider: &Provider) -> Option<&Read> {
    provider.asset.as_ref().or_else(|| schema(provider))
}

fn runtime_and_upstream(run: &Path, provider: &Provider) -> Result<(Value, Value)> {
    let runtime_read = runtime_input(provider);
    let upstream_read = schema(provider);
    let runtime = projected_input(run, provider, runtime_read)?;
    let upstream = if runtime_read.and_then(|read| read.hash.as_ref())
        == upstream_read.and_then(|read| read.hash.as_ref())
    {
        runtime.clone()
    } else {
        projected_input(run, provider, upstream_read)?
    };
    Ok((runtime, upstream))
}

fn asset_document(run: &Path, provider: &Provider) -> Result<Value> {
    provider
        .asset
        .as_ref()
        .map(|read| bytes(run, read).map(|raw| document(&raw)))
        .transpose()
        .map(|value| value.unwrap_or(Value::Null))
}
fn projection_changes(before: &Value, after: &Value) -> Value {
    if before.is_null() || after.is_null() {
        Value::Null
    } else {
        json!(diff(before, after))
    }
}
const PRICING_SIGNAL_LIMIT: usize = 100;
fn pricing_key_name(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("price")
        || key.contains("pricing")
        || key.contains("payment")
        || key.contains("tariff")
        || key.contains("billing")
        || key.contains("cost")
        || key.contains("credit")
        || (key.contains("x402") && key != "x402version")
}
fn signal_pointers(root: &Value) -> (Vec<String>, bool) {
    let mut pointers = BTreeSet::new();
    let mut stack = vec![(String::new(), root)];
    let mut truncated = false;
    while let Some((path, value)) = stack.pop() {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    let pointer = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                    if pricing_key_name(key) {
                        if pointers.len() >= PRICING_SIGNAL_LIMIT {
                            truncated = true;
                            break;
                        }
                        pointers.insert(pointer.clone());
                    }
                    stack.push((pointer, child));
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    stack.push((format!("{path}/{index}"), child));
                }
            }
            _ => {}
        }
        if truncated {
            break;
        }
    }
    (pointers.into_iter().collect(), truncated)
}
fn remote_purpose(purpose: &str) -> bool {
    matches!(
        purpose,
        "schema" | "registry" | "discovery" | "guide" | "help" | "pricing" | "source"
    )
}
fn local_input(purpose: &str) -> bool {
    matches!(purpose, "provider TOML" | "maintenance guidance")
}
// Advisory key-name discovery only: pointers identify where pricing-like fields
// exist, never what they mean or whether an adapter supports the shape.
fn pricing_signals(run: &Path, provider: &Provider) -> Vec<Value> {
    let mut sources = vec![];
    for read in provider.inputs.iter().chain(provider.pricing.iter()) {
        if !remote_purpose(&read.purpose) || read.hash.is_none() {
            continue;
        }
        let Ok(raw) = bytes(run, read) else {
            continue;
        };
        let Ok(root) = x402_treazury::config_io::parse_json::<Value>(&raw) else {
            continue;
        };
        let (pointers, truncated) = signal_pointers(&root);
        if pointers.is_empty() && !truncated {
            continue;
        }
        sources.push(json!({"source":display_read_source(read),"purpose":read.purpose,"pointers":pointers,"truncated":truncated}));
    }
    sources.sort_by(|a, b| {
        (a["source"].as_str(), a["purpose"].as_str())
            .cmp(&(b["source"].as_str(), b["purpose"].as_str()))
    });
    sources
}
#[derive(Default)]
struct ComparisonFacts {
    changed: bool,
    baseline: bool,
    compared: bool,
}
fn pricing_sources(
    run: &Path,
    provider: &Provider,
    prior: Option<(&Path, &Provider)>,
) -> (Value, ComparisonFacts) {
    let mut sources = vec![];
    let mut facts = ComparisonFacts::default();
    for read in &provider.pricing {
        let raw = read.hash.as_ref().and_then(|_| bytes(run, read).ok());
        let (outcome, captured) = match (&read.hash, raw.as_ref()) {
            (Some(_), Some(_)) => ("captured", true),
            (Some(_), None) => ("captured bytes unavailable", false),
            (None, _) => (read.outcome.as_str(), false),
        };
        let shape = raw.as_ref().and_then(|raw| {
            x402_treazury::config_io::parse_json::<Value>(raw)
                .ok()
                .map(|root| {
                    root.as_object()
                        .map(|root| root.keys().cloned().collect::<Vec<_>>())
                })
        });
        let mut compared = false;
        let comparison = prior
            .and_then(|(path, provider)| {
                provider
                    .pricing
                    .iter()
                    .find(|old| old.source == read.source && old.purpose == read.purpose)
                    .map(|old| (path, old))
            })
            .map(|(path, old)| {
                let previous = old.hash.as_ref().and_then(|_| bytes(path, old).ok());
                match (raw.as_ref(), previous.as_ref()) {
                    (Some(current), Some(previous)) => {
                        let changes = diff(&document(previous), &document(current));
                        facts.changed |= !changes.is_empty();
                        compared = true;
                        json!({
                            "basis":"prior capture",
                            "previous_response":old.response,
                            "changes":changes,
                        })
                    }
                    _ => json!({"basis":"comparison unavailable: current or previous pricing bytes unavailable"}),
                }
            })
            .unwrap_or_else(|| {
                json!({"basis":if captured {"baseline established; no historical pricing capture"} else {"source unavailable"}})
            });
        facts.baseline |= captured && !compared;
        facts.compared |= compared;
        sources.push(json!({
            "source":display_read_source(read),
            "purpose":read.purpose,
            "captured":captured,
            "outcome":outcome,
            "response":read.response,
            "shape":shape,
            "comparison":comparison,
        }));
    }
    let removed: Vec<_> = prior
        .into_iter()
        .flat_map(|(_, provider)| provider.pricing.iter())
        .filter(|old| {
            !provider
                .pricing
                .iter()
                .any(|new| new.source == old.source && new.purpose == old.purpose)
        })
        .map(|old| {
            json!({"source":display_read_source(old),"purpose":old.purpose,"outcome":"pricing source declaration removed; review relocation"})
        })
        .collect();
    facts.changed |= !removed.is_empty();
    facts.compared |= !removed.is_empty();
    (json!({"sources":sources,"removed_sources":removed}), facts)
}
fn external_source(provider: &Provider) -> Option<&str> {
    provider
        .config
        .as_ref()?
        .pricing
        .as_ref()
        .map(|p| p.source.as_str())
        .filter(|s| *s != "catalog")
}

fn display_source(source: &str) -> Option<&str> {
    public_source(source).is_ok().then_some(source)
}

fn comparison_document(raw: &[u8], purpose: &str, hide_config: bool) -> Value {
    if hide_config && purpose == "provider TOML" {
        json!({"sha256":hash(raw)})
    } else {
        document(raw)
    }
}

fn pricing_section(
    run: &Path,
    provider: &Provider,
    prior: Option<(&Path, &Provider)>,
    runtime: &Value,
) -> (Value, ComparisonFacts) {
    let current = provider
        .config
        .as_ref()
        .and_then(|cfg| cfg.pricing.as_ref());
    let catalog_key = runtime["pricing"]["catalog_key"]
        .as_str()
        .or_else(|| current.and_then(|pricing| pricing.catalog_key()));
    let previous_external = prior.and_then(|(_, p)| external_source(p));
    let external_source = external_source(provider);
    let priced = runtime["pricing"]["pricing_metadata_operations"]
        .as_u64()
        .unwrap_or(0);
    let total = runtime["pricing"]["total_operations"].as_u64().unwrap_or(0);
    let (evidence, mut facts) = pricing_sources(run, provider, prior);
    let catalog_key_absent = catalog_key.is_some() && total > 0 && priced == 0;
    let source_changed = prior.is_some() && previous_external != external_source;
    facts.changed |= source_changed;
    let packet = json!({
        "catalog_key": catalog_key,
        "external_source": external_source.and_then(display_source),
        "evidence": evidence["sources"],
        "relocation": {
            "catalog_key_absent": catalog_key_absent,
            "source_changed": source_changed,
            "previous_external_source": previous_external.and_then(display_source),
            "removed_sources": evidence["removed_sources"],
        },
        "signals": {
            "sources": pricing_signals(run, provider),
            "limit_per_source": PRICING_SIGNAL_LIMIT,
            "advisory": "key-name discovery only; not price authority",
        },
    });
    (packet, facts)
}
fn is_rejected_remote_url(url: &str) -> bool {
    let remote = url
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
        || url
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"));
    remote && display_source(url).is_none()
}

fn display_read_source(read: &Read) -> Option<&str> {
    if local_input(&read.purpose) || read.source == "invalid public evidence URL" {
        Some(read.source.as_str())
    } else {
        display_source(&read.source)
    }
}

fn sanitize_config_urls(cfg: &Config) -> Result<(Value, bool)> {
    let mut value = serde_json::to_value(cfg)?;
    let mut rejected = false;
    let Some(object) = value.as_object_mut() else {
        return Ok((value, false));
    };
    if object
        .get("spec")
        .and_then(Value::as_str)
        .is_some_and(is_rejected_remote_url)
    {
        object.insert("spec".into(), Value::Null);
        rejected = true;
    }
    if object
        .get("base_url")
        .and_then(Value::as_str)
        .is_some_and(|url| display_source(url).is_none())
    {
        object.insert("base_url".into(), Value::Null);
        rejected = true;
    }
    if object
        .get("help_url")
        .and_then(Value::as_str)
        .is_some_and(|url| display_source(url).is_none())
    {
        object.insert("help_url".into(), Value::Null);
        rejected = true;
    }
    if let Some(pricing) = object.get_mut("pricing").and_then(Value::as_object_mut)
        && pricing
            .get("source")
            .and_then(Value::as_str)
            .is_some_and(|source| source != "catalog" && display_source(source).is_none())
    {
        pricing.insert("source".into(), Value::Null);
        rejected = true;
    }
    Ok((value, rejected))
}

fn has_rejected_config_url(provider: &Provider) -> bool {
    provider
        .config
        .as_ref()
        .and_then(|cfg| sanitize_config_urls(cfg).ok())
        .is_some_and(|(_, rejected)| rejected)
}

fn sanitized_config(cfg: &Config) -> Result<Value> {
    sanitize_config_urls(cfg).map(|(value, _)| value)
}

struct InputComparison {
    sources: Vec<Value>,
    removed_sources: Vec<Value>,
    facts: ComparisonFacts,
}

fn compare_inputs(
    run: &Path,
    provider: &Provider,
    prior: Option<(&Path, &Provider)>,
    hide_config: bool,
) -> Result<InputComparison> {
    let multiple_schemas = provider
        .inputs
        .iter()
        .filter(|r| r.purpose == "schema")
        .count()
        > 1;
    let mut sources = vec![];
    let mut facts = ComparisonFacts::default();
    for read in &provider.inputs {
        let basis = prior
            .and_then(|(path, p)| {
                p.inputs
                    .iter()
                    .find(|r| {
                        r.source == read.source && r.purpose == read.purpose && r.hash.is_some()
                    })
                    .map(|r| (path, r, "prior capture"))
            })
            .or_else(|| {
                (read.purpose == "schema"
                    && provider
                        .evidence
                        .as_ref()
                        .is_some_and(|e| e.intent == Intent::VendorCopy))
                .then_some(provider.asset.as_ref())
                .flatten()
                .map(|asset| (run, asset, "committed full-copy asset"))
            });
        let comparison = match (read.hash.as_ref(), basis) {
            (Some(_), Some((path, old, label))) if old.hash.is_some() => {
                let display = |raw: &[u8]| comparison_document(raw, &read.purpose, hide_config);
                let changes = diff(&display(&bytes(path, old)?), &display(&bytes(run, read)?));
                facts.changed |= !local_input(&read.purpose) && !changes.is_empty();
                facts.compared |= !local_input(&read.purpose);
                json!({
                    "basis":label,
                    "previous_response":old.response,
                    "changes":changes,
                })
            }
            (Some(_), _) => {
                facts.baseline |= !local_input(&read.purpose);
                json!({"basis":"baseline established; no historical upstream capture"})
            }
            _ => json!({"basis":"source unavailable","outcome":read.outcome}),
        };
        let projection = match (
            multiple_schemas,
            read.purpose.as_str(),
            read.hash.as_ref(),
            provider.config.as_ref(),
        ) {
            (true, "schema", Some(_), Some(cfg)) => Some(projected(cfg, &bytes(run, read)?)),
            _ => None,
        };
        sources.push(json!({"source":display_read_source(read),"purpose":read.purpose,"response":read.response,"comparison":comparison,"projection":projection}));
    }
    let removed_sources = prior
        .into_iter()
        .flat_map(|(_, p)| p.inputs.iter())
        .filter(|old| {
            old.purpose != "pricing"
                && !provider
                    .inputs
                    .iter()
                    .any(|new| new.source == old.source && new.purpose == old.purpose)
        })
        .map(|read| {
            facts.changed |= !local_input(&read.purpose);
            facts.compared |= !local_input(&read.purpose);
            json!({"source":display_read_source(read),"purpose":read.purpose,"outcome":"source declaration removed; review authority change"})
        })
        .collect();
    Ok(InputComparison {
        sources,
        removed_sources,
        facts,
    })
}

struct ProjectionComparison {
    runtime: Value,
    previous_runtime: Value,
    runtime_changes: Value,
    upstream: Value,
    previous_upstream: Value,
    tool_changes: Value,
    tool_basis: &'static str,
    asset_changes: Option<Vec<Value>>,
}

fn compare_projections(
    run: &Path,
    provider: &Provider,
    prior: Option<(&Path, &Provider)>,
) -> Result<ProjectionComparison> {
    // Runtime history and authority history answer different questions. An authored
    // asset is runtime evidence, never a substitute for historical upstream input.
    let (runtime, upstream) = runtime_and_upstream(run, provider)?;
    let (previous_runtime, previous_upstream) = prior
        .map(|(path, p)| runtime_and_upstream(path, p))
        .transpose()?
        .unwrap_or_default();
    let (previous, tool_basis) = if !previous_upstream.is_null() {
        (previous_upstream, "prior capture")
    } else if provider
        .evidence
        .as_ref()
        .is_some_and(|e| e.intent == Intent::VendorCopy)
        && provider.asset.is_some()
    {
        (runtime.clone(), "committed full-copy asset")
    } else {
        (Value::Null, "no historical upstream capture")
    };
    let tool_changes = projection_changes(&previous, &upstream);
    let runtime_changes = projection_changes(&previous_runtime, &runtime);
    let asset_changes = prior
        .map(|(path, p)| -> Result<_> {
            Ok(diff(
                &asset_document(path, p)?,
                &asset_document(run, provider)?,
            ))
        })
        .transpose()?;
    Ok(ProjectionComparison {
        runtime,
        previous_runtime,
        runtime_changes,
        upstream,
        previous_upstream: previous,
        tool_changes,
        tool_basis,
        asset_changes,
    })
}

fn classify_outcome(provider: &Provider, changed: bool, needs_baseline_review: bool) -> &str {
    if provider.config.is_none() {
        provider.outcome.as_str()
    } else if provider.inputs.iter().any(|r| r.hash.is_none()) {
        "source unavailable"
    } else if provider.asset.is_some() && provider.evidence.is_none() {
        "missing maintenance metadata; authored review needed"
    } else if provider.asset.is_some() && needs_baseline_review {
        "authored baseline established; manual consistency review needed"
    } else if provider.asset.is_some() && !changed {
        "authored no upstream evidence change"
    } else if provider.asset.is_some() {
        "authored comparison ready; human review pending"
    } else if needs_baseline_review {
        "baseline established; current consistency review needed"
    } else if !changed {
        "no upstream evidence change"
    } else {
        "comparison ready; human review pending"
    }
}

pub(super) fn compare_provider(
    run: &Path,
    provider: &Provider,
    prior: Option<(&Path, &Provider)>,
) -> Result<Value> {
    let hide_config = std::iter::once(provider)
        .chain(prior.map(|(_, p)| p))
        .any(has_rejected_config_url);
    let inputs = compare_inputs(run, provider, prior, hide_config)?;
    let projections = compare_projections(run, provider, prior)?;
    let (pricing, pricing_facts) = pricing_section(run, provider, prior, &projections.runtime);
    // Local provider TOML, override and maintenance-guidance edits surface in
    // runtime/tool projections; only source, pricing or committed-asset evidence
    // establishes upstream drift for this outcome label.
    let changed = inputs.facts.changed
        || pricing_facts.changed
        || projections
            .asset_changes
            .as_ref()
            .is_some_and(|changes| !changes.is_empty());
    let compared = inputs.facts.compared
        || pricing_facts.compared
        || prior.is_some_and(|(_, old)| old.asset.is_some() || provider.asset.is_some());
    let needs_baseline_review =
        !compared || (!changed && (inputs.facts.baseline || pricing_facts.baseline));
    let outcome = classify_outcome(provider, changed, needs_baseline_review);
    Ok(
        json!({"provider":provider.id,"outcome":outcome,"accepted":false,"sources":inputs.sources,"removed_sources":inputs.removed_sources,"runtime":projections.runtime,"previous_runtime":projections.previous_runtime,"runtime_changes":projections.runtime_changes,"asset_changes":projections.asset_changes,"pricing":pricing,"upstream":projections.upstream,"previous_upstream":projections.previous_upstream,"tool_changes":projections.tool_changes,"tool_basis":projections.tool_basis,"guidance":provider.evidence.as_ref().map(|e| &e.guidance)}),
    )
}
pub(super) fn review(run: &Path, prior: Option<&Path>) -> Result<()> {
    let report = replay(run)?;
    let previous = prior.map(replay).transpose()?;
    let mut packets = vec![];
    for (index, provider) in report.providers.iter().enumerate() {
        let old = previous
            .as_ref()
            .and_then(|r| r.providers.iter().find(|p| p.id == provider.id))
            .zip(prior)
            .map(|(provider, path)| (path, provider));
        let reviewed = (|| -> Result<Value> {
            // Numbered candidates are regenerated outputs, never capture evidence.
            match std::fs::remove_file(run.join(format!("candidate-{index}.json"))) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            for (root, p) in std::iter::once((run, provider)).chain(old) {
                for read in p
                    .inputs
                    .iter()
                    .chain(p.asset.iter())
                    .filter(|r| r.hash.is_some())
                {
                    bytes(root, read)?;
                }
            }
            let mut packet = compare_provider(run, provider, old)?;
            packet["candidate"] = candidates::stage(run, provider, index)?;
            if packet["candidate"]["file"].is_string() {
                packet["outcome"] = json!("candidate ready; human review pending");
            } else if packet["candidate"]["outcome"] == "committed asset unchanged; no candidate" {
                packet["outcome"] = json!("committed asset unchanged; no candidate");
            }
            Ok(packet)
        })();
        let packet=reviewed.unwrap_or_else(|_|json!({"provider":provider.id,"outcome":"review unavailable: input validation or candidate staging failed","accepted":false}));
        let filename = format!("review-{index}.json");
        std::fs::write(run.join(&filename), serde_json::to_vec_pretty(&packet)?)?;
        packets.push(json!({"provider":provider.id,"outcome":packet["outcome"],"packet":filename}));
    }
    std::fs::write(
        run.join("review.json"),
        serde_json::to_vec_pretty(
            &json!({"selected":report.selected.len(),"attempted":packets.len(),"accepted":0,"providers":packets}),
        )?,
    )?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn cfg() -> Config {
        Config {
            spec: "https://example.com/openapi.json".into(),
            prefix: Some("demo".into()),
            base_url: Some("https://example.com".into()),
            ..Default::default()
        }
    }
    fn spec() -> Value {
        json!({"openapi":"3.0.0","paths":{"/one":{"get":{"description":"old prose","parameters":[{"name":"q","in":"query","schema":{"type":"string"}}],"responses":{}}}}})
    }
    #[test]
    fn digest_projection_reports_the_pricing_key_used_by_the_compiler() {
        let root = json!({"operations":[{
            "method":"GET", "path":"/one",
            "pricing":{"amount":"0.01", "currency":"USDC", "unit":"call"}
        }]});
        let view = projection(&cfg(), &root).unwrap();
        assert_eq!(view["pricing"]["catalog_key"], "pricing");
        assert_eq!(view["pricing"]["pricing_metadata_operations"], 1);
        assert_eq!(
            view["operations"]["GET /one"]["pricing"],
            root["operations"][0]["pricing"]
        );
        assert!(
            view["effective"]["GET /one"]["description"]
                .as_str()
                .unwrap()
                .contains("$0.01/call")
        );

        let configured = Config {
            pricing: Some(Config::catalog_pricing("x-openapi-price").unwrap()),
            ..cfg()
        };
        let view = projection(&configured, &root).unwrap();
        assert_eq!(view["pricing"]["catalog_key"], "pricing");
        assert_eq!(view["pricing"]["pricing_metadata_operations"], 1);

        let mut external = cfg();
        external.pricing = Some(
            toml::from_str("source='https://example.com/prices.json'\nformat='x402-discovery'")
                .unwrap(),
        );
        let view = projection(&external, &root).unwrap();
        assert!(view["pricing"]["catalog_key"].is_null());
        assert_eq!(view["pricing"]["pricing_metadata_operations"], 0);
        assert_eq!(
            view["operations"]["GET /one"]["pricing"],
            root["operations"][0]["pricing"]
        );
    }

    #[test]
    fn invalid_credit_config_keeps_the_operation_projection() {
        let mut cfg = cfg();
        cfg.credit_pricing = Some(catalog::CreditPricing {
            credit_cost_key: "x-credit-cost".into(),
            usdc_per_credit: "0".into(),
        });
        cfg.overrides = json!({"demo_one":{"params":{"q":false}}});
        let view = projection(&cfg, &spec()).unwrap();
        assert_eq!(view["pricing"]["total_operations"], 1);
        assert_eq!(view["operations"]["GET /one"]["path"], "/one");
        assert!(view["effective"]["compiler_error"].is_string());
        assert_eq!(view["overrides"][0]["issues"][0]["problem"], "malformed");
        assert!(view["overrides"][0]["missing_tool"].is_null());
    }

    #[test]
    fn masked_prose_removed_notes_and_help_remain_visible() {
        let mut cfg = cfg();
        cfg.help_url = Some("https://example.com/guide".into());
        let old = spec();
        let base = projection(&cfg, &old).unwrap();
        let name = base["effective"]["GET /one"]["name"]
            .as_str()
            .unwrap()
            .to_owned();
        cfg.overrides = json!({name.clone():{"description":"authored","params":{
            "q":"query hint","invalid":false
        }},"demo_help":{"description":"help override"}});
        let before = projection(&cfg, &old).unwrap();
        let mut new = old.clone();
        new["paths"]["/one"]["get"]["description"] = json!("new charged-error prose");
        new["paths"]["/one"]["get"]["parameters"] = json!([]);
        let after = projection(&cfg, &new).unwrap();
        assert_eq!(
            before["effective"]["GET /one"]["description"],
            after["effective"]["GET /one"]["description"]
        );
        assert!(!diff(&before["unoverridden"], &after["unoverridden"]).is_empty());
        assert!(after["overrides"].as_array().unwrap().iter().any(|v| {
            v["missing_parameter_notes"] == json!(["q"])
                && v["issues"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|issue| issue["target"] == "invalid" && issue["problem"] == "malformed")
        }));
        assert!(
            after["overrides"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["name"] == "demo_help" && v["missing_tool"] == false)
        );
        new["paths"] = json!({"/surviving":{"get":{"responses":{}}}});
        assert!(
            projection(&cfg, &new).unwrap()["overrides"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["name"] == name && v["missing_tool"] == true)
        );
    }
    #[test]
    fn parameter_notes_follow_production_whole_body_targets() {
        let mut cfg = cfg();
        let document = json!({"openapi":"3.1.0","paths":{"/one":{"post":{
            "parameters":[
                {"name":"id","in":"query","schema":{"type":"string"}},
                {"name":"body","in":"query","schema":{"type":"string"}}
            ],
            "requestBody":{"required":false,"content":{"application/json":{"schema":{
                "type":"object","additionalProperties":false,"properties":{
                    "id":{"type":"string"},"choice":{"type":"string"},
                    "choice_body":{"type":"string"},"a/b~c":{"type":"string"},"flag":false,
                    "blocked":{"type":"string"},"blocked_body":false
                }
            }}}}
        }}}});
        let tool = catalog::build_tools(&cfg, &document, "demo")
            .unwrap()
            .remove(0);
        assert_eq!(
            tool.whole_body.as_ref().map(|body| body.name.as_str()),
            Some("body_body")
        );
        let name = tool.name.clone();
        cfg.overrides = json!({name:{"params":{
            "id":"outer id","id_body":"nested id","choice_body":"exact spelling",
            "a/b~c":"escaped name","flag":"not an object","missing":"not present",
            "blocked_body":"cannot fall back through the boolean slot"
        }}});
        let view = projection(&cfg, &document).unwrap();
        assert_eq!(
            view["overrides"][0]["missing_parameter_notes"],
            json!(["blocked_body", "flag", "missing"])
        );
        let properties = &view["effective"]["POST /one"]["input_schema"]["properties"];
        assert_eq!(properties["id"]["description"], "outer id");
        let body = &properties["body_body"]["properties"];
        assert_eq!(body["id"]["description"], "nested id");
        assert_eq!(body["choice_body"]["description"], "exact spelling");
        assert!(body["choice"].get("description").is_none());
        assert_eq!(body["a/b~c"]["description"], "escaped name");
        assert_eq!(body["flag"], false);
        assert_eq!(body["blocked_body"], false);
        assert!(body["blocked"].get("description").is_none());
        assert!(body.get("missing").is_none());
        let issues = view["overrides"][0]["issues"].as_array().unwrap();
        assert!(issues.iter().any(|issue| issue["target"] == "choice_body"
            && issue["problem"] == "ambiguous"
            && issue["selected"] == "/properties/body_body/properties/choice_body"));
        let patched = catalog::build_catalog(&cfg, &document, "demo")
            .unwrap()
            .tools
            .remove(0);
        let request = json!({"id":"query id","body_body":{"id":"body id","choice_body":"value","a/b~c":"literal"}});
        let route = |tool: &catalog::ToolSpec| {
            serde_json::to_value(
                tool.route("https://example.com", request.as_object().unwrap())
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(route(&tool), route(&patched));

        cfg.include_tools = vec!["nonexistent".into()];
        let filtered = projection(&cfg, &document).unwrap();
        assert!(filtered["effective"]["compiler_error"].is_string());
        assert_eq!(filtered["overrides"][0]["issues"], json!(issues));
    }

    #[test]
    fn raw_arrays_extensions_filtered_additions_and_method_names() {
        let mut cfg = cfg();
        cfg.exclude = vec!["/hidden".into()];
        let old = spec();
        let mut new = old.clone();
        new["paths"]["/hidden"] = json!({"post":{"description":"hidden","responses":{}}});
        new["paths"]["/one"]["post"] = json!({"description":"post twin","responses":{}});
        new["x-billing"] = json!({"required":["b","a"]});
        let a = projection(&cfg, &old).unwrap();
        let b = projection(&cfg, &new).unwrap();
        assert!(b["operations"].get("POST /hidden").is_some());
        assert!(b["effective"].get("POST /hidden").is_none());
        assert!(a["effective"].get("GET /one").is_some());
        assert!(b["effective"].get("GET /one").is_none());
        assert!(b["effective"].get("POST /one").is_some());
        assert!(!diff(&old, &new).is_empty());
        assert!(!diff(&json!(["a", "b"]), &json!(["b", "a"])).is_empty());
        assert_eq!(diff(&old, &new), diff(&old, &new));
    }
    fn captured(run: &Path, source: &str, purpose: &str, raw: &[u8]) -> Read {
        Read {
            source: source.into(),
            purpose: purpose.into(),
            hash: Some(store(run, raw).unwrap()),
            outcome: "captured".into(),
            response: None,
        }
    }
    fn provider(run: &Path, raw: &[u8]) -> Provider {
        Provider {
            id: "synthetic".into(),
            path: "synthetic.toml".into(),
            config: Some(cfg()),
            inputs: vec![captured(
                run,
                "https://example.com/openapi.json",
                "schema",
                raw,
            )],
            asset: None,
            pricing: vec![],
            evidence: None,
            outcome: "captured".into(),
        }
    }
    #[test]
    fn authored_evidence_outcomes_do_not_require_one_schema_projection() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let raw = serde_json::to_vec(&spec()).unwrap();
        for (purpose, count) in [("registry", 1), ("schema", 2)] {
            let mut old = provider(run, &raw);
            old.asset = Some(captured(run, "authored.json", "committed asset", &raw));
            old.evidence = Some(Evidence {
                intent: Intent::Authored,
                guidance: "guide".into(),
                sources: vec![],
            });
            old.inputs = (0..count)
                .map(|index| {
                    captured(
                        run,
                        &format!("https://example.com/{index}.json"),
                        purpose,
                        &raw,
                    )
                })
                .collect();
            let first = compare_provider(run, &old, None).unwrap();
            assert!(first["upstream"].is_null());
            assert_eq!(
                first["outcome"],
                "authored baseline established; manual consistency review needed"
            );
            let unchanged = compare_provider(run, &old, Some((run, &old))).unwrap();
            assert_eq!(unchanged["outcome"], "authored no upstream evidence change");
            let mut new = old.clone();
            let mut changed = spec();
            changed["paths"]["/one"]["get"]["description"] = json!("updated contract");
            new.inputs[0] = captured(
                run,
                &old.inputs[0].source,
                purpose,
                &serde_json::to_vec(&changed).unwrap(),
            );
            let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
            assert!(packet["previous_upstream"].is_null());
            assert!(
                !packet["sources"][0]["comparison"]["changes"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                packet["outcome"],
                "authored comparison ready; human review pending"
            );
            // A removed authority remains comparable even without any current source.
            new.inputs.clear();
            let removed = compare_provider(run, &new, Some((run, &old))).unwrap();
            assert_eq!(
                removed["outcome"],
                "authored comparison ready; human review pending"
            );
            assert_eq!(removed["removed_sources"].as_array().unwrap().len(), count);
        }
    }

    #[test]
    fn authored_runtime_history_is_independent_of_upstream_history() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let raw = serde_json::to_vec(&spec()).unwrap();
        let mut old = provider(run, &raw);
        old.asset = Some(captured(run, "authored.json", "committed asset", &raw));
        old.evidence = Some(Evidence {
            intent: Intent::Authored,
            guidance: "guide".into(),
            sources: vec![],
        });
        let mut new = old.clone();
        let mut changed = spec();
        changed["paths"]["/one"]["get"]["parameters"][0]["required"] = json!(true);
        new.asset = Some(captured(
            run,
            "authored.json",
            "committed asset",
            &serde_json::to_vec(&changed).unwrap(),
        ));
        for authorities in 0..=2 {
            old.inputs.truncate(0);
            new.inputs.truncate(0);
            for index in 0..authorities {
                let read = captured(
                    run,
                    &format!("https://example.com/{index}.json"),
                    "schema",
                    &raw,
                );
                old.inputs.push(read.clone());
                new.inputs.push(read);
            }
            let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
            assert_eq!(
                packet["outcome"],
                "authored comparison ready; human review pending"
            );
            assert!(!packet["runtime_changes"].as_array().unwrap().is_empty());
            assert!(
                packet["asset_changes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|delta| delta["pointer"] == "/paths/~1one/get/parameters")
            );
            assert!(
                packet["previous_runtime"]["effective"]["GET /one"]["input_schema"]
                    .get("required")
                    .is_none()
            );
            assert_eq!(
                packet["runtime"]["effective"]["GET /one"]["input_schema"]["required"],
                json!(["q"])
            );
            if authorities == 1 {
                assert_eq!(packet["tool_changes"], json!([]));
            } else {
                assert!(packet["tool_changes"].is_null());
            }
            let first = compare_provider(run, &new, None).unwrap();
            assert!(first["runtime_changes"].is_null());
            assert!(first["asset_changes"].is_null());
            assert!(first["tool_changes"].is_null());
        }
    }
    #[test]
    fn failed_selection_retains_operations_and_missing_override_targets() {
        let mut cfg = cfg();
        cfg.include_tools = vec!["demo_one".into()];
        cfg.overrides = json!({"demo_one":{"description":"authored","params":{"q":"note"}}});
        let value = projection(&cfg, &json!({"paths":{}})).unwrap();
        assert!(value["effective"]["compiler_error"].is_string());
        assert_eq!(value["operations"], json!({}));
        assert_eq!(value["overrides"][0]["missing_tool"], true);
        assert_eq!(
            value["overrides"][0]["missing_parameter_notes"],
            json!(["q"])
        );
        let unsupported = json!({"paths":{"/one":{"get":{"parameters":[
            {"name":"session","in":"cookie","schema":{"type":"string"}}
        ]}}}});
        let partial = projection(&cfg, &unsupported).unwrap();
        assert_eq!(partial["omitted_operations"][0]["path"], "/one");
        assert_eq!(partial["override_diagnostic_inventory"], json!({}));
        assert!(partial["effective"]["compiler_error"].is_string());
        assert!(partial["unoverridden"]["compiler_error"].is_string());
        assert!(partial["overrides"][0]["missing_tool"].is_null());
    }

    #[test]
    fn incomplete_catalog_keeps_partial_tools_for_override_diagnostics() {
        let mut cfg = cfg();
        cfg.overrides = json!({"demo_one":{"params":{"q":"Query hint."}}});
        let mut document = spec();
        document["paths"]["/unsupported"] = json!({"get":{"parameters":[
            {"name":"session","in":"cookie","schema":{"type":"string"}}
        ]}});
        let view = projection(&cfg, &document).unwrap();
        assert!(view["effective"]["compiler_error"].is_string());
        assert_eq!(view["unoverridden"], view["effective"]);
        assert_eq!(view["omitted_operations"][0]["path"], "/unsupported");
        assert_eq!(
            view["override_diagnostic_inventory"]["GET /one"]["name"],
            "demo_one"
        );
        assert_eq!(view["overrides"][0]["missing_tool"], false);
    }

    #[test]
    fn malformed_override_containers_are_reported_even_without_compiled_operations() {
        let mut cfg = cfg();
        let root = json!({"paths":{}});
        for (overrides, issue_path) in [
            (json!(false), "/override_map_issues/0"),
            (json!({"demo_one":false}), "/overrides/0/issues/0"),
            (
                json!({"demo_one":{"params":false}}),
                "/overrides/0/issues/0",
            ),
            (
                json!({"demo_one":{"description":false}}),
                "/overrides/0/issues/0",
            ),
            (
                json!({"demo_one":{"params":{"q":false}}}),
                "/overrides/0/issues/0",
            ),
        ] {
            cfg.overrides = overrides;
            let view = projection(&cfg, &root).unwrap();
            assert!(view["effective"]["compiler_error"].is_string());
            assert_eq!(view.pointer(issue_path).unwrap()["problem"], "malformed");
        }
        cfg.overrides = json!({"demo_one":{"params":{"q":false}}});
        let report = projected(&cfg, br#"{"paths":[]}"#);
        assert!(report["compiler_error"].is_string());
        assert_eq!(
            report["override_container_issues"][0]["problem"],
            "malformed"
        );
        assert_eq!(report["override_container_issues"][0]["target"], "q");
        cfg.include_tools = vec![String::new()];
        let view = projection(&cfg, &root).unwrap();
        assert_eq!(
            view["effective"]["compiler_error"],
            "invalid provider tool configuration: empty tool selector"
        );
        assert_eq!(view["effective"], view["unoverridden"]);
        assert_eq!(
            view["override_diagnostic_inventory"]["compiler_error"],
            "no operations matched"
        );
    }

    #[test]
    fn invalid_recommendations_leave_the_override_diagnostic_inventory_available() {
        let mut cfg = cfg();
        cfg.recommended_tools = vec![String::new()];
        cfg.overrides = json!({"demo_one":{"params":{"typo":"Missing parameter."}}});
        let report = projected(&cfg, spec().to_string().as_bytes());
        assert!(report["effective"]["compiler_error"].is_string());
        assert_eq!(report["effective"], report["unoverridden"]);
        assert_eq!(
            report["override_diagnostic_inventory"]["GET /one"]["recommended"],
            false
        );
        assert_eq!(report["overrides"][0]["issues"][0]["problem"], "missing");
    }
    #[test]
    fn frozen_comparison_baselines_pinned_changes_and_guide_only_drift() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let old_raw = serde_json::to_vec(&spec()).unwrap();
        let mut new_spec = spec();
        new_spec["paths"]["/one"]["get"]["description"] = json!("new price conditions");
        let mut old = provider(run, &old_raw);
        old.inputs.push(captured(
            run,
            "https://example.com/guide",
            "help",
            b"old guide",
        ));
        let mut new = provider(run, &serde_json::to_vec(&new_spec).unwrap());
        new.inputs.push(captured(
            run,
            "https://example.com/guide",
            "help",
            b"new guide",
        ));
        let first = compare_provider(run, &new, None).unwrap();
        assert!(first["tool_changes"].is_null());
        assert_eq!(
            first["outcome"],
            "baseline established; current consistency review needed"
        );
        let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
        assert_eq!(
            packet,
            compare_provider(run, &new, Some((run, &old))).unwrap()
        );
        assert!(!packet["tool_changes"].as_array().unwrap().is_empty());
        assert!(
            !packet["sources"][1]["comparison"]["changes"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        old.inputs[0].hash = None;
        assert!(compare_provider(run, &new, Some((run, &old))).unwrap()["tool_changes"].is_null());
        new.asset = Some(captured(run, "pinned.json", "committed asset", &old_raw));
        new.evidence = Some(Evidence {
            intent: Intent::VendorCopy,
            guidance: "guide".into(),
            sources: vec![],
        });
        let pinned = compare_provider(run, &new, None).unwrap();
        assert_eq!(pinned["tool_basis"], "committed full-copy asset");
        assert!(!pinned["tool_changes"].as_array().unwrap().is_empty());
    }
    #[test]
    fn new_or_recovered_authorities_need_baseline_review_without_claiming_drift() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let raw = serde_json::to_vec(&spec()).unwrap();
        for (purpose, authored) in [("help", false), ("custom authority", false), ("help", true)] {
            let mut old = provider(run, &raw);
            if authored {
                old.asset = Some(captured(run, "authored.json", "committed asset", &raw));
                old.evidence = Some(Evidence {
                    intent: Intent::Authored,
                    guidance: "guide".into(),
                    sources: vec![],
                });
            }
            let baseline = if authored {
                "authored baseline established; manual consistency review needed"
            } else {
                "baseline established; current consistency review needed"
            };
            let unchanged = if authored {
                "authored no upstream evidence change"
            } else {
                "no upstream evidence change"
            };
            let changed_outcome = if authored {
                "authored comparison ready; human review pending"
            } else {
                "comparison ready; human review pending"
            };
            let mut new = old.clone();
            let guide = captured(run, "https://example.com/guide", purpose, b"guide");
            new.inputs.push(guide.clone());
            for recovered in [false, true] {
                if recovered {
                    let mut failed = guide.clone();
                    failed.hash = None;
                    failed.outcome = "source unavailable".into();
                    old.inputs.push(failed);
                }
                let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
                assert_eq!(packet["outcome"], baseline);
                assert!(packet["tool_changes"].as_array().unwrap().is_empty());
                assert!(packet["sources"][1]["comparison"]["changes"].is_null());
            }
            assert_eq!(
                compare_provider(run, &new, Some((run, &new))).unwrap()["outcome"],
                unchanged
            );
            let mut changed = new.clone();
            let mut changed_spec = spec();
            changed_spec["paths"]["/one"]["get"]["description"] = json!("changed conditions");
            changed.inputs[0] = captured(
                run,
                &new.inputs[0].source,
                "schema",
                &serde_json::to_vec(&changed_spec).unwrap(),
            );
            assert_eq!(
                compare_provider(run, &changed, Some((run, &old))).unwrap()["outcome"],
                changed_outcome
            );
        }
        let old = provider(run, &raw);
        let mut local_only = old.clone();
        local_only.inputs.push(captured(
            run,
            "guide.md",
            "maintenance guidance",
            b"new local guidance",
        ));
        local_only.inputs.push(captured(
            run,
            "provider.toml",
            "provider TOML",
            b"new local configuration",
        ));
        assert_eq!(
            compare_provider(run, &local_only, Some((run, &old))).unwrap()["outcome"],
            "no upstream evidence change"
        );
        let removed_local = compare_provider(run, &old, Some((run, &local_only))).unwrap();
        assert_eq!(removed_local["outcome"], "no upstream evidence change");
        assert_eq!(
            removed_local["removed_sources"].as_array().unwrap().len(),
            2
        );
        let mut remote = old.clone();
        remote.inputs.push(captured(
            run,
            "https://example.com/guide",
            "help",
            b"upstream guide",
        ));
        let removed_remote = compare_provider(run, &old, Some((run, &remote))).unwrap();
        assert_eq!(
            removed_remote["outcome"],
            "comparison ready; human review pending"
        );
        assert_eq!(
            removed_remote["removed_sources"].as_array().unwrap().len(),
            1
        );
    }
    #[test]
    fn recovered_pricing_needs_baseline_review_but_unavailable_pricing_stays_advisory() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let raw = serde_json::to_vec(&spec()).unwrap();
        let mut old = provider(run, &raw);
        let mut new = old.clone();
        let prices = captured(
            run,
            "https://example.com/prices",
            "pricing",
            br#"{"price":1}"#,
        );
        new.pricing.push(prices.clone());
        for history in ["absent", "failed", "missing blob"] {
            old.pricing.clear();
            if history != "absent" {
                let mut prior = prices.clone();
                prior.hash = if history == "failed" {
                    None
                } else {
                    Some("0".repeat(64))
                };
                prior.outcome = "source unavailable".into();
                old.pricing.push(prior);
            }
            let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
            assert_eq!(
                packet["outcome"], "baseline established; current consistency review needed",
                "{history}"
            );
            assert_eq!(packet["pricing"]["evidence"][0]["captured"], true);
        }
        assert_eq!(
            compare_provider(run, &new, Some((run, &new))).unwrap()["outcome"],
            "no upstream evidence change"
        );
        let mut unavailable = new.clone();
        unavailable.pricing[0].hash = None;
        unavailable.pricing[0].outcome = "source unavailable".into();
        assert_eq!(
            compare_provider(run, &unavailable, Some((run, &new))).unwrap()["outcome"],
            "no upstream evidence change"
        );
        // Authored providers use the same evidence classification with manual review.
        old.pricing.clear();
        for provider in [&mut old, &mut new] {
            provider.asset = Some(captured(run, "authored.json", "committed asset", &raw));
            provider.evidence = Some(Evidence {
                intent: Intent::Authored,
                guidance: "guide".into(),
                sources: vec![],
            });
        }
        assert_eq!(
            compare_provider(run, &new, Some((run, &old))).unwrap()["outcome"],
            "authored baseline established; manual consistency review needed"
        );
    }
    #[test]
    fn mixed_pricing_evidence_preserves_change_baseline_and_unavailable_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let raw = serde_json::to_vec(&spec()).unwrap();
        let mut old = provider(run, &raw);
        old.pricing.push(captured(
            run,
            "https://example.com/prices",
            "pricing",
            br#"{"price":1}"#,
        ));
        let mut new = old.clone();
        new.pricing[0].hash = Some(store(run, br#"{"price":2}"#).unwrap());
        new.pricing.push(captured(
            run,
            "https://example.com/new-prices",
            "pricing",
            br#"{"price":3}"#,
        ));
        let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
        assert_eq!(packet["outcome"], "comparison ready; human review pending");
        assert_eq!(
            packet["pricing"]["evidence"][0]["comparison"]["changes"],
            json!([{"pointer":"/price","before":1,"after":2,"kind":"changed"}])
        );
        assert_eq!(packet["pricing"]["evidence"][1]["captured"], true);

        new.pricing[0] = old.pricing[0].clone();
        assert_eq!(
            compare_provider(run, &new, Some((run, &old))).unwrap()["outcome"],
            "baseline established; current consistency review needed"
        );
        new.pricing[1].hash = None;
        new.pricing[1].outcome = "source unavailable".into();
        let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
        assert_eq!(packet["outcome"], "no upstream evidence change");
        assert_eq!(packet["pricing"]["evidence"][1]["captured"], false);

        new.pricing.remove(0);
        let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
        assert_eq!(packet["outcome"], "comparison ready; human review pending");
        assert_eq!(
            packet["pricing"]["relocation"]["removed_sources"][0]["source"],
            "https://example.com/prices"
        );
    }
    #[test]
    fn unchanged_second_capture_is_not_review_ready() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("new");
        let prior = dir.path().join("old");
        std::fs::create_dir(&run).unwrap();
        std::fs::create_dir(&prior).unwrap();
        let raw = serde_json::to_vec(&spec()).unwrap();
        for root in [&run, &prior] {
            let mut provider = provider(root, &raw);
            if *root == run {
                provider.config.as_mut().unwrap().prefix = Some("local".into());
            }
            if *root == prior {
                provider.inputs[0].response = Some(ResponseMeta {
                    etag: Some("\"v1\"".into()),
                    last_modified: None,
                    date: None,
                });
            }
            let report = Run {
                format: 1,
                version: "test".into(),
                tool_hash: "test".into(),
                baseline: "test".into(),
                dirty: String::new(),
                network: json!({}),
                metadata: captured(root, "metadata", "test", b"frozen metadata"),
                selected: BTreeMap::new(),
                providers: vec![provider],
            };
            std::fs::write(
                root.join("capture.json"),
                serde_json::to_vec(&report).unwrap(),
            )
            .unwrap();
        }
        review(&run, Some(&prior)).unwrap();
        let summary: Value =
            serde_json::from_slice(&std::fs::read(run.join("review.json")).unwrap()).unwrap();
        assert_eq!(
            summary["providers"][0]["outcome"],
            "no upstream evidence change"
        );
        let packet: Value =
            serde_json::from_slice(&std::fs::read(run.join("review-0.json")).unwrap()).unwrap();
        assert!(
            !packet["runtime_changes"].as_array().unwrap().is_empty(),
            "local config differences stay visible without becoming upstream drift"
        );
        let packet: Value =
            serde_json::from_slice(&std::fs::read(run.join("review-0.json")).unwrap()).unwrap();
        assert_eq!(
            packet["sources"][0]["comparison"]["previous_response"]["etag"],
            "\"v1\""
        );
    }
    #[test]
    fn replay_packets_keep_failed_siblings_and_are_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let mut valid = provider(run, &serde_json::to_vec(&spec()).unwrap());
        valid.pricing = vec![captured(
            run,
            "https://example.com/pricing",
            "pricing",
            b"{\"resources\":[{\"maxAmountRequired\":\"10000\"}]}",
        )];
        let mut failed = valid.clone();
        failed.id = "failed".into();
        failed.inputs[0].hash = None;
        failed.inputs[0].outcome = "source unavailable".into();
        let report = Run {
            format: 1,
            version: "test".into(),
            tool_hash: "test".into(),
            baseline: "test".into(),
            dirty: String::new(),
            network: json!({}),
            metadata: captured(run, "metadata", "test", b"frozen metadata"),
            selected: BTreeMap::new(),
            providers: vec![failed, valid],
        };
        std::fs::write(
            run.join("capture.json"),
            serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
        review(run, None).unwrap();
        let first = std::fs::read(run.join("review.json")).unwrap();
        let packet = std::fs::read(run.join("review-1.json")).unwrap();
        review(run, None).unwrap();
        assert_eq!(first, std::fs::read(run.join("review.json")).unwrap());
        assert_eq!(packet, std::fs::read(run.join("review-1.json")).unwrap());
        let summary: Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(summary["attempted"], 2);
        assert_eq!(summary["accepted"], 0);
        assert_eq!(summary["providers"][0]["outcome"], "source unavailable");
        assert_eq!(
            summary["providers"][1]["outcome"],
            "baseline established; current consistency review needed"
        );
    }
    #[test]
    fn multiple_schema_projections_and_removed_authority_are_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let raw = serde_json::to_vec(&spec()).unwrap();
        let mut old = provider(run, &raw);
        old.inputs.push(captured(
            run,
            "https://example.com/registry",
            "registry",
            b"old registry",
        ));
        let mut new = provider(run, &raw);
        let mut second = spec();
        second["paths"] = json!({"/second":{"post":{"responses":{}}}});
        new.inputs.push(captured(
            run,
            "https://example.com/second.json",
            "schema",
            &serde_json::to_vec(&second).unwrap(),
        ));
        new.asset = Some(captured(run, "authored.json", "committed asset", &raw));
        let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
        assert_eq!(
            packet["removed_sources"][0]["source"],
            "https://example.com/registry"
        );
        assert!(
            packet["sources"][0]["projection"]["operations"]
                .get("GET /one")
                .is_some()
        );
        assert!(
            packet["sources"][1]["projection"]["operations"]
                .get("POST /second")
                .is_some()
        );
        assert!(packet["upstream"].is_null());
        assert!(packet["tool_changes"].is_null());
        new.inputs.truncate(1);
        new.inputs[0].hash = None;
        assert!(compare_provider(run, &new, Some((run, &old))).unwrap()["tool_changes"].is_null());
    }
    #[test]
    fn catalog_pricing_coverage_and_signals_are_advisory() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let mut schema = spec();
        schema["paths"]["/one"]["get"]["x-payment-info"] =
            json!({"amount":"0.01","currency":"USD"});
        let raw = serde_json::to_vec(&schema).unwrap();
        let mut cfg = cfg();
        cfg.pricing = Some(Config::catalog_pricing("x-payment-info").unwrap());
        let mut new = provider(run, &raw);
        new.config = Some(cfg.clone());
        let packet = compare_provider(run, &new, None).unwrap();
        assert_eq!(packet["pricing"]["catalog_key"], "x-payment-info");
        assert_eq!(
            packet["runtime"]["pricing"]["pricing_metadata_operations"],
            1
        );
        assert_eq!(packet["runtime"]["pricing"]["total_operations"], 1);
        assert_eq!(packet["pricing"]["relocation"]["catalog_key_absent"], false);
        assert_eq!(
            packet["pricing"]["signals"]["sources"][0]["pointers"],
            json!(["/paths/~1one/get/x-payment-info"])
        );
        // A configured key that no longer appears is a relocation candidate, not
        // proof that the operation is free.
        let mut moved = cfg;
        moved.pricing = Some(Config::catalog_pricing("x-new-price").unwrap());
        new.config = Some(moved);
        let relocated = compare_provider(run, &new, None).unwrap();
        assert_eq!(
            relocated["runtime"]["pricing"]["pricing_metadata_operations"],
            0
        );
        assert_eq!(
            relocated["pricing"]["relocation"]["catalog_key_absent"],
            true
        );
        assert!(
            relocated["pricing"]["signals"]["sources"][0]["pointers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|pointer| pointer.as_str().unwrap().contains("x-payment-info"))
        );
    }

    #[test]
    fn repeated_absent_catalog_key_does_not_create_upstream_drift() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let raw = serde_json::to_vec(&spec()).unwrap();
        for authored in [false, true] {
            let mut previous = provider(run, &raw);
            previous.config.as_mut().unwrap().pricing =
                Some(Config::catalog_pricing("x-payment-info").unwrap());
            if authored {
                previous.asset = Some(captured(run, "authored.json", "committed asset", &raw));
                previous.evidence = Some(Evidence {
                    intent: Intent::Authored,
                    guidance: "guide".into(),
                    sources: vec![],
                });
            }
            // An absent configured key remains useful advice on every capture,
            // but identical evidence is unchanged regardless of asset ownership.
            let current = previous.clone();
            let packet = compare_provider(run, &current, Some((run, &previous))).unwrap();
            assert_eq!(packet["pricing"]["relocation"]["catalog_key_absent"], true);
            assert_eq!(packet["pricing"]["relocation"]["source_changed"], false);
            assert_eq!(
                packet["outcome"],
                if authored {
                    "authored no upstream evidence change"
                } else {
                    "no upstream evidence change"
                }
            );
            // Actual loss of metadata is still a historical source-body change.
            let mut priced_schema = spec();
            priced_schema["paths"]["/one"]["get"]["x-payment-info"] =
                json!({"amount":"0.01","currency":"USD"});
            previous.inputs[0] = captured(
                run,
                "https://example.com/openapi.json",
                "schema",
                &serde_json::to_vec(&priced_schema).unwrap(),
            );
            let changed = compare_provider(run, &current, Some((run, &previous))).unwrap();
            assert_eq!(
                changed["outcome"],
                if authored {
                    "authored comparison ready; human review pending"
                } else {
                    "comparison ready; human review pending"
                }
            );
        }
    }

    #[tokio::test]
    async fn external_pricing_source_relocation_diff_and_corrupt_bytes_stay_advisory() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let resolve = |source: &str| {
            let toml = format!(
                "spec='https://example.com/openapi.json'\nprefix='demo'\n[pricing]\nsource='{source}'\nformat='x402-resources'\n"
            );
            x402_treazury::config::resolve(toml::from_str(&toml).unwrap(), Path::new("demo.toml"))
        };
        let prior_cfg = resolve("https://example.com/pricing")
            .await
            .unwrap()
            .settings;
        let cfg = resolve("https://example.com/pricing-new")
            .await
            .unwrap()
            .settings;
        let raw = serde_json::to_vec(&spec()).unwrap();
        let mut prior = provider(run, &raw);
        prior.config = Some(prior_cfg);
        prior.pricing = vec![captured(
            run,
            "https://example.com/pricing",
            "pricing",
            b"{\"x402Version\":2,\"resources\":[{\"maxAmountRequired\":\"10000\"}]}",
        )];
        let mut new = provider(run, &raw);
        new.config = Some(cfg);
        new.pricing = vec![captured(
            run,
            "https://example.com/pricing-new",
            "pricing",
            b"{\"x402Version\":2,\"resources\":[{\"maxAmountRequired\":\"20000\"}]}",
        )];
        let packet = compare_provider(run, &new, Some((run, &prior))).unwrap();
        assert_eq!(
            packet["pricing"]["relocation"]["previous_external_source"],
            "https://example.com/pricing"
        );
        assert_eq!(packet["pricing"]["relocation"]["source_changed"], true);
        assert_eq!(
            packet["pricing"]["relocation"]["removed_sources"][0]["source"],
            "https://example.com/pricing"
        );
        assert_eq!(packet["pricing"]["evidence"][0]["captured"], true);
        assert_eq!(
            packet["pricing"]["evidence"][0]["shape"],
            json!(["resources", "x402Version"])
        );
        // The configured document's own bytes are compared when its URL is stable.
        let mut same = new.clone();
        same.config = Some(
            resolve("https://example.com/pricing")
                .await
                .unwrap()
                .settings,
        );
        same.pricing[0].source = "https://example.com/pricing".into();
        same.pricing[0].hash = Some(
            store(
                run,
                b"{\"x402Version\":2,\"resources\":[{\"maxAmountRequired\":\"30000\"}]}",
            )
            .unwrap(),
        );
        let packet = compare_provider(run, &same, Some((run, &prior))).unwrap();
        assert_eq!(packet["pricing"]["relocation"]["source_changed"], false);
        assert!(
            !packet["pricing"]["evidence"][0]["comparison"]["changes"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        // A missing or corrupt pricing blob must not hide the rest of the packet.
        for corrupt in [false, true] {
            let digest = store(run, b"{\"x402Version\":2,\"resources\":[]}").unwrap();
            if corrupt {
                std::fs::write(run.join(&digest), "corrupt").unwrap();
            } else {
                std::fs::remove_file(run.join(&digest)).unwrap();
            }
            same.pricing[0].hash = Some(digest);
            let packet = compare_provider(run, &same, Some((run, &prior))).unwrap();
            assert_eq!(
                packet["pricing"]["evidence"][0]["outcome"],
                "captured bytes unavailable"
            );
            assert!(packet["runtime"]["effective"].is_object());
        }
    }
    #[test]
    fn pricing_signal_pointers_escape_and_bound() {
        let (pointers, truncated) = signal_pointers(&json!({"a/~price":{"cost":1}}));
        assert!(pointers.contains(&"/a~1~0price".to_string()));
        assert!(!truncated);
        let mut keys = serde_json::Map::new();
        for index in 0..PRICING_SIGNAL_LIMIT + 5 {
            keys.insert(format!("cost{index}"), json!(1));
        }
        let (pointers, truncated) = signal_pointers(&Value::Object(keys));
        assert_eq!(pointers.len(), PRICING_SIGNAL_LIMIT);
        assert!(truncated);
    }

    #[test]
    fn failed_prior_capture_uses_complete_pinned_raw_basis() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let original = spec();
        let raw = serde_json::to_vec(&original).unwrap();
        let mut old = provider(run, &raw);
        old.inputs[0].hash = None;
        let mut changed = original.clone();
        changed["paths"]["/one"]["get"]["responses"] =
            json!({"200":{"description":"new response authority"}});
        let mut new = provider(run, &serde_json::to_vec(&changed).unwrap());
        new.asset = Some(captured(run, "pinned.json", "committed asset", &raw));
        new.evidence = Some(Evidence {
            intent: Intent::VendorCopy,
            guidance: "guide".into(),
            sources: vec![],
        });
        let packet = compare_provider(run, &new, Some((run, &old))).unwrap();
        assert_eq!(
            packet["sources"][0]["comparison"]["basis"],
            "committed full-copy asset"
        );
        assert!(
            !packet["sources"][0]["comparison"]["changes"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            diff(
                &packet["runtime"]["effective"],
                &packet["upstream"]["effective"]
            )
            .is_empty()
        );
    }
    #[test]
    fn missing_or_corrupt_provider_blob_does_not_block_healthy_candidate() {
        for missing in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let run = dir.path();
            std::fs::write(
                run.join("unrelated-evidence.txt"),
                b"preserve unrelated evidence",
            )
            .unwrap();
            let raw = serde_json::to_vec(&spec()).unwrap();
            let mut healthy = provider(run, &raw);
            healthy.asset = Some(captured(
                run,
                "asset.json",
                "committed asset",
                br#"{"openapi":"3.0.0","paths":{},"x-committed":"older"}"#,
            ));
            healthy.evidence = Some(Evidence {
                intent: Intent::VendorCopy,
                guidance: "guide".into(),
                sources: vec![],
            });
            let mut bad = healthy.clone();
            bad.id = "corrupt".into();
            bad.inputs.push(captured(
                run,
                "https://example.com/bad-guide",
                "help",
                b"corrupt only this provider",
            ));
            let blob = run.join(bad.inputs.last().unwrap().hash.as_ref().unwrap());
            if missing {
                std::fs::remove_file(blob).unwrap();
            } else {
                std::fs::write(blob, "corrupt").unwrap();
            }
            let report = Run {
                format: 1,
                version: "test".into(),
                tool_hash: "test".into(),
                baseline: "test".into(),
                dirty: String::new(),
                network: json!({}),
                metadata: captured(run, "metadata", "test", b"valid metadata"),
                selected: BTreeMap::new(),
                providers: vec![bad, healthy],
            };
            std::fs::write(
                run.join("capture.json"),
                serde_json::to_vec(&report).unwrap(),
            )
            .unwrap();
            review(run, None).unwrap();
            let summary: Value =
                serde_json::from_slice(&std::fs::read(run.join("review.json")).unwrap()).unwrap();
            assert_eq!(summary["attempted"], 2);
            assert_eq!(
                summary["providers"][0]["outcome"],
                "review unavailable: input validation or candidate staging failed"
            );
            assert_eq!(
                summary["providers"][1]["outcome"],
                "candidate ready; human review pending"
            );
            assert!(!run.join("candidate-0.json").exists());
            assert_eq!(
                std::fs::read(run.join("unrelated-evidence.txt")).unwrap(),
                b"preserve unrelated evidence"
            );
            assert_eq!(std::fs::read(run.join("candidate-1.json")).unwrap(), raw);
            // A corrupt old sibling must remain inside the same provider boundary.
            let prior = run.join("prior");
            std::fs::create_dir(&prior).unwrap();
            let mut prior_report = report;
            prior_report.metadata = captured(&prior, "metadata", "test", b"valid metadata");
            prior_report.providers = vec![prior_report.providers.remove(0)];
            std::fs::write(
                prior.join("capture.json"),
                serde_json::to_vec(&prior_report).unwrap(),
            )
            .unwrap();
            store(run, b"corrupt only this provider").unwrap();
            review(run, None).unwrap();
            review(run, Some(&prior)).unwrap();
            let prior_summary: Value =
                serde_json::from_slice(&std::fs::read(run.join("review.json")).unwrap()).unwrap();
            assert_eq!(
                prior_summary["providers"][0]["outcome"],
                "review unavailable: input validation or candidate staging failed"
            );
            assert_eq!(
                prior_summary["providers"][1]["outcome"],
                "candidate ready; human review pending"
            );
            assert!(!run.join("candidate-0.json").exists());
            assert_eq!(
                std::fs::read(run.join("unrelated-evidence.txt")).unwrap(),
                b"preserve unrelated evidence"
            );
            assert_eq!(std::fs::read(run.join("candidate-1.json")).unwrap(), raw);
        }
    }

    #[test]
    fn rejected_base_url_credentials_are_redacted_in_config_and_source_check() {
        let cfg = Config {
            spec: "schema.json".into(),
            base_url: Some("https://user:SECRET_TOKEN@api.example.com".into()),
            ..Default::default()
        };
        let (sanitized, rejected) = sanitize_config_urls(&cfg).unwrap();
        assert!(rejected);
        assert!(sanitized["base_url"].is_null());
        assert!(!sanitized.to_string().contains("SECRET_TOKEN"));

        let spec = json!({
            "paths": {
                "/read": {
                    "get": {
                        "x-url": "https://api.example.com/read?token=SECRET_REQ"
                    }
                }
            }
        });
        let cfg_with_ext = Config {
            spec: "schema.json".into(),
            base_url: Some("https://api.example.com".into()),
            operation_url_extension: Some("x-url".into()),
            ..Default::default()
        };
        let tools = catalog::build_tools(&cfg_with_ext, &spec, "test").unwrap();
        let redacted = redact_tool(&tools[0]);
        assert!(redacted.request_url.is_none());
        assert!(
            !serde_json::to_string(&*redacted)
                .unwrap()
                .contains("SECRET_REQ")
        );
    }
}
