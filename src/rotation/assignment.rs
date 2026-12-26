//! Pure wallet assignment: inspectable without keys, state, catalogs or networking.
use super::config::WalletConfig;
use crate::{deployment::MetaConfig, payment::SpendPolicy};
use alloy_primitives::U256;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapPolicy {
    pub bootstrap_group: String,
    pub deferred_groups: Vec<String>,
}

impl BootstrapPolicy {
    fn validate(&self, wallets: &BTreeMap<String, WalletConfig>) -> Result<()> {
        ensure!(
            !self.deferred_groups.is_empty(),
            "wallet_bootstrap.deferred_groups must not be empty"
        );
        let mut participants = BTreeSet::new();
        for name in std::iter::once(&self.bootstrap_group).chain(self.deferred_groups.iter()) {
            ensure!(
                wallets.get(name).is_some_and(WalletConfig::managed),
                "wallet_bootstrap group must name a resolved managed wallet"
            );
        }
        for name in &self.deferred_groups {
            ensure!(
                name != &self.bootstrap_group,
                "wallet_bootstrap group cannot participate in itself"
            );
            ensure!(
                participants.insert(name),
                "duplicate wallet_bootstrap participant"
            );
        }
        Ok(())
    }
}

pub const AUTO_PREFIX: &str = "auto_v1_";
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Deployment,
    Server,
    Source,
    Binding,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub scope: Scope,
    pub template: String,
}
#[derive(Clone, Serialize)]
pub struct WalletBinding {
    pub wallet: String,
    pub origin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
}
pub type WalletBindings = BTreeMap<String, BTreeMap<String, WalletBinding>>;
#[derive(Serialize)]
pub struct GeneratedWallet {
    pub template: String,
    pub scope: Scope,
}
#[derive(Serialize)]
pub struct WalletSummary {
    pub managed_pool_count: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub small_reserve_bounds: BTreeMap<String, SmallReserveBounds>,
    pub generated_pool_count: usize,
    /// Nominal lower bound; exact for fixed sizing, not a guaranteed credit.
    pub initial_inventory_target_atomic: String,
    pub initial_inventory_target_usdc: String,
    pub initial_inventory_maximum_atomic: String,
    pub initial_inventory_maximum_usdc: String,
    /// Explicit bootstrap command setup only; existing totals describe eventual inventory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bootstrap_setup: Option<BootstrapSetup>,
}
#[derive(Serialize)]
pub struct SmallReserveBounds {
    pub initial_target_atomic: String,
    pub ceiling_atomic: String,
}

#[derive(Serialize)]
pub struct BootstrapSetup {
    pub group: String,
    pub initial_inventory_target_atomic: String,
    pub initial_inventory_target_usdc: String,
    pub initial_inventory_maximum_atomic: String,
    pub initial_inventory_maximum_usdc: String,
    pub routing: &'static str,
}
pub struct Resolution {
    pub source_bindings: crate::deployment::routing::EffectiveBindings,
    pub wallets: BTreeMap<String, WalletConfig>,
    pub bindings: WalletBindings,
    pub generated: BTreeMap<String, GeneratedWallet>,
    pub summary: WalletSummary,
    pub bootstrap: Option<BootstrapPolicy>,
}
impl Scope {
    pub(crate) fn identity(self, server: &str, source: &str) -> String {
        // Binding names use a length prefix, so (a_b,c) and (a,b_c) cannot collide.
        // Never include template contents, template name, file path or ordering.
        match self {
            Self::Deployment => format!("{AUTO_PREFIX}deployment"),
            Self::Server => format!("{AUTO_PREFIX}server_{server}"),
            Self::Source => format!("{AUTO_PREFIX}source_{source}"),
            Self::Binding => format!("{AUTO_PREFIX}binding_{}_{server}_{source}", server.len()),
        }
    }
}

/// Project observation scope without validating spending or serving settings.
/// Only existing Store pools are read by the caller; this never grants allocation
/// authority. Broken unrelated bindings do not hide independent managed pools.
pub(crate) fn managed_profiles(config: &MetaConfig) -> BTreeMap<String, &WalletConfig> {
    let mut names = config
        .wallets
        .iter()
        .filter_map(|(name, wallet)| wallet.managed().then_some((name.clone(), wallet)))
        .collect::<BTreeMap<_, _>>();
    if let Some(assignment) = &config.wallet_assignment
        && let Some(template) = config
            .wallet_templates
            .get(&assignment.template)
            .filter(|profile| profile.managed())
    {
        let graph = crate::deployment::routing::EffectiveBindings::project(config);
        for (server_name, sources) in &graph.0 {
            let server = &config.servers[server_name];
            for source_name in sources.keys() {
                let Some(source) = config.sources.get(source_name) else {
                    continue;
                };
                if source.wallet.is_none() && server.wallet.is_none() {
                    names
                        .entry(assignment.scope.identity(server_name, source_name))
                        .or_insert(template);
                }
            }
        }
    }
    names
}

pub(crate) fn validate_explicit_names(wallets: &BTreeMap<String, WalletConfig>) -> Result<()> {
    for name in wallets.keys() {
        ensure!(
            !name.starts_with(AUTO_PREFIX),
            "wallet name prefix {AUTO_PREFIX} is reserved for automatic pools"
        );
    }
    Ok(())
}
pub fn resolve(config: &MetaConfig) -> Result<Resolution> {
    config.validate_identifiers()?;
    resolve_with_bindings(
        config,
        crate::deployment::routing::EffectiveBindings::resolve(config)?,
    )
}

