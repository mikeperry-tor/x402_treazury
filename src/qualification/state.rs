//! Current Store evidence. Legacy reports use the archive reader.
use crate::rotation::{
    store::{PoolStatus, ReserveRelease, Status},
    transaction::TransactionFacts,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualificationState {
    pub wallet_observations: Vec<WalletObservation>,
    pub lifecycle: LifecycleSnapshot,
    #[serde(deserialize_with = "current_status")]
    pub treasury_status: Status,
    pub payment_attempts: Vec<PaymentAttempt>,
    pub payment_resolutions: Vec<PaymentResolution>,
    pub source_preparations: Vec<Preparation>,
    pub pending_source_operations: Vec<String>,
    pub unprepared_archives: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleSnapshot<Job = LifecycleJob> {
    pub schema_version: u32,
    pub state_schema_version: u32,
    pub treasury_id: String,
    pub pools: Vec<PoolStatus>,
    pub funding_jobs: Vec<Job>,
    pub source_operations: Vec<SourceOperation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reserve_releases: Vec<ReserveRelease>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceOperation {
    pub operation_id: String,
    pub submission: String,
    pub attempts: i64,
    pub facts: TransactionFacts,
    pub prepared_record_sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalletObservation {
    pub id: String,
    pub pool: String,
    pub role: String,
    pub balance: Option<String>,
    pub height: Option<i64>,
    pub hash: Option<String>,
    pub observation_model: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaymentAttempt {
    pub id: String,
    pub pool: String,
    pub wallet: String,
    pub generation: i64,
    pub amount: String,
    pub state: String,
    pub payer: Option<String>,
    pub payee: Option<String>,
    pub nonce: Option<String>,
    pub valid_after: Option<i64>,
    pub valid_before: Option<i64>,
    pub requirements_hash: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaymentResolution {
    pub attempt_id: String,
    pub outcome: String,
    pub height: i64,
    pub hash: String,
    pub block_time: i64,
}

impl PaymentResolution {
    pub fn validate(&self, attempt: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !attempt.is_empty()
                && self.attempt_id == attempt
                && self.height >= 0
                && self.block_time >= 0
                && self.hash.parse::<alloy_primitives::B256>().is_ok()
                && matches!(self.outcome.as_str(), "USED" | "EXPIRED_UNUSED"),
            "invalid canonical payment resolution"
        );
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preparation {
    pub operation_id: String,
    pub preparation_sha256: String,
    pub prepared_record_sha256: Option<String>,
    pub job_id: Option<String>,
    pub pool_name: Option<String>,
}

pub(crate) fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleJob {
    pub id: String,
    pub pool_id: String,
    pub pool_name: String,
    pub wallet_id: String,
    pub recipient: String,
    pub target: String,
    pub operation_id: String,
    pub quoted: bool,
    #[serde(deserialize_with = "required_nullable")]
    pub source_status: Option<String>,
    pub credit_recorded: bool,
    pub complete: bool,
    #[serde(deserialize_with = "required_nullable")]
    pub provider_outcome: Option<String>,
    pub timed_out: bool,
}

// Generic status supports older display records. A current qualification
// snapshot also requires explicit health and completion observations.
fn current_status<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Status, D::Error> {
    use serde::de::Error;
    let raw = serde_json::Value::deserialize(d)?;
    let jobs = raw
        .get("funding_jobs")
        .and_then(|v| v.as_array())
        .ok_or_else(|| D::Error::custom("funding jobs missing"))?;
    for job in jobs {
        crate::qualification::lifecycle::parse_job(job)
            .map_err(|_| D::Error::custom("missing current job evidence"))?;
    }
    crate::config_io::decode_json(&raw).map_err(|_| D::Error::custom("invalid current status"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotation::store::Store;
    #[test]
    fn current_snapshot_and_nested_lifecycle_are_strict() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"snapshot",
        )
        .unwrap();
        let state = store.qualification_state().unwrap();
        let mut value = serde_json::to_value(&state).unwrap();
        let decoded: QualificationState = crate::config_io::decode_json(&value).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), value);
        assert!(value["lifecycle"].get("reserve_releases").is_none());
        for (key, row) in [
            (
                "source_preparations",
                serde_json::json!(["o", "h", null, null, null]),
            ),
            (
                "wallet_observations",
                serde_json::json!(["w", "p", "ACTIVE", null, null, null, "model"]),
            ),
            (
                "payment_resolutions",
                serde_json::json!(["a", "USED", 1, "h", 2]),
            ),
            (
                "payment_attempts",
                serde_json::json!([
                    "a", "p", "w", 1, "2", "USED", null, null, null, null, null, null
                ]),
            ),
        ] {
            let mut invalid = value.clone();
            invalid[key] = serde_json::json!([row]);
            assert!(crate::config_io::decode_json::<QualificationState>(&invalid).is_err());
        }
        let mut positional = value.clone();
        positional["lifecycle"] =
            serde_json::json!([2, 23, state.lifecycle.treasury_id, [], [], [], []]);
        assert!(crate::config_io::decode_json::<QualificationState>(&positional).is_err());
        value["lifecycle"]["unknown"] = true.into();
        assert!(crate::config_io::decode_json::<QualificationState>(&value).is_err());
        value["lifecycle"] = serde_json::to_value(state.lifecycle).unwrap();
        value["unknown"] = true.into();
        assert!(crate::config_io::decode_json::<QualificationState>(&value).is_err());
        let top_level_positional = serde_json::json!([
            state.wallet_observations,
            value["lifecycle"],
            state.treasury_status,
            state.payment_attempts,
            state.payment_resolutions,
            state.source_preparations,
            state.pending_source_operations,
            state.unprepared_archives,
        ]);
        assert!(
            crate::config_io::decode_json::<QualificationState>(&top_level_positional).is_err(),
            "top-level QualificationState must reject positional arrays"
        );
    }

    #[test]
    fn treasury_status_rejects_unknown_fields_in_jobs_operations_and_sync() {
        use crate::rotation::store::{
            PoolBalances, SyncObservation, SyncPhase, funding::FundingJob,
        };
        use crate::rotation::transaction::{OperationStatus, TransactionFacts};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"snapshot",
        )
        .unwrap();
        let base = serde_json::to_value(store.qualification_state().unwrap()).unwrap();

        let sync = serde_json::to_value(SyncObservation {
            phase: SyncPhase::Ready,
            last_error: None,
            snapshot_revision: 1,
            started_snapshot_revision: Some(1),
            checked_at: Some(100),
            checkpoint_at: 100,
            scanned_blocks: 10,
            target_height: Some(10),
            height: Some(10),
            observed_tip_height: Some(10),
            confirmations: 1,
            confirmed_pool_balances_zatoshis: Some(PoolBalances {
                ironwood: Some(500),
            }),
            confirmed_shielded_zatoshis: 500,
            spendable_shielded_zatoshis: 500,
        })
        .unwrap();
        let mut with_sync = base.clone();
        with_sync["treasury_status"]["sync"] = sync.clone();
        assert!(crate::config_io::decode_json::<QualificationState>(&with_sync).is_ok());

        let mut with_legacy_sync = base.clone();
        let mut legacy_sync = sync.clone();
        legacy_sync["max_age_seconds"] = serde_json::json!(60);
        legacy_sync["confirmed_pool_balances_zatoshis"]["orchard"] = serde_json::json!(0);
        legacy_sync["confirmed_pool_balances_zatoshis"]["sapling"] = serde_json::json!(0);
        with_legacy_sync["treasury_status"]["sync"] = legacy_sync;
        let decoded: QualificationState = crate::config_io::decode_json(&with_legacy_sync).unwrap();
        assert_eq!(
            decoded
                .treasury_status
                .sync
                .and_then(|s| s.confirmed_pool_balances_zatoshis)
                .and_then(|b| b.ironwood),
            Some(500)
        );

        let mut with_unknown_sync = base.clone();
        let mut bad_sync = sync.clone();
        bad_sync["unexpected"] = true.into();
        with_unknown_sync["treasury_status"]["sync"] = bad_sync;
        assert!(crate::config_io::decode_json::<QualificationState>(&with_unknown_sync).is_err());

        let mut with_unknown_pool_balance = base.clone();
        let mut bad_pool_balance = sync;
        bad_pool_balance["confirmed_pool_balances_zatoshis"]["unexpected"] = true.into();
        with_unknown_pool_balance["treasury_status"]["sync"] = bad_pool_balance;
        assert!(
            crate::config_io::decode_json::<QualificationState>(&with_unknown_pool_balance)
                .is_err()
        );

        let operation = serde_json::to_value(OperationStatus {
            operation_id: "op-1".into(),
            facts: TransactionFacts {
                txid: "00".repeat(32),
                expiry_height: 100,
                amount_zatoshis: 1000,
                fee_zatoshis: 100,
                deadline: Some(200),
            },
            submission: "CONFIRMED".into(),
            attempts: 1,
        })
        .unwrap();
        let mut with_operation = base.clone();
        with_operation["treasury_status"]["treasury_operations"] =
            serde_json::json!([operation.clone()]);
        assert!(crate::config_io::decode_json::<QualificationState>(&with_operation).is_ok());

        let mut bad_operation = operation;
        bad_operation["unexpected"] = true.into();
        with_operation["treasury_status"]["treasury_operations"] =
            serde_json::json!([bad_operation]);
        assert!(crate::config_io::decode_json::<QualificationState>(&with_operation).is_err());

        let job = serde_json::to_value(FundingJob {
            id: "job-1".into(),
            pool_id: "pool-1".into(),
            pool_name: "default".into(),
            wallet_id: "wallet-1".into(),
            recipient: "0x0000000000000000000000000000000000000001".into(),
            target: "1000000".into(),
            selected_output: None,
            accepted_output: None,
            quoted: false,
            source_status: None,
            credit_recorded: false,
            complete: false,
            operation_id: "op-1".into(),
            attempts: 0,
            started_at: None,
            error_streak: 0,
            timed_out: false,
            next_poll: 0,
            last_error: None,
            provider_observed_at: None,
            provider_outcome: None,
        })
        .unwrap();
        let mut with_job = base;
        with_job["treasury_status"]["funding_jobs"] = serde_json::json!([job.clone()]);
        assert!(crate::config_io::decode_json::<QualificationState>(&with_job).is_ok());

        let mut bad_job = job;
        bad_job["unexpected"] = true.into();
        with_job["treasury_status"]["funding_jobs"] = serde_json::json!([bad_job]);
        assert!(crate::config_io::decode_json::<QualificationState>(&with_job).is_err());
    }
}
