//! Child-boundary qualification registry events and query helpers.
pub use super::payment::ApplicationClaim;
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn object<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    let value: Value = crate::config_io::parse_json(raw.as_bytes())?;
    decode_object(&value)
}

pub fn decode_object<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T> {
    ensure!(value.is_object(), "expected a qualification event object");
    Ok(crate::config_io::decode_json(value)?)
}

pub fn visit<T: serde::de::DeserializeOwned>(
    db: &Connection,
    run: &str,
    kind: &str,
    mut accept: impl FnMut(i64, i64, T) -> Result<()>,
) -> Result<()> {
    let mut statement = db.prepare(&format!(
        "SELECT seq,at,{} FROM events WHERE run=?1 AND kind=?2 ORDER BY seq",
        super::document_column("detail")
    ))?;
    let mut rows = statement.query(rusqlite::params![run, kind])?;
    while let Some(row) = rows.next()? {
        accept(
            row.get(0)?,
            row.get(1)?,
            object(&super::row_document(row, 2)?)?,
        )?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationNetworkScope {
    pub session: String,
    pub observation: crate::network::ScopeObservation,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationHelp {
    pub case: String,
    pub session: String,
    pub observed_micros: u64,
    pub cache: Option<String>,
    pub result: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationChallenge {
    pub case: String,
    pub session: String,
    pub ordinal: u64,
    pub observed_micros: u64,
    pub observation: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AdmissionEvidence {
    pub attempt_id: String,
    pub pool: String,
    pub pool_name: String,
    pub wallet: String,
    pub generation: u64,
    pub amount: String,
    pub address: String,
    pub requirements_hash: String,
    pub ownership_evidence_version: u32,
    pub payer_role: String,
    #[serde(deserialize_with = "super::state::required_nullable")]
    pub reserve_slot: Option<String>,
    #[serde(deserialize_with = "super::state::required_nullable")]
    pub claim_generation: Option<u64>,
    pub balance_evidence: Value,
    pub lifecycle: Value,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationPayment {
    pub case: String,
    pub session: String,
    pub attempt_id: String,
    pub amount: String,
    pub address: String,
    pub pool: String,
    pub pool_name: String,
    pub wallet: String,
    pub generation: u64,
    pub requirements_hash: String,
    pub stage: String,
    pub admission_evidence_version: u32,
    pub admitted_micros: u64,
    pub ownership_evidence_version: u32,
    pub payer_role: String,
    #[serde(deserialize_with = "super::state::required_nullable")]
    pub reserve_slot: Option<String>,
    #[serde(deserialize_with = "super::state::required_nullable")]
    pub claim_generation: Option<u64>,
    pub balance_evidence: Value,
    pub lifecycle: Value,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationReceipt {
    pub case: String,
    pub session: String,
    pub attempt_id: String,
    pub receipt: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meaning: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationDebitCheck {
    pub case: String,
    pub session: String,
    pub attempt_id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof: Option<crate::rotation::base::TransferProof>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationFinished {
    pub case: String,
    pub session: String,
    pub is_error: bool,
    pub failure_category: Option<String>,
    pub elapsed_ms: u64,
    pub finished_micros: u64,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PoolObservationRequested {
    pub request: String,
    pub session: String,
    pub pool: String,
    pub pool_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationPoolObservation {
    pub request: String,
    pub session: String,
    pub pool: String,
    pub pool_name: String,
    pub query_started_micros: u64,
    pub observed_micros: u64,
    pub state: Value,
    pub balances: Value,
}

pub fn unique<T: serde::de::DeserializeOwned>(
    db: &Connection,
    run: &str,
    kind: &str,
    matches: impl Fn(&T) -> bool,
) -> Result<Option<T>> {
    let mut result = None;
    visit(db, run, kind, |_, _, event| {
        if matches(&event) {
            ensure!(
                result.replace(event).is_none(),
                "duplicate qualification event"
            );
        }
        Ok(())
    })?;
    Ok(result)
}

pub fn count<T: serde::de::DeserializeOwned>(
    db: &Connection,
    run: &str,
    kind: &str,
    mut matches: impl FnMut(i64, &T) -> bool,
) -> Result<i64> {
    let mut count = 0;
    visit(db, run, kind, |_, at, event| {
        if matches(at, &event) {
            count += 1;
        }
        Ok(())
    })?;
    Ok(count)
}

pub fn pending_pool(
    db: &Connection,
    run: &str,
    session: &str,
    pool: &str,
) -> Result<Option<PoolObservationRequested>> {
    let mut completed = std::collections::BTreeSet::new();
    visit(
        db,
        run,
        "application_pool_observation",
        |_, _, e: ApplicationPoolObservation| {
            ensure!(
                completed.insert(e.request),
                "duplicate pool observation response"
            );
            Ok(())
        },
    )?;
    unique(
        db,
        run,
        "pool_observation_requested",
        |r: &PoolObservationRequested| {
            r.pool == pool && r.session == session && !completed.contains(&r.request)
        },
    )
}

// Match an existing liability before decoding its full admission. An unrelated
// attempt's lifecycle cannot decide whether this receipt may be recorded.
#[derive(Deserialize)]
pub(super) struct AttemptId {
    pub attempt_id: String,
}

pub(super) fn require_receipt_target(
    db: &Connection,
    run: &str,
    attempt: &str,
    case: &str,
    session: &str,
) -> Result<()> {
    let mut target = None;
    visit(db, run, "application_payment", |seq, _, id: AttemptId| {
        if id.attempt_id == attempt {
            ensure!(target.replace(seq).is_none(), "duplicate receipt target");
        }
        Ok(())
    })?;
    let seq = target.ok_or_else(|| anyhow::anyhow!("missing receipt target"))?;
    let raw = db.query_row(
        &format!(
            "SELECT {} FROM events WHERE seq=?1",
            super::document_column("detail")
        ),
        [seq],
        |r| super::row_document(r, 0),
    )?;
    let payment: ApplicationPayment = object(&raw)?;
    ensure!(
        payment.case == case && payment.session == session,
        "receipt lacks correlated admitted payment"
    );
    Ok(())
}

pub fn debit_verified(db: &Connection, run: &str, attempt: &str) -> Result<bool> {
    Ok(unique(
        db,
        run,
        "application_debit_verified",
        |r: &ApplicationDebitCheck| r.attempt_id == attempt,
    )?
    .is_some())
}