pub(crate) fn resolve_with_bindings(
    config: &MetaConfig,
    source_bindings: crate::deployment::routing::EffectiveBindings,
) -> Result<Resolution> {
    validate_explicit_names(&config.wallets)?;
    for (name, template) in &config.wallet_templates {
        ensure!(
            template.managed(),
            "wallet template {name}: only zcash_rotation is supported"
        );
        template
            .validate()
            .with_context(|| format!("wallet template {name}"))?;
    }
    if let Some(assignment) = &config.wallet_assignment {
        ensure!(
            config.wallet_templates.contains_key(&assignment.template),
            "unknown wallet template"
        );
    }
    let mut wallets = config.wallets.clone();
    let mut generated = BTreeMap::new();
    let mut bindings = BTreeMap::new();
    for (server_name, server) in &config.servers {
        let mut server_bindings = BTreeMap::new();
        for source_name in source_bindings.0[server_name].keys() {
            let source = config.sources.get(source_name).context("unknown source")?;
            let explicit = source
                .wallet
                .as_ref()
                .map(|w| (w, format!("sources.{source_name}.wallet")))
                .or_else(|| {
                    server
                        .wallet
                        .as_ref()
                        .map(|w| (w, format!("servers.{server_name}.wallet")))
                });
            let binding = if let Some((wallet, origin)) = explicit {
                ensure!(config.wallets.contains_key(wallet), "unknown wallet");
                WalletBinding {
                    wallet: wallet.clone(),
                    origin,
                    template: None,
                    scope: None,
                }
            } else {
                let assignment = config.wallet_assignment.as_ref().with_context(||format!("server {server_name}, source {source_name}: wallet required on source or server, or configure wallet_assignment"))?;
                let wallet = assignment.scope.identity(server_name, source_name);
                wallets
                    .entry(wallet.clone())
                    .or_insert_with(|| config.wallet_templates[&assignment.template].clone());
                generated
                    .entry(wallet.clone())
                    .or_insert_with(|| GeneratedWallet {
                        template: assignment.template.clone(),
                        scope: assignment.scope,
                    });
                WalletBinding {
                    wallet,
                    origin: "wallet_assignment".into(),
                    template: Some(assignment.template.clone()),
                    scope: Some(assignment.scope),
                }
            };
            server_bindings.insert(source_name.clone(), binding);
        }
        bindings.insert(server_name.clone(), server_bindings);
    }
    let bootstrap = config.wallet_bootstrap.clone();
    if let Some(policy) = &bootstrap {
        policy.validate(&wallets)?;
    }
    let mut minimum = U256::ZERO;
    let mut maximum = U256::ZERO;
    let mut count = 0;
    let mut small_reserve_bounds = BTreeMap::new();
    for (name, wallet) in &wallets {
        if let WalletConfig::ZcashRotation {
            reserves,
            max_api_payment_usdc,
            ..
        } = wallet
        {
            let cap = SpendPolicy::dollars(max_api_payment_usdc)?.max_atomic;
            if !reserves.explicit_small() {
                let small = reserves.small_policy(cap)?;
                small_reserve_bounds.insert(
                    name.clone(),
                    SmallReserveBounds {
                        initial_target_atomic: small.minimum().to_string(),
                        ceiling_atomic: small.maximum().to_string(),
                    },
                );
            }
            minimum = minimum
                .checked_add(reserves.initial_inventory_minimum_atomic_for_cap(cap)?)
                .context("combined minimum funding target overflow")?;
            maximum = maximum
                .checked_add(reserves.initial_inventory_maximum_atomic()?)
                .context("combined maximum funding target overflow")?;
            count += 1;
        }
    }
    let usdc = |total: U256| -> Result<String> {
        let scale = U256::from(1_000_000);
        Ok(format!(
            "{}.{:06}",
            total / scale,
            u64::try_from(total % scale)?
        ))
    };
    let bootstrap_setup = bootstrap.as_ref().map(|policy| -> Result<BootstrapSetup> {
        let WalletConfig::ZcashRotation { reserves, max_api_payment_usdc, .. } = &wallets[&policy.bootstrap_group] else {
            unreachable!("validated managed bootstrap group")
        };
        let cap = SpendPolicy::dollars(max_api_payment_usdc)?.max_atomic;
        let minimum = reserves.initial_inventory_minimum_atomic_for_cap(cap)?;
        let maximum = reserves.initial_inventory_maximum_atomic()?;
        Ok(BootstrapSetup {
            group: policy.bootstrap_group.clone(),
            initial_inventory_target_atomic: minimum.to_string(),
            initial_inventory_target_usdc: usdc(minimum)?,
            initial_inventory_maximum_atomic: maximum.to_string(),
            initial_inventory_maximum_usdc: usdc(maximum)?,
            routing: "Participating groups use this group's payment authority until their first positive initial credit; serving also funds nonparticipants normally.",
        })
    }).transpose()?;
    let summary = WalletSummary {
        managed_pool_count: count,
        small_reserve_bounds,
        generated_pool_count: generated.len(),
        initial_inventory_target_atomic: minimum.to_string(),
        initial_inventory_target_usdc: usdc(minimum)?,
        initial_inventory_maximum_atomic: maximum.to_string(),
        initial_inventory_maximum_usdc: usdc(maximum)?,
        bootstrap_setup,
    };
    Ok(Resolution {
        source_bindings,
        wallets,
        bindings,
        generated,
        summary,
        bootstrap,
    })
}
