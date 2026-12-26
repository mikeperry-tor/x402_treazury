//! Schema 2 history predates structured admissions.
//! These projections support cumulative charges and prior settlement matching.
use serde::Deserialize;

#[derive(Deserialize)]
pub(crate) struct Charge {
    pub case: Option<String>,
    pub amount: String,
}

#[derive(Deserialize)]
pub(crate) struct Settlement {
    pub case: String,
    pub attempts: Vec<Canonical>,
}

#[derive(Deserialize)]
pub(crate) struct Canonical {
    pub attempt_id: String,
    pub resolution: serde_json::Value,
}
