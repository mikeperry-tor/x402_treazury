use crate::deployment::MetaConfig;
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

/// Operator-selected directory workflows; the two Coinbase scopes are independent.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum RemoteDirectory {
    #[serde(rename = "coinbase")]
    Coinbase,
    #[serde(rename = "coinbase_curated")]
    CoinbaseCurated,
    #[serde(rename = "x402-list")]
    X402List,
    #[serde(rename = "agents-trust")]
    AgentsTrust,
}
impl RemoteDirectory {
    pub fn key(self) -> &'static str {
        match self {
            Self::Coinbase => "coinbase",
            Self::CoinbaseCurated => "coinbase_curated",
            Self::X402List => "x402-list",
            Self::AgentsTrust => "agents-trust",
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct EndpointPolicy {
    pub local: bool,
    pub remote: bool,
    pub raw: bool,
    pub directories: Vec<RemoteDirectory>,
}
impl From<&crate::deployment::ListenerConfig> for EndpointPolicy {
    fn from(listener: &crate::deployment::ListenerConfig) -> Self {
        let mut directories = Vec::new();
        for directory in &listener.remote_provider_directories {
            if !directories.contains(directory) {
                directories.push(*directory);
            }
        }
        Self {
            local: listener.provider_management_local,
            remote: listener.provider_management_remote,
            raw: listener.raw_url_calls,
            directories,
        }
    }
}
impl EndpointPolicy {
    pub fn any(&self) -> bool {
        self.management() || self.raw
    }
    pub fn management(&self) -> bool {
        self.local || self.remote
    }
    pub fn remote_search(&self) -> bool {
        self.remote && !self.directories.is_empty()
    }
    pub fn has_x402_list(&self) -> bool {
        self.directories.contains(&RemoteDirectory::X402List)
    }
    pub fn has_coinbase(&self) -> bool {
        self.directories.iter().any(|d| {
            matches!(
                d,
                RemoteDirectory::Coinbase | RemoteDirectory::CoinbaseCurated
            )
        })
    }
}

pub fn resolve(config: &mut MetaConfig, path: &Path) {
    for listener in config.servers.values_mut() {
        if let Some(file) = &mut listener.source_registry_file
            && file.is_relative()
        {
            *file = path.parent().unwrap_or(Path::new(".")).join(&*file);
        }
    }
}
pub fn enabled(config: &MetaConfig) -> bool {
    config
        .servers
        .values()
        .any(|listener| EndpointPolicy::from(listener).any())
}
pub fn validate(config: &MetaConfig) -> Result<()> {
    for (id, listener) in &config.servers {
        if EndpointPolicy::from(listener).any() {
            let wallet = listener.wallet.as_ref().with_context(|| {
                format!("server {id}: provider management or raw URL calls require wallet")
            })?;
            ensure!(
                config.wallets.contains_key(wallet),
                "server {id}: unknown dynamic wallet"
            );
        }
    }
    Ok(())
}
pub fn wallets(config: &MetaConfig) -> BTreeSet<String> {
    config
        .servers
        .values()
        .filter(|listener| EndpointPolicy::from(*listener).any())
        .filter_map(|listener| listener.wallet.clone())
        .collect()
}
fn provider_table(config: &MetaConfig, provider: &Path) -> Result<Option<toml::Table>> {
    // A close on a live SQLite database can release this process's POSIX locks.
    for listener in config.servers.values() {
        if let Some(registry) = &listener.source_registry_file {
            super::store::protect(registry, &[provider.to_owned()])?;
        }
    }
    // Offline maintenance can proceed when unrelated providers are unavailable.
    Ok(provider
        .is_file()
        .then(|| std::fs::read_to_string(provider).ok())
        .flatten()
        .and_then(|text| crate::config_io::parse_toml(&text).ok()))
}

pub fn protected_paths(config: &MetaConfig, path: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = vec![path.to_owned()];
    paths.extend(config.network.trusted_ca_files.iter().cloned());
    if let Some(t) = &config.treasury {
        paths.push(t.key_file.clone());
        paths.push(t.state_dir.clone());
    }
    if !config
        .servers
        .values()
        .any(|l| l.source_registry_file.is_some())
    {
        return Ok(paths);
    }
    let mut protect = |declaring: &Path, table: &toml::Table| -> Result<()> {
        paths.extend(crate::config::local_spec(table, declaring));
        if let Some(file) = table.get("extends").and_then(toml::Value::as_str) {
            let base = declaring.parent().unwrap_or(Path::new(".")).join(file);
            if let Some(inherited) = provider_table(config, &base)? {
                paths.extend(crate::config::local_spec(&inherited, &base));
            }
            paths.push(base);
        }
        Ok(())
    };
    for source in config.sources.values() {
        protect(path, &source.provider)?;
    }
    let mut relays = Vec::new();
    if let Some(relay) = &config.relay_fallback {
        for file in relay.provider_paths() {
            let provider = path.parent().unwrap_or(Path::new(".")).join(file);
            if let Some(table) = provider_table(config, &provider)? {
                protect(&provider, &table)?;
            }
            relays.push(provider);
        }
    }
    paths.extend(relays);
    Ok(paths)
}
pub fn validate_registry_path(config: &MetaConfig, path: &Path) -> Result<()> {
    let protected = protected_paths(config, path)?;
    for (id, listener) in &config.servers {
        if let Some(file) = &listener.source_registry_file {
            super::store::protect(file, &protected)?;
            for other in config
                .servers
                .iter()
                .filter(|(other_id, _)| *other_id != id)
                .filter_map(|(_, listener)| listener.source_registry_file.as_ref())
            {
                super::store::protect(file, std::slice::from_ref(other))?;
            }
        }
    }
    Ok(())
}
