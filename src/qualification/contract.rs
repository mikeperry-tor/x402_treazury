//! Shared admission rules for planning, preparation and the bound child.
use crate::{
    deployment::{ListenerConfig, MetaConfig},
    network::{Mode, SocksEndpoint},
    rotation::assignment::Resolution,
    server::host::HostPolicy,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, net::SocketAddr, path::PathBuf};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub mode: StartMode,
    pub pools: Vec<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartMode {
    TreasuryOnly,
    FundedPools,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    pub tor_mode: TorMode,
    pub tor_binary: Option<PathBuf>,
    pub confinement: Confinement,
    pub require_isolation_evidence: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TorMode {
    Owned,
    External,
    Direct,
}
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confinement {
    MacosSandbox,
    None,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub total_test_budget_usdc: String,
    pub new_funding_jobs: u32,
    pub max_in_flight: usize,
    pub run_seconds: u64,
    pub phase_seconds: u64,
    pub call_seconds: u64,
    pub cleanup_seconds: u64,
    pub result_bytes: usize,
    /// Explicit experiment settling interval after connected batches, including the last.
    #[serde(default)]
    pub post_batch_wait_ms: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub execution: CatalogMode,
    pub record_live_discovery: bool,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogMode {
    Frozen,
    Live,
}

pub struct QualificationInputs {
    pub treasury_id: String,
    pub start: Start,
    pub network: Network,
    pub limits: Limits,
    pub catalog: Catalog,
    pub unsigned: bool,
    pub outage: bool,
    pub confined: bool,
}

pub fn result_limit(bytes: usize) -> Result<()> {
    ensure!(
        (1..=super::LIMIT).contains(&bytes),
        "result_bytes must be 1..{}",
        super::LIMIT
    );
    Ok(())
}

pub(super) fn all_unsigned(manifest: &serde_json::Value) -> Result<bool> {
    let cases = manifest["cases"].as_array().context("missing cases")?;
    ensure!(!cases.is_empty(), "qualification requires cases");
    Ok(cases.iter().all(|c| c["unsigned"] == true))
}

#[test]
fn empty_cases_cannot_establish_unsigned_authority() {
    assert!(all_unsigned(&serde_json::json!({"cases":[]})).is_err());
}

impl QualificationInputs {
    pub(super) fn from_binding(
        manifest: &serde_json::Value,
        managed: bool,
        confined: bool,
    ) -> Result<Self> {
        let start: Start = crate::config_io::decode_json(&manifest["start"])?;
        ensure!(
            managed != start.pools.is_empty(),
            "qualification child mode differs from reviewed pools"
        );
        Ok(Self {
            treasury_id: crate::config_io::decode_json(&manifest["treasury_id"])?,
            start,
            network: crate::config_io::decode_json(&manifest["network"])?,
            limits: crate::config_io::decode_json(&manifest["limits"])?,
            catalog: crate::config_io::decode_json(&manifest["catalog"])?,
            unsigned: all_unsigned(manifest)?,
            outage: manifest["phases"]
                .as_array()
                .context("missing phases")?
                .iter()
                .any(|p| p["scenario"]["kind"] == "tor_outage"),
            confined,
        })
    }
    pub fn validate_mode(&self) -> Result<()> {
        result_limit(self.limits.result_bytes)?;
        ensure!(
            matches!(self.catalog.execution, CatalogMode::Frozen),
            "catalog runner requires frozen execution"
        );
        let owned = self.network.tor_mode == TorMode::Owned;
        ensure!(
            self.confined == owned
                && (self.network.confinement == Confinement::MacosSandbox) == owned
                && self.network.require_isolation_evidence == owned,
            "owned Tor qualification requires the supervised confined command and isolation evidence"
        );
        ensure!(
            !self.start.pools.is_empty() || self.unsigned,
            "paid qualification requires managed pools"
        );
        ensure!(
            !self.outage || (owned && self.start.pools.is_empty() && self.unsigned),
            "Tor outage requires owned Tor and a separate keyless deployment with no managed wallets"
        );
        Ok(())
    }
}

pub fn owned_socks(endpoint: Option<&SocksEndpoint>) -> Result<SocketAddr> {
    let endpoint = endpoint.context("SOCKS endpoint missing")?;
    let address: SocketAddr = endpoint
        .to_string()
        .parse()
        .context("owned Tor qualification requires a literal TCP SOCKS endpoint")?;
    ensure!(
        address.ip().is_loopback() && address.port() != 0,
        "owned Tor qualification requires a loopback SOCKS endpoint"
    );
    Ok(address)
}

pub struct QualificationContract;
impl QualificationContract {
    pub fn validate(
        config: &MetaConfig,
        resolved: &Resolution,
        inputs: &QualificationInputs,
    ) -> Result<()> {
        let policy = ResolvedDeployment {
            network: PinnedNetwork {
                mode: config.network.mode.clone(),
                socks_endpoint: config.network.socks_endpoint.clone(),
            },
            treasury: config.treasury.clone(),
            funding: config.funding.clone(),
            relay_fallback: config.relay_fallback.clone(),
            wallet_bootstrap: config.wallet_bootstrap.clone(),
            servers: config.servers.clone(),
            resolved_wallets: resolved
                .wallets
                .iter()
                .map(|(name, w)| {
                    (
                        name.clone(),
                        if w.managed() {
                            Profile::ZcashRotation
                        } else {
                            Profile::Static
                        },
                    )
                })
                .collect(),
        };
        Self::check(&policy, inputs)
    }

    fn check(config: &ResolvedDeployment, inputs: &QualificationInputs) -> Result<()> {
        inputs.validate_mode()?;
        ensure!(
            config.wallet_bootstrap.is_none(),
            "omit wallet_bootstrap from qualification deployments"
        );
        ensure!(
            (config.network.mode == Mode::Tor) == (inputs.network.tor_mode != TorMode::Direct),
            "manifest/deployment network modes differ"
        );
        let owned = (inputs.network.tor_mode == TorMode::Owned)
            .then(|| owned_socks(config.network.socks_endpoint.as_ref()))
            .transpose()?;
        let managed = !inputs.start.pools.is_empty();
        ensure!(
            config
                .resolved_wallets
                .values()
                .all(|p| matches!(p, Profile::ZcashRotation) == managed),
            "qualification cannot mix static and managed profiles. Keyless deployments require no managed wallets"
        );
        ensure!(
            inputs
                .start
                .pools
                .iter()
                .all(|p| config.resolved_wallets.contains_key(p)),
            "unknown managed pool"
        );
        validate_listeners(&config.servers, owned)?;
        if managed {
            validate_managed(config, inputs)?;
        } else {
            ensure!(
                inputs.unsigned && !config.funding.as_ref().is_some_and(|f| f.auto_fund),
                "unsigned preparation refuses payments/automatic funding"
            );
        }
        Ok(())
    }
}

pub fn confinement_ports(socks: u16, listeners: impl IntoIterator<Item = u16>) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for port in std::iter::once(socks).chain(listeners) {
        ensure!(port != 0, "confinement ports must be nonzero");
        ensure!(
            seen.insert(port),
            "confinement SOCKS/MCP ports must be distinct"
        );
    }
    Ok(())
}

pub fn validate_endpoint_policy(servers: &BTreeMap<String, ListenerConfig>) -> Result<()> {
    ensure!(
        servers
            .values()
            .all(|server| !crate::discovery::policy::EndpointPolicy::from(server).any()),
        "qualification refuses provider management and raw URL calls"
    );
    Ok(())
}

fn validate_listeners(
    servers: &BTreeMap<String, ListenerConfig>,
    socks: Option<SocketAddr>,
) -> Result<()> {
    validate_endpoint_policy(servers)?;
    ensure!(!servers.is_empty(), "missing servers");
    if let Some(socks) = socks {
        confinement_ports(socks.port(), servers.values().map(|s| s.listen.port()))?;
    }
    for server in servers.values() {
        ensure!(
            server.auth,
            "live qualification requires authenticated listeners"
        );
        ensure!(
            server.swap_control.is_none(),
            "omit swap_control from qualification listeners"
        );
        let listen = server.listen;
        ensure!(
            listen.ip().is_loopback() && listen.port() != 0,
            "prepared listeners require fixed literal loopback addresses"
        );
        ensure!(
            HostPolicy::new(server.allowed_hosts.clone(), server.disable_host_check)?
                .allows_address(listen),
            "listener Host policy excludes the runner's numeric loopback address"
        );
    }
    Ok(())
}

fn validate_managed(config: &ResolvedDeployment, inputs: &QualificationInputs) -> Result<()> {
    ensure!(
        !config
            .relay_fallback
            .as_ref()
            .is_some_and(|p| p.provider_metadata && p.has_method("GET")),
        "managed qualification with GET relays requires relay_fallback.provider_metadata=false"
    );
    let treasury = config
        .treasury
        .as_ref()
        .context("managed treasury missing")?;
    let funding = config.funding.as_ref().context("managed funding missing")?;
    ensure!(
        treasury.id == inputs.treasury_id,
        "treasury UUID does not match deployment"
    );
    ensure!(
        funding.confidentiality == "public",
        "managed qualification requires public swaps"
    );
    ensure!(
        inputs.limits.new_funding_jobs == 0 || funding.auto_fund,
        "positive funding plan requires auto_fund=true"
    );
    let env = MetaConfig::transport_env(treasury, funding);
    ensure!(
        !config
            .servers
            .values()
            .any(|server| env.contains_key(server.bearer_token_env.as_str())),
        "managed transport environment collides with listener credentials"
    );
    Ok(())
}

#[derive(Deserialize)]
struct PinnedNetwork {
    mode: Mode,
    socks_endpoint: Option<SocksEndpoint>,
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum Profile {
    Static,
    ZcashRotation,
}

// This adapter reads the policy subset of an already decoded inspection
// snapshot. Inspection adds derived network and routing evidence.
#[derive(Deserialize)]
struct ResolvedDeployment {
    network: PinnedNetwork,
    treasury: Option<crate::rotation::config::TreasuryConfig>,
    funding: Option<crate::rotation::config::FundingConfig>,
    relay_fallback: Option<crate::discovery_relay::Policy>,
    wallet_bootstrap: Option<crate::rotation::assignment::BootstrapPolicy>,
    servers: BTreeMap<String, ListenerConfig>,
    resolved_wallets: BTreeMap<String, Profile>,
}

impl QualificationContract {
    pub fn validate_pins(snapshot: &serde_json::Value, inputs: &QualificationInputs) -> Result<()> {
        let pins: ResolvedDeployment = crate::config_io::decode_json(snapshot)?;
        Self::check(&pins, inputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bound_manifest_preserves_mode_and_requires_the_reviewed_child() {
        let mut manifest: serde_json::Value = toml::from_str(include_str!(
            "../../tests/live/integration/short.example.toml"
        ))
        .unwrap();
        assert!(QualificationInputs::from_binding(&manifest, false, true).is_err());
        let inputs = QualificationInputs::from_binding(&manifest, true, true).unwrap();
        assert!(!inputs.unsigned && !inputs.outage);
        inputs.validate_mode().unwrap();
        assert!(
            QualificationInputs::from_binding(&manifest, true, false)
                .unwrap()
                .validate_mode()
                .is_err()
        );
        manifest["phases"][0]["scenario"]["kind"] = serde_json::json!("tor_outage");
        assert!(
            QualificationInputs::from_binding(&manifest, true, true)
                .unwrap()
                .validate_mode()
                .is_err()
        );
    }
}
