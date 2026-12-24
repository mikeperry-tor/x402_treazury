//! Derive discovery identities from actual prepared origins, never copied tokens.
use super::audit::{Identities, Identity};
use crate::{files, manifest::Manifest};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeSet;
use x402_treazury::network::{IsolationId, NetworkContext, NetworkPolicy};
use x402_treazury::rotation::store;
#[path = "identities_managed.rs"]
mod managed;
#[cfg(test)]
pub use managed::managed_map;
/// One mode decision for current sessions and archived interval re-audits.
/// Frozen catalogs do not fabricate successful discovery observations.
pub fn for_interval(
    m: &Manifest,
    snapshot: &Value,
    state: &std::path::Path,
    lookup: impl Fn(&str) -> Option<String>,
    payments: &[Value],
    fetched: bool,
) -> Result<Identities> {
    for_interval_status(
        m,
        snapshot,
        &store::status(
            state,
            x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&m.treasury_id),
        )?,
        lookup,
        payments,
        fetched,
    )
}
pub(super) fn for_interval_status(
    m: &Manifest,
    snapshot: &Value,
    status: &store::Status,
    lookup: impl Fn(&str) -> Option<String>,
    payments: &[Value],
    fetched: bool,
) -> Result<Identities> {
    if m.start.pools.is_empty() {
        ensure!(
            payments.is_empty(),
            "unsigned Tor interval cannot include payment attempts"
        );
        unsigned_map_catalogs(m, snapshot, status, fetched)
    } else {
        managed::managed_map_inner(m, snapshot, status, lookup, payments, fetched)
    }
}
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
enum IdentityKey {
    Treasury,
    Discovery(String),
    Evm(String, String),
}
impl IdentityKey {
    fn label(&self) -> String {
        match self {
            Self::Treasury => "treasury".into(),
            Self::Discovery(origin) => format!("discovery_{}", files::hash(origin)),
            Self::Evm(pool, id) => format!("evm_{pool}_{id}"),
        }
    }
    fn kind(&self) -> &'static str {
        match self {
            Self::Treasury => "treasury",
            Self::Discovery(_) => "discovery",
            Self::Evm(..) => "evm",
        }
    }
}
type IdentityMap = std::collections::BTreeMap<IdentityKey, Identity>;
fn export(map: IdentityMap) -> Result<Identities> {
    let mut result = Identities::new();
    for (key, value) in map {
        ensure!(
            result.insert(key.label(), value).is_none(),
            "identity label collision"
        );
    }
    Ok(result)
}

fn insert(
    map: &mut IdentityMap,
    context: &NetworkContext,
    key: IdentityKey,
    id: IsolationId,
    targets: BTreeSet<String>,
    permitted: bool,
) -> Result<()> {
    let (user, password) = context.credentials(&id);
    let kind = key.kind();
    if let Some(existing) = map.get_mut(&key) {
        ensure!(
            existing.user == user && existing.password == password && existing.kind == kind,
            "identity credentials changed"
        );
        existing.targets.extend(targets);
        existing.permitted |= permitted;
    } else {
        ensure!(
            !map.values()
                .any(|v| v.user == user && v.password == password),
            "credential alias across identities"
        );
        map.insert(
            key,
            Identity {
                user,
                password,
                kind: kind.into(),
                targets,
                permitted,
                required: false,
                required_targets: BTreeSet::new(),
            },
        );
    }
    Ok(())
}
fn tool_url<'a>(snapshot: &'a Value, tool: &'a Value) -> Result<&'a str> {
    let source = tool["source"].as_str().context("tool source missing")?;
    let field = |name: &str| {
        tool.get(name)
            .filter(|v| !v.is_null())
            .map(|v| v.as_str().context("invalid tool URL"))
            .transpose()
    };
    x402_treazury::catalog::ToolSpec::target_origin(
        snapshot["sources"][source]["base_url"].as_str(),
        tool["path"].as_str(),
        field("request_url")?,
        field("help_url")?,
    )
}

fn discovery_catalogs(m: &Manifest, snapshot: &Value, fetched: bool) -> Result<IdentityMap> {
    let policy: NetworkPolicy =
        x402_treazury::config_io::decode_json(&snapshot["deployment"]["network"])?;
    let context = NetworkContext::new(policy)?;
    let mut result = IdentityMap::new();
    let mut add = |url: &str, required: bool| -> Result<()> {
        let url = reqwest::Url::parse(url)?;
        ensure!(
            ["https", "http"].contains(&url.scheme()),
            "unsupported discovery identity URL"
        );
        let origin = url.origin().ascii_serialization();
        let key = IdentityKey::Discovery(origin.clone());
        let target = format!(
            "{}:{}",
            url.host_str().context("origin host missing")?,
            url.port_or_known_default().context("origin port missing")?
        )
        .to_ascii_lowercase();
        insert(
            &mut result,
            &context,
            key.clone(),
            IsolationId::discovery(&origin)?,
            BTreeSet::from([target]),
            true,
        )?;
        result.get_mut(&key).unwrap().required |= required;
        Ok(())
    };
    for source in snapshot["sources"]
        .as_object()
        .context("prepared sources missing")?
        .values()
    {
        for field in ["spec", "help_url", "base_url"] {
            if let Some(url) = source["settings"][field]
                .as_str()
                .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
            {
                add(url, fetched && field == "spec")?;
            }
        }
    }
    for case in &m.cases {
        let listener = snapshot["inventory"]
            .as_array()
            .context("inventory missing")?
            .iter()
            .find(|i| i["server"] == case.server)
            .context("listener missing")?;
        let tool = listener["tools"]
            .as_array()
            .context("tools missing")?
            .iter()
            .find(|t| t["source"] == case.source && t["name"] == case.tool)
            .context("tool missing")?;
        add(
            tool_url(snapshot, tool)?,
            (case.unsigned || tool["help_url"].is_string())
                && !super::outage::uncached(m, &case.id),
        )?;
    }
    Ok(result)
}

