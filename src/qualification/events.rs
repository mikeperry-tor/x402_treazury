//! Flat registry details. The relational kind selects the decoder.
use super::Binding;
pub use super::payment::ApplicationClaim;
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn object<'de, T: Deserialize<'de>>(raw: &'de str) -> Result<T> {
    let event = crate::config_io::parse_json(raw.as_bytes())?;
    // Positional arrays do not carry the keys used by the SQLite indexes.
    ensure!(
        raw.trim_ascii_start().starts_with('{'),
        "expected a qualification event object"
    );
    Ok(event)
}

// Serde also accepts positional sequences for structs. Require named fields
// before converting nested records to their typed representation.
type Fields = serde_json::Map<String, Value>;

fn record<T: serde::de::DeserializeOwned, E: serde::de::Error>(fields: Fields) -> Result<T, E> {
    T::deserialize(Value::Object(fields)).map_err(E::custom)
}

fn named<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    input: D,
) -> Result<T, D::Error> {
    record(Fields::deserialize(input)?)
}

fn optional_record<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    input: D,
) -> Result<Option<T>, D::Error> {
    Option::<Fields>::deserialize(input)?
        .map(record)
        .transpose()
}

pub(super) fn records<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    input: D,
) -> Result<Vec<T>, D::Error> {
    Vec::<Fields>::deserialize(input)?
        .into_iter()
        .map(record)
        .collect()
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

macro_rules! events {
    ($($kind:literal => $variant:ident($detail:ty)),+ $(,)?) => {
        #[derive(Serialize)]
        #[serde(untagged)]
        pub enum QualificationEvent {
            $($variant(Box<$detail>)),+
        }
        impl QualificationEvent {
            pub fn decode(kind:&str,raw:&str)->Result<Self> {
                match kind {
                    $($kind => Ok(Self::$variant(Box::new(object(raw)?))),)+
                    _=>anyhow::bail!("unknown qualification event")
                }
            }
            pub fn kind(&self)-> &'static str{
                match self {$(Self::$variant(_)=>$kind),+}
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authorization {
    pub version: u32,
    pub id: String,
    pub treasury_id: String,
    pub cumulative_test_budget_usdc: String,
    pub cumulative_new_jobs: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prepared {
    pub qualification: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchReserved {
    pub batch: String,
    pub cases: Vec<String>,
    pub reservation: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountingObserved {
    pub session: String,
    pub data: Value,
    pub source_attempts: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionStarted {}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionResumed {}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverObserved {
    pub session: String,
    pub cover: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingExecution {
    pub session: String,
    pub enabled: bool,
    pub new_job_limit: u32,
    pub total_test_budget_usdc: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapWaitStarted {
    pub pools: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapWaitProgress {
    pub funding_jobs: usize,
    pub recorded_errors: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapReady {
    pub pools: Vec<String>,
    pub snapshot: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpDispatchIntent {
    pub case: String,
    pub server: String,
    pub source: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpFinished {
    pub case: String,
    pub mcp_started_ms: u64,
    pub mcp_finished_ms: u64,
    pub scope: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpFailure {
    pub case: String,
    pub category: String,
    pub error: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildFinished {
    pub session: String,
    pub success: bool,
    pub pid: u32,
    pub exit_code: Option<i32>,
    pub reason: String,
    pub forced_kill: bool,
    pub valid_output: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationNetworkScope {
    pub session: String,
    pub observation: Value,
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

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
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
    #[serde(default, deserialize_with = "optional_record")]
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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedAttempt {
    pub attempt_id: String,
    #[serde(deserialize_with = "named")]
    pub resolution: super::state::PaymentResolution,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaymentObserved {
    pub case: String,
    pub owner_closed: bool,
    #[serde(deserialize_with = "records")]
    pub attempts: Vec<ObservedAttempt>,
    pub outcome: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorOutageStarted {
    pub phase: String,
    pub socks_closed: bool,
    pub inventory_unchanged: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorOutageQualified {
    pub phase: String,
    pub cached_case: String,
    pub uncached_case: String,
    pub cached_help_identical: bool,
    pub uncached_http_connect_failure: bool,
    pub scope: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RotationPromotion {
    pub phase: String,
    pub round: usize,
    pub before: Value,
    pub after: Value,
    pub replacement_job: Option<String>,
    pub skipped: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(PartialEq)]
pub struct PoolObservationRequested {
    pub request: String,
    pub session: String,
    pub pool: String,
    pub pool_name: String,
}

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RotationStarted {
    pub phase: String,
    pub round: usize,
    pub request: String,
    pub estimate: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RotationRefillReady {
    pub phase: String,
    pub round: usize,
    pub job: String,
    pub state: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartRequested {
    pub phase: String,
    pub round: usize,
    pub pool: String,
    pub job: String,
    pub checkpoint: String,
    #[serde(deserialize_with = "named")]
    pub binding: Binding,
    pub state: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartDrained {
    pub phase: String,
    pub round: usize,
    #[serde(deserialize_with = "named")]
    pub binding: Binding,
    pub closed: Value,
    pub state: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartCompleted {
    pub phase: String,
    pub round: usize,
    #[serde(deserialize_with = "named")]
    pub previous_binding: Binding,
    #[serde(deserialize_with = "named")]
    pub binding: Binding,
    pub state: Value,
    pub continuity: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartCheckpointUnobserved {
    pub phase: String,
    pub round: usize,
    pub job: String,
    pub checkpoint: String,
    pub complete: bool,
    pub quoted: bool,
    pub timed_out: bool,
    pub source_status: Option<String>,
    pub credit_recorded: bool,
    pub provider_outcome: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostBatchWait {
    pub batch: String,
    pub milliseconds: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostBatchWaitCompleted {
    pub batch: String,
}
events! {
"authorization" => Authorization(Authorization),
"prepared" => Prepared(Prepared),
"batch_reserved" => BatchReserved(BatchReserved),
"accounting_observed" => AccountingObserved(AccountingObserved),
"execution_started" => ExecutionStarted(ExecutionStarted),
"execution_resumed" => ExecutionResumed(ExecutionResumed),
"cover_observed" => CoverObserved(CoverObserved),
"funding_execution" => FundingExecution(FundingExecution),
"bootstrap_wait_started" => BootstrapWaitStarted(BootstrapWaitStarted),
"bootstrap_wait_progress" => BootstrapWaitProgress(BootstrapWaitProgress),
"bootstrap_ready" => BootstrapReady(BootstrapReady),
"mcp_dispatch_intent" => McpDispatchIntent(McpDispatchIntent),
"mcp_finished" => McpFinished(McpFinished),
"mcp_failure" => McpFailure(McpFailure),
"child_finished" => ChildFinished(ChildFinished),
"application_network_scope" => ApplicationNetworkScope(ApplicationNetworkScope),
"application_help" => ApplicationHelp(ApplicationHelp),
"application_challenge" => ApplicationChallenge(ApplicationChallenge),
"application_payment" => ApplicationPayment(ApplicationPayment),
"application_receipt" => ApplicationReceipt(ApplicationReceipt),
"application_debit_check" => ApplicationDebitCheck(ApplicationDebitCheck),
"application_finished" => ApplicationFinished(ApplicationFinished),
"payment_observed" => PaymentObserved(PaymentObserved),
"tor_outage_started" => TorOutageStarted(TorOutageStarted),
"tor_outage_qualified" => TorOutageQualified(TorOutageQualified),
"rotation_promotion" => RotationPromotion(RotationPromotion),
"pool_observation_requested" => PoolObservationRequested(PoolObservationRequested),
"application_pool_observation" => ApplicationPoolObservation(ApplicationPoolObservation),
"rotation_started" => RotationStarted(RotationStarted),
"rotation_refill_ready" => RotationRefillReady(RotationRefillReady),
"restart_requested" => RestartRequested(RestartRequested),
"restart_drained" => RestartDrained(RestartDrained),
"restart_completed" => RestartCompleted(RestartCompleted),
"restart_checkpoint_unobserved" => RestartCheckpointUnobserved(RestartCheckpointUnobserved),
"post_batch_wait" => PostBatchWait(PostBatchWait),
"post_batch_wait_completed" => PostBatchWaitCompleted(PostBatchWaitCompleted),
"application_session"=>ApplicationSession(Binding),
"application_claim"=>ApplicationClaim(ApplicationClaim),
"application_debit_verified"=>ApplicationDebitVerified(ApplicationDebitCheck),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn flat_registry_details_round_trip_with_strict_fields() {
        for (kind, mut detail) in [
            (
                "authorization",
                json!({"version":1,"id":"example","treasury_id":"example","cumulative_test_budget_usdc":"example","cumulative_new_jobs":1}),
            ),
            ("prepared", json!({"qualification":"example"})),
            (
                "batch_reserved",
                json!({"batch":"example","cases":[],"reservation":1}),
            ),
            (
                "accounting_observed",
                json!({"session":"example","data":{},"source_attempts":[]}),
            ),
            ("execution_started", json!({})),
            ("execution_resumed", json!({})),
            ("cover_observed", json!({"session":"example","cover":{}})),
            (
                "funding_execution",
                json!({"session":"example","enabled":true,"new_job_limit":1,"total_test_budget_usdc":"example"}),
            ),
            ("bootstrap_wait_started", json!({"pools":[]})),
            (
                "bootstrap_wait_progress",
                json!({"funding_jobs":1,"recorded_errors":1}),
            ),
            ("bootstrap_ready", json!({"pools":[],"snapshot":{}})),
            (
                "mcp_dispatch_intent",
                json!({"case":"example","server":"example","source":"example"}),
            ),
            (
                "mcp_finished",
                json!({"case":"example","mcp_started_ms":1,"mcp_finished_ms":1,"scope":"example"}),
            ),
            (
                "mcp_failure",
                json!({"case":"example","category":"example","error":"example"}),
            ),
            (
                "child_finished",
                json!({"session":"example","success":true,"pid":1,"exit_code":null,"reason":"example","forced_kill":true,"valid_output":true}),
            ),
            (
                "application_network_scope",
                json!({"session":"example","observation":{}}),
            ),
            (
                "application_help",
                json!({"case":"example","session":"example","observed_micros":1,"cache":null,"result":{}}),
            ),
            (
                "application_challenge",
                json!({"case":"example","session":"example","ordinal":1,"observed_micros":1,"observation":{}}),
            ),
            (
                "application_payment",
                json!({"case":"example","session":"example","attempt_id":"example","amount":"example","address":"example","pool":"example","pool_name":"example","wallet":"example","generation":1,"requirements_hash":"example","stage":"example","admission_evidence_version":1,"admitted_micros":1,"ownership_evidence_version":1,"payer_role":"example","reserve_slot":null,"claim_generation":null,"balance_evidence":{},"lifecycle":{}}),
            ),
            (
                "application_receipt",
                json!({"case":"example","session":"example","attempt_id":"example","receipt":{}}),
            ),
            (
                "application_debit_check",
                json!({"case":"example","session":"example","attempt_id":"example","status":"example"}),
            ),
            (
                "application_finished",
                json!({"case":"example","session":"example","is_error":true,"failure_category":null,"elapsed_ms":1,"finished_micros":1}),
            ),
            (
                "payment_observed",
                json!({"case":"example","owner_closed":true,"attempts":[],"outcome":"example"}),
            ),
            (
                "tor_outage_started",
                json!({"phase":"example","socks_closed":true,"inventory_unchanged":true}),
            ),
            (
                "tor_outage_qualified",
                json!({"phase":"example","cached_case":"example","uncached_case":"example","cached_help_identical":true,"uncached_http_connect_failure":true,"scope":"example"}),
            ),
            (
                "rotation_promotion",
                json!({"phase":"example","round":1,"before":{},"after":{},"replacement_job":null,"skipped":[]}),
            ),
            (
                "pool_observation_requested",
                json!({"request":"example","session":"example","pool":"example","pool_name":"example"}),
            ),
            (
                "application_pool_observation",
                json!({"request":"example","session":"example","pool":"example","pool_name":"example","query_started_micros":1,"observed_micros":1,"state":{},"balances":{}}),
            ),
            (
                "rotation_started",
                json!({"phase":"example","round":1,"request":"example","estimate":{}}),
            ),
            (
                "rotation_refill_ready",
                json!({"phase":"example","round":1,"job":"example","state":{}}),
            ),
            (
                "restart_requested",
                json!({"phase":"example","round":1,"pool":"example","job":"example","checkpoint":"example","binding":{"version":1,"run":"run","session":"s","registry":"db","pin_digest":"hash","config_sha256":"config","expires_at":2},"state":{}}),
            ),
            (
                "restart_drained",
                json!({"phase":"example","round":1,"binding":{"version":1,"run":"run","session":"s","registry":"db","pin_digest":"hash","config_sha256":"config","expires_at":2},"closed":{},"state":{}}),
            ),
            (
                "restart_completed",
                json!({"phase":"example","round":1,"previous_binding":{"version":1,"run":"run","session":"s","registry":"db","pin_digest":"hash","config_sha256":"config","expires_at":2},"binding":{"version":1,"run":"run","session":"s","registry":"db","pin_digest":"hash","config_sha256":"config","expires_at":2},"state":{},"continuity":{}}),
            ),
            (
                "restart_checkpoint_unobserved",
                json!({"phase":"example","round":1,"job":"example","checkpoint":"example","complete":true,"quoted":true,"timed_out":true,"source_status":null,"credit_recorded":true,"provider_outcome":null}),
            ),
            (
                "post_batch_wait",
                json!({"batch":"example","milliseconds":1}),
            ),
            ("post_batch_wait_completed", json!({"batch":"example"})),
            (
                "application_session",
                json!({"version":1,"run":"example","session":"example","registry":"example","pin_digest":"example","config_sha256":"example","expires_at":1}),
            ),
            (
                "application_claim",
                json!({"case":"example","session":"example","server":"example","source":"example","tool":"example","mode":"example","started_micros":1}),
            ),
            (
                "application_debit_verified",
                json!({"case":"example","session":"example","attempt_id":"example","status":"example"}),
            ),
        ] {
            if kind == "application_payment" {
                for key in ["reserve_slot", "claim_generation"] {
                    let mut missing = detail.clone();
                    missing.as_object_mut().unwrap().remove(key);
                    assert!(QualificationEvent::decode(kind, &missing.to_string()).is_err());
                }
            }
            for key in ["binding", "previous_binding"] {
                if detail.get(key).is_some() {
                    let mut positional = detail.clone();
                    positional[key] = json!([1, "run", "s", "db", "hash", "config", 2]);
                    assert!(QualificationEvent::decode(kind, &positional.to_string()).is_err());
                }
            }
            let raw = detail.to_string();
            let event = QualificationEvent::decode(kind, &raw).unwrap();
            assert_eq!(event.kind(), kind);
            assert_eq!(serde_json::to_value(event).unwrap(), detail);
            detail["unexpected"] = json!(true);
            assert!(QualificationEvent::decode(kind, &detail.to_string()).is_err());
            assert!(QualificationEvent::decode(kind, "[]").is_err());
        }
    }
    #[test]
    fn settlement_records_require_named_fields() {
        let resolution =
            json!({"attempt_id":"a","outcome":"USED","height":1,"hash":"block","block_time":2});
        let mut detail = json!({"case":"c","owner_closed":true,"outcome":"USED",
            "attempts":[{"attempt_id":"a","resolution":resolution}]});
        assert!(QualificationEvent::decode("payment_observed", &detail.to_string()).is_ok());
        detail["attempts"][0]["resolution"] = json!(["a", "USED", 1, "block", 2]);
        assert!(QualificationEvent::decode("payment_observed", &detail.to_string()).is_err());
        detail["attempts"][0] = json!(["a", resolution]);
        assert!(QualificationEvent::decode("payment_observed", &detail.to_string()).is_err());
        assert!(object::<super::super::archive::Settlement>(&detail.to_string()).is_err());
    }

    #[test]
    fn schema_two_preparation_markers_have_explicit_legacy_spellings() {
        for token in ["catalogs_prepared", "configuration_only"] {
            let detail = crate::qualification::archive::prepared(token).unwrap();
            let encoded = serde_json::to_string(&detail).unwrap();
            assert_eq!(
                crate::qualification::archive::prepared(&encoded)
                    .unwrap()
                    .qualification,
                token
            );
            assert!(QualificationEvent::decode("prepared", token).is_err());
        }
        assert!(crate::qualification::archive::prepared("unknown").is_err());
    }
}
