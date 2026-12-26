//! Load only the configuration that can affect the selected command.
use super::Action;
use crate::{
    deployment::{
        MetaConfig,
        routing::{BindingInputs, SendToolsRule},
        validate_names,
    },
    network::{NetworkConfig, NetworkPolicy},
    rotation::{
        assignment::{self, Assignment},
        config::{FundingConfig, TreasuryConfig, WalletConfig},
    },
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, de::IgnoredAny};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(PartialEq, Eq)]
pub(super) enum ConfigTier {
    OfflineTreasury,
    OnlineTreasury,
    FullServing,
}

impl Action {
    pub(super) fn tier(&self) -> ConfigTier {
        match self {
            Self::Bootstrap { .. } | Self::Preview { .. } | Self::Sync { .. } => {
                ConfigTier::FullServing
            }
            Self::Init { birthday: None, .. }
            | Self::RecoverExpired { .. }
            | Self::Reconcile { .. } => ConfigTier::OnlineTreasury,
            Self::Recover { .. } if !self.offline_recovery() => ConfigTier::OnlineTreasury,
            _ => ConfigTier::OfflineTreasury,
        }
    }
}

pub(super) struct Loaded<T> {
    pub path: PathBuf,
    pub value: T,
}
pub(super) struct Recovery {
    pub settings: TreasuryConfig,
    pub retry_pools: BTreeSet<String>,
}

// Ask the serving decoders for their accepted keys. A misspelled wallet or
// routing field must not turn an explicit binding into a generated pool.
// Reading only the field names leaves serving values and files untouched.
#[derive(Default)]
struct FieldNames(&'static [&'static str]);

impl<'de> serde::Deserializer<'de> for &mut FieldNames {
    type Error = serde::de::value::Error;
    fn deserialize_struct<V: serde::de::Visitor<'de>>(
        self,
        _: &'static str,
        names: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        self.0 = names;
        Err(serde::de::Error::custom("field names only"))
    }
    fn deserialize_any<V: serde::de::Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(serde::de::Error::custom("expected a struct"))
    }
    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes
        byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map enum
        identifier ignored_any
    }
}

