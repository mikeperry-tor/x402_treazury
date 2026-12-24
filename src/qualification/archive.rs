//! Schema 2 history predates structured preparation rows and complete admissions.
//! These projections support observation and cumulative charges only.
use super::events::{Prepared, object};
use anyhow::Result;
use serde::Deserialize;

pub fn prepared(raw: &str) -> Result<Prepared> {
    match raw {
        "configuration_only" | "catalogs_prepared" => Ok(Prepared {
            qualification: raw.to_owned(),
        }),
        _ => object(raw),
    }
}

#[derive(Deserialize)]
pub(crate) struct Charge {
    pub case: Option<String>,
    pub amount: String,
}

#[derive(Deserialize)]
pub(crate) struct Settlement {
    pub case: String,
    #[serde(deserialize_with = "super::events::records")]
    pub attempts: Vec<Canonical>,
}
#[derive(Deserialize)]
pub(crate) struct Canonical {
    pub attempt_id: String,
    pub resolution: serde_json::Value,
}

pub fn manifest<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    let mut value: serde_json::Value = crate::config_io::parse_json(raw.as_bytes())?;
    if let Some(fields) = value.as_object_mut() {
        fields.remove("pricing_checks");
    }
    Ok(crate::config_io::decode_json(&value)?)
}

/// Preserve historical and incomplete evidence for the human report. A valid
/// JSON observation alone cannot satisfy an execution prerequisite.
pub fn observation(run: String, kind: String, raw: &str, at: i64) -> Result<serde_json::Value> {
    use anyhow::Context;
    let detail: serde_json::Value =
        crate::config_io::parse_json(raw.as_bytes()).context("invalid runtime event")?;
    Ok(serde_json::json!({"run":run,"kind":kind,"detail":detail,"at":at}))
}