/// Export every durable public address, including retired and replacement slots.
/// In a keyless session their presence is explanatory, never permission to use them.
#[cfg(test)]
pub fn unsigned_map(m: &Manifest, snapshot: &Value, state: &std::path::Path) -> Result<Identities> {
    unsigned_map_catalogs(
        m,
        snapshot,
        &store::status(
            state,
            x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&m.treasury_id),
        )?,
        true,
    )
}
fn unsigned_map_catalogs(
    m: &Manifest,
    snapshot: &Value,
    status: &store::Status,
    fetched: bool,
) -> Result<Identities> {
    let mut result = discovery_catalogs(m, snapshot, fetched)?;
    ensure!(
        status.treasury_id == m.treasury_id,
        "identity export treasury mismatch"
    );
    let policy: NetworkPolicy =
        x402_treazury::config_io::decode_json(&snapshot["deployment"]["network"])?;
    let context = NetworkContext::new(policy)?;
    let mut add = |key, id, targets| insert(&mut result, &context, key, id, targets, false);
    add(
        IdentityKey::Treasury,
        IsolationId::treasury(&status.treasury_id),
        BTreeSet::new(),
    )?;
    for pool in &status.pools {
        for address in &pool.addresses {
            add(
                IdentityKey::Evm(pool.name.clone(), address.id.clone()),
                IsolationId::evm(&address.address)?,
                BTreeSet::new(),
            )?;
        }
    }
    // The keyless child deliberately inherits no endpoint environment. Resolve
    // configured defaults using the same production resolver; custom references
    // that cannot be resolved must not silently become another destination.
    if !snapshot["deployment"]["funding"].is_null() {
        let funding: x402_treazury::rotation::config::FundingConfig =
            x402_treazury::config_io::decode_json(&snapshot["deployment"]["funding"])?;
        for url in funding.base_rpc_urls(|_| None)? {
            let url = reqwest::Url::parse(&url)?;
            let origin = url.origin().ascii_serialization();
            let target = format!(
                "{}:{}",
                url.host_str().context("RPC host missing")?,
                url.port_or_known_default().context("RPC port missing")?
            );
            add(
                IdentityKey::Discovery(origin.clone()),
                IsolationId::discovery(&origin)?,
                BTreeSet::from([target]),
            )?;
        }
    }
    export(result)
}

#[cfg(test)]
pub(super) fn use_lonestar_rates(m: &mut Manifest, snapshot: &mut Value) {
    use serde_json::json;
    use x402_treazury::catalog;
    let settings: catalog::Config =
        toml::from_str(include_str!("../../../../providers/lonestar.toml")).unwrap();
    let document = serde_json::from_str(include_str!(
        "../../../fixtures/lonestar_unified_openapi.json"
    ))
    .unwrap();
    let rates = catalog::build_tools(&settings, &document, "lonestar")
        .unwrap()
        .into_iter()
        .find(|t| t.name == "lonestar_rates")
        .unwrap();
    m.cases[0].tool = rates.name.clone();
    snapshot["sources"]["api"] = json!({"settings":settings,"base_url":settings.base_url});
    snapshot["inventory"][0]["tools"][0] = json!(x402_treazury::deployment::InventoryTool {
        source: "api".into(),
        recommended: false,
        tool: rates,
    });
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn frozen_catalogs_keep_destination_permissions_without_fabricating_discovery_samples() {
        let mut m = crate::tests::manifest();
        let snapshot = json!({"deployment":{"network":{"mode":"tor","socks_endpoint":"127.0.0.1:19050","isolation_namespace":"test","socks_auth":"tor_extended"}},
            "sources":{"api":{"settings":{"spec":"https://spec.test/openapi.json","help_url":"https://help.test/llms.txt"}}},
            "inventory":[{"server":"main","tools":[{"source":"api","name":"api_read","help_url":"https://help.test/llms.txt","request_url":"https://unused.test/"}]}]});
        let fresh = discovery_catalogs(&m, &snapshot, true).unwrap();
        assert_eq!(fresh.len(), 2);
        let frozen = discovery_catalogs(&m, &snapshot, false).unwrap();
        for (name, before) in &fresh {
            let after = &frozen[name];
            assert_eq!(before.user, after.user);
            assert_eq!(before.password, after.password);
            assert_eq!(before.targets, after.targets);
            assert!(after.permitted);
            if before.targets.contains("spec.test:443") {
                assert!(before.required);
                assert!(!after.required);
            } else {
                assert!(after.required);
            }
        }
        m.cases.clear();
        assert!(
            discovery_catalogs(&m, &snapshot, false)
                .unwrap()
                .values()
                .all(|id| !id.required)
        );
    }
}