fn check_binding_fields<T: serde::de::DeserializeOwned>(
    entries: &toml::Table,
    additional: &[&str],
) -> Result<()> {
    let mut fields = FieldNames::default();
    let _ = T::deserialize(&mut fields);
    ensure!(!fields.0.is_empty(), "missing binding field definitions");
    for entry in entries.values() {
        let table = entry.as_table().context("invalid binding table")?;
        ensure!(
            table
                .keys()
                .all(|key| fields.0.contains(&key.as_str()) || additional.contains(&key.as_str())),
            "unknown field in wallet binding"
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct Listener {
    #[serde(default)]
    sources: Vec<String>,
    wallet: Option<String>,
}
#[derive(Deserialize)]
struct Source {
    send_tools: Option<Vec<SendToolsRule>>,
    wallet: Option<String>,
}

// The deployment root stays strict. Only routing fields that establish
// generated pool membership are relevant within sources and listeners.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Online {
    version: u32,
    #[serde(default)]
    network: NetworkPolicy,
    treasury: Option<TreasuryConfig>,
    funding: Option<FundingConfig>,
    #[serde(default)]
    wallets: BTreeMap<String, WalletConfig>,
    #[serde(default)]
    wallet_templates: BTreeMap<String, WalletConfig>,
    wallet_assignment: Option<Assignment>,
    #[serde(default)]
    servers: toml::Table,
    #[serde(default)]
    sources: toml::Table,
    #[serde(rename = "startup")]
    _startup: Option<IgnoredAny>,
    #[serde(rename = "wallet_bootstrap")]
    _bootstrap: Option<IgnoredAny>,
    #[serde(rename = "relay_fallback")]
    _relay: Option<IgnoredAny>,
}

impl Online {
    fn retry_pools(self) -> Result<BTreeSet<String>> {
        let Some(funding) = self.funding.as_ref().filter(|f| f.auto_fund) else {
            return Ok(BTreeSet::new());
        };
        funding.validate()?;
        validate_names("wallets", self.wallets.keys())?;
        validate_names("wallet_templates", self.wallet_templates.keys())?;
        assignment::validate_explicit_names(&self.wallets)?;
        let mut names = BTreeSet::new();
        for (name, wallet) in &self.wallets {
            if wallet.managed() {
                wallet.validate()?;
                names.insert(name.clone());
            }
        }
        let Some(binding) = &self.wallet_assignment else {
            return Ok(names);
        };
        let template = self
            .wallet_templates
            .get(&binding.template)
            .context("unknown wallet template")?;
        ensure!(template.managed(), "wallet template must be managed");
        template.validate()?;
        check_binding_fields::<crate::deployment::ListenerConfig>(&self.servers, &[])?;
        let source_extras: Vec<&str> = crate::deployment::SOURCE_WRAPPER_FIELDS
            .iter()
            .chain(crate::config::COMPOSITION_FIELDS.iter())
            .copied()
            .collect();
        check_binding_fields::<crate::catalog::Config>(&self.sources, &source_extras)?;
        let servers: BTreeMap<String, Listener> =
            crate::config_io::decode_toml(toml::Value::Table(self.servers))?;
        let sources: BTreeMap<String, Source> =
            crate::config_io::decode_toml(toml::Value::Table(self.sources))?;
        validate_names("servers", servers.keys())?;
        validate_names("sources", sources.keys())?;
        let edges = BindingInputs {
            servers: servers
                .iter()
                .map(|(name, server)| (name, &server.sources))
                .collect(),
            sources: sources
                .iter()
                .map(|(name, source)| (name, source.send_tools.as_ref()))
                .collect(),
        }
        .resolve()?;
        for (server, attached) in edges.0 {
            let server_wallet = servers[&server].wallet.as_deref();
            if let Some(wallet) = server_wallet {
                ensure!(
                    self.wallets.contains_key(wallet),
                    "server '{server}' references unknown wallet '{wallet}'"
                );
            }
            for source in attached.keys() {
                if let Some(wallet) = sources[source].wallet.as_deref() {
                    ensure!(
                        self.wallets.contains_key(wallet),
                        "source '{source}' references unknown wallet '{wallet}'"
                    );
                } else if server_wallet.is_none() {
                    names.insert(binding.scope.identity(&server, source));
                }
            }
        }
        Ok(names)
    }
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path)
        .with_context(|| format!("failed to read deployment config file '{}'", path.display()))
}
fn install(version: u32, network: NetworkPolicy) -> Result<()> {
    ensure!(version == 1, "unsupported deployment version");
    crate::network::install(network)?;
    Ok(())
}
pub(super) fn online(
    path: PathBuf,
    policy: Option<&NetworkConfig>,
    recover: bool,
) -> Result<Loaded<Recovery>> {
    let raw = read(&path)?;
    let mut root: toml::Table =
        crate::config_io::parse_toml(&raw).context("invalid meta-config")?;
    let needs_bindings = if recover {
        match root.get("funding").cloned() {
            Some(funding) => {
                let funding: FundingConfig =
                    crate::config_io::decode_toml(funding).context("invalid meta-config")?;
                funding.auto_fund
            }
            None => false,
        }
    } else {
        false
    };
    if !needs_bindings {
        // Inactive serving bindings cannot authorize a new attempt. Drop whole
        // sections while keeping unknown root keys and active network strict.
        for section in [
            "wallets",
            "wallet_templates",
            "wallet_assignment",
            "servers",
            "sources",
        ] {
            root.remove(section);
        }
        if !recover {
            root.remove("funding");
        }
    }
    let mut input: Online =
        crate::config_io::decode_toml(toml::Value::Table(root)).context("invalid meta-config")?;
    install(
        input.version,
        policy.map_or_else(|| input.network.clone(), |p| p.network.clone()),
    )?;
    let mut settings = input.treasury.take().context("missing [treasury]")?;
    settings.validate()?;
    settings.resolve(&path);
    let retry_pools = if recover {
        input.retry_pools()?
    } else {
        BTreeSet::new()
    };
    Ok(Loaded {
        path,
        value: Recovery {
            settings,
            retry_pools,
        },
    })
}

pub(super) fn deployment(
    path: PathBuf,
    policy: Option<&NetworkConfig>,
    action: &Action,
) -> Result<Loaded<Box<MetaConfig>>> {
    let config = MetaConfig::parse_with_network(&read(&path)?, policy)?;
    if !matches!(action, Action::Preview { .. }) {
        install(config.version, config.network.clone())?;
        let settings = config.treasury.as_ref().context("missing [treasury]")?;
        if matches!(action, Action::Sync { .. }) {
            settings.validate_shared()?;
        } else {
            settings.validate()?;
        }
    }
    Ok(Loaded {
        path,
        value: Box::new(config),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_uses_current_bindings_and_explicit_funding_authority() {
        let raw = r#"
version=1
[funding]
auto_fund=true
[wallets.explicit]
mode="zcash_rotation"
max_api_payment_usdc="1"
[wallet_templates.default]
mode="zcash_rotation"
max_api_payment_usdc="1"
[wallet_assignment]
scope="binding"
template="default"
[servers.agent]
listen="invalid"
bearer_token_env=12
sources=["api"]
[sources.api]
spec=42
[sources.routed]
send_tools=[{to="agent"}]
"#;
        let pools = |input: &str| crate::config_io::parse_toml::<Online>(input)?.retry_pools();
        let explicit = BTreeSet::from(["explicit".to_owned()]);
        assert_eq!(
            pools(raw).unwrap(),
            BTreeSet::from([
                "explicit".into(),
                "auto_v1_binding_5_agent_api".into(),
                "auto_v1_binding_5_agent_routed".into()
            ])
        );
        assert_eq!(
            pools(&raw.replace("listen=", "wallet='explicit'\nlisten=")).unwrap(),
            explicit
        );
        assert_eq!(
            pools(
                &raw.replace("agent", "removed")
                    .replace("sources=[\"api\"]", "sources=[]")
                    .replace("to=\"removed\"", "to=\"exclude\"")
            )
            .unwrap(),
            explicit
        );
        assert!(pools(&raw.replace("true", "false")).unwrap().is_empty());
        assert!(
            pools(&raw.replace("[funding]\nauto_fund=true", ""))
                .unwrap()
                .is_empty()
        );
        for input in [
            raw.replace("listen=", "walet='explicit'\nlisten="),
            raw.replace("spec=", "walet='explicit'\nspec="),
            raw.replace("send_tools=", "send_tols="),
        ] {
            assert!(pools(&input).is_err());
            assert!(pools(&input.replace("true", "false")).unwrap().is_empty());
        }
        let broken = raw
            .replace("sources=[\"api\"]", "sources=42")
            .replace("send_tools=[{to=\"agent\"}]", "send_tools=42");
        assert!(pools(&broken).is_err());
        assert!(pools(&broken.replace("true", "false")).unwrap().is_empty());
        assert_eq!(
            pools(&broken.replace(
                "[wallet_assignment]\nscope=\"binding\"\ntemplate=\"default\"",
                ""
            ))
            .unwrap(),
            explicit
        );
        assert!(
            pools(
                &raw.replace("agent", "exclude")
                    .replace("to=\"exclude\"", "to=[\"exclude\"]")
            )
            .is_err()
        );
        assert!(pools(&raw.replace("explicit", "auto_v1_invalid")).is_err());
        assert!(pools(&raw.replace("[funding]", "[netwrok]\nmode='tor'\n[funding]")).is_err());
    }

    #[test]
    fn source_wrapper_field_list_matches_source_config() {
        let sample = crate::deployment::SourceConfig {
            send_tools: Some(Vec::new()),
            allow_catalog_failure: true,
            wallet: Some("w".into()),
            provider: toml::Table::new(),
        };
        let table = toml::Value::try_from(sample).unwrap();
        let actual: BTreeSet<&str> = table
            .as_table()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let expected: BTreeSet<&str> = crate::deployment::SOURCE_WRAPPER_FIELDS
            .iter()
            .copied()
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn binding_field_check_covers_listener_and_catalog_structs_and_explicit_wallets() {
        let mut servers = toml::Table::new();
        let mut server = toml::Table::new();
        server.insert("wallet".into(), toml::Value::String("explicit".into()));
        servers.insert("agent".into(), toml::Value::Table(server));
        assert!(check_binding_fields::<crate::deployment::ListenerConfig>(&servers, &[]).is_ok());

        let mut bad_servers = servers.clone();
        bad_servers["agent"]
            .as_table_mut()
            .unwrap()
            .insert("walet".into(), toml::Value::String("explicit".into()));
        assert!(
            check_binding_fields::<crate::deployment::ListenerConfig>(&bad_servers, &[]).is_err()
        );

        let mut sources = toml::Table::new();
        let mut source = toml::Table::new();
        source.insert("spec".into(), toml::Value::String("spec.json".into()));
        sources.insert("api".into(), toml::Value::Table(source));
        assert!(
            check_binding_fields::<crate::catalog::Config>(
                &sources,
                crate::deployment::SOURCE_WRAPPER_FIELDS,
            )
            .is_ok()
        );

        let raw = r#"
version = 1
[funding]
auto_fund = true
[wallets.explicit]
mode = "zcash_rotation"
max_api_payment_usdc = "1"
[wallet_templates.default]
mode = "zcash_rotation"
max_api_payment_usdc = "1"
[wallet_assignment]
scope = "binding"
template = "default"
[sources.api]
spec = "spec.json"
wallet = "missing_wallet"
[servers.agent]
listen = "127.0.0.1:3000"
sources = ["api"]
"#;
        let parsed: Online = crate::config_io::parse_toml(raw).unwrap();
        assert!(parsed.retry_pools().is_err());
    }

    #[test]
    fn recover_ignores_invalid_serving_sections_when_auto_fund_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        for funding_section in ["", "[funding]\nauto_fund = false\n"] {
            let path = dir.path().join("deployment.toml");
            std::fs::write(
                &path,
                format!(
                    r#"
version = 1
{funding_section}
[treasury]
state_dir = "state"
key_file = "wallet.key"
[wallets.broken]
mode = "invalid_mode"
unknown_field = true
[servers.broken]
listen = "not-an-address"
[sources.broken]
unknown_field = true
"#
                ),
            )
            .unwrap();
            let loaded = online(path, None, true).unwrap();
            assert!(loaded.value.retry_pools.is_empty());
        }

        let enabled_path = dir.path().join("enabled.toml");
        std::fs::write(
            &enabled_path,
            r#"
version = 1
[funding]
auto_fund = true
[treasury]
state_dir = "state"
key_file = "wallet.key"
[wallets.broken]
mode = "invalid_mode"
"#,
        )
        .unwrap();
        assert!(online(enabled_path, None, true).is_err());
    }
}
