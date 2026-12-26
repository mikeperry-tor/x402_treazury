//! TOML-only provider composition, independent of networking and credentials.
use crate::catalog::Config;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

mod patch;

#[derive(Serialize)]
pub struct ResolvedProvider {
    pub settings: Config,
    pub origins: BTreeMap<String, String>,
}
fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    })
}
pub(crate) fn local_spec(table: &toml::Table, declaring: &Path) -> Option<PathBuf> {
    let spec = table.get("spec")?.as_str()?;
    if spec.is_empty() || spec.starts_with("https://") || spec.starts_with("http://") {
        return None;
    }
    Some(declaring.parent().unwrap_or(Path::new(".")).join(spec))
}
fn resolve_spec(table: &mut toml::Table, declaring: &Path) {
    if let Some(path) = local_spec(table, declaring) {
        table.insert(
            "spec".into(),
            toml::Value::String(path.to_string_lossy().into_owned()),
        );
    }
}
pub async fn read_table(path: &Path) -> Result<toml::Table> {
    crate::config_io::parse_toml(
        &tokio::fs::read_to_string(path)
            .await
            .context("reading provider configuration")?,
    )
    .context("expected TOML provider configuration")
}
pub fn validate(settings: &Config) -> Result<()> {
    ensure!(!settings.spec.trim().is_empty(), "spec is required");
    if let Some(pricing) = &settings.pricing {
        pricing.validate()?;
    }
    for url in settings.base_url.iter().chain(settings.help_url.iter()) {
        crate::network::provider_url(url)?;
    }
    if settings.spec.starts_with("http://") || settings.spec.starts_with("https://") {
        crate::network::provider_url(&settings.spec)?;
    }
    if let Some(key) = &settings.operation_url_extension {
        ensure!(
            key.starts_with("x-") && key.len() > 2 && key.trim() == key,
            "operation_url_extension must name an x- extension"
        );
    }
    ensure!(
        settings
            .read_timeout_seconds
            .is_none_or(|v| v.is_finite() && v > 0.0 && v <= 86400.0),
        "read_timeout_seconds must be in (0, 86400]"
    );
    ensure!(
        settings.max_description_chars != Some(0),
        "max_description_chars must be positive"
    );
    for selector in settings
        .include_tools
        .iter()
        .chain(&settings.exclude_tools)
        .chain(&settings.recommended_tools)
    {
        crate::deployment::pattern(selector)?;
    }
    for (field, operations) in [
        ("include_operations", &settings.include_operations),
        ("exclude_operations", &settings.exclude_operations),
    ] {
        for operation in operations {
            let (method, path) = operation
                .split_once(' ')
                .with_context(|| format!("{field} requires METHOD path"))?;
            ensure!(
                ["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&method)
                    && (path.starts_with('/')
                        || path.starts_with("https://")
                        || path.starts_with("http://")),
                "invalid {field} entry"
            );
        }
    }
    ensure!(
        settings.max_response_bytes > 0
            && settings.max_help_bytes > 0
            && settings.max_spec_bytes > 0,
        "max_response_bytes, max_help_bytes and max_spec_bytes must be positive"
    );
    settings.image_limits.validate()?;
    if let Some(cover) = &settings.cover_traffic {
        cover.validate()?;
        if let Some(base) = &settings.base_url {
            cover.validate_origin(base)?;
        }
    }
    for (operation, mapping) in &settings.response_mappings {
        let (method, path) = operation
            .split_once(' ')
            .context("response_mappings requires METHOD path")?;
        ensure!(
            ["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&method) && path.starts_with('/'),
            "invalid response_mappings operation"
        );
        mapping.validate(&settings.image_limits)?;
    }
    if let Some(credits) = &settings.credit_pricing {
        credits.validate()?;
    }
    Ok(())
}
pub(crate) const COMPOSITION_FIELDS: &[&str] =
    &["extends", "overrides_patch", "response_mappings_patch"];

pub async fn resolve(mut local: toml::Table, declaring: &Path) -> Result<ResolvedProvider> {
    let declaring = absolute(declaring)?;
    let mut inherited = toml::Table::new();
    let mut origins = BTreeMap::new();
    if let Some(extends) = local.remove("extends") {
        let relative = extends
            .as_str()
            .context("extends must be a file path string")?;
        let provider = declaring.parent().unwrap().join(relative);
        inherited = read_table(&provider)
            .await
            .context("loading inherited provider")?;
        ensure!(
            !inherited.contains_key("extends"),
            "nested extends is not allowed"
        );
        // Validate inherited fields even if a local override would hide an error.
        let inherited_settings: Config =
            crate::config_io::decode_toml(toml::Value::Table(inherited.clone()))
                .context("invalid provider fields")?;
        if let Some(pricing) = &inherited_settings.pricing {
            pricing.validate()?;
        }
        for key in inherited.keys() {
            origins.insert(key.clone(), provider.display().to_string());
        }
        resolve_spec(&mut inherited, &provider);
    }
    resolve_spec(&mut local, &declaring);
    let declaring = declaring.display().to_string();
    patch::compose(&mut inherited, &mut local, &mut origins, &declaring)?;
    // Whole fields retain their replacement behavior.
    for (key, value) in local {
        origins.insert(key.clone(), declaring.clone());
        inherited.insert(key, value);
    }
    let settings: Config = crate::config_io::decode_toml(toml::Value::Table(inherited))
        .context("invalid source fields")?;
    validate(&settings)?;
    for key in serde_json::to_value(&settings)?.as_object().unwrap().keys() {
        origins
            .entry(key.clone())
            .or_insert_with(|| "default".into());
    }
    Ok(ResolvedProvider { settings, origins })
}
pub async fn load(path: &Path) -> Result<ResolvedProvider> {
    resolve(read_table(path).await?, path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inherited_path_is_absent_from_error_chains() {
        let dir = tempfile::tempdir().unwrap();
        for content in [
            None,
            Some("[broken"),
            Some("extends='more.toml'"),
            Some("spec=3"),
        ] {
            if let Some(text) = content {
                std::fs::write(dir.path().join("PRIVATE_PATH"), text).unwrap();
            }
            let local = toml::from_str("extends='PRIVATE_PATH'").unwrap();
            let error = resolve(local, &dir.path().join("provider.toml"))
                .await
                .err()
                .unwrap();
            assert!(!format!("{error:?}").contains("PRIVATE_PATH"));
        }
    }

    #[test]
    fn provider_x402_version_accepts_only_explicit_protocol_numbers() {
        for version in [1, 2] {
            let settings: Config =
                toml::from_str(&format!("spec = 'schema.json'\nx402_version = {version}")).unwrap();
            assert_eq!(
                serde_json::to_value(settings).unwrap()["x402_version"],
                version
            );
        }
        for invalid in ["0", "3", "-1", "true", "'1'"] {
            assert!(
                toml::from_str::<Config>(&format!(
                    "spec = 'schema.json'\nx402_version = {invalid}"
                ))
                .is_err()
            );
        }
        assert!(
            serde_json::to_value(Config::default())
                .unwrap()
                .get("x402_version")
                .is_none()
        );
    }

    #[test]
    fn timeout_and_credit_validation_preserve_current_limits() {
        let mut cfg = Config {
            spec: "schema.json".into(),
            ..Default::default()
        };
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, 86_401.0] {
            cfg.read_timeout_seconds = Some(invalid);
            assert!(
                validate(&cfg)
                    .unwrap_err()
                    .to_string()
                    .contains("read_timeout_seconds")
            );
        }
        cfg.read_timeout_seconds = Some(90.0);
        validate(&cfg).unwrap();
        cfg.credit_pricing = Some(crate::catalog::CreditPricing {
            credit_cost_key: "tariff".into(),
            usdc_per_credit: "0".into(),
        });
        assert!(
            validate(&cfg)
                .unwrap_err()
                .to_string()
                .contains("credit_pricing")
        );
        cfg.credit_pricing.as_mut().unwrap().usdc_per_credit = "0.01".into();
        validate(&cfg).unwrap();
    }
}
