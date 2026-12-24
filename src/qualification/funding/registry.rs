//! Registry-backed production restriction. Every mutation revalidates immutable
//! session pins and current authority under the same SQLite write transaction.
#[path = "registry_state.rs"]
mod state;
use super::{Limits, Request};
use crate::{qualification, rotation::restriction::FundingPermits};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
pub use state::verify_attempt_ownership;

pub struct RegistryPermits {
    session: std::sync::Arc<qualification::Guard>,
}
impl RegistryPermits {
    pub(in crate::qualification) fn shared(guard: std::sync::Arc<qualification::Guard>) -> Self {
        Self { session: guard }
    }
    #[cfg(test)]
    fn new(binding: qualification::Binding) -> Self {
        Self::shared(qualification::Guard::new(binding, true).unwrap())
    }
    fn authority(&self, db: &Connection, treasury: &str) -> Result<Value> {
        let at = qualification::now()?;
        let manifest = qualification::authority(db, &self.session.binding, at)?;
        ensure!(
            manifest["windows"]
                .as_array()
                .context("qualification windows missing")?
                .iter()
                .any(|w| {
                    w["not_before"]
                        .as_i64()
                        .zip(w["not_after"].as_i64())
                        .is_some_and(|(start, end)| at >= start && at < end)
                }),
            "qualification funding has no active execution window"
        );
        ensure!(
            manifest["treasury_id"] == treasury,
            "qualification treasury binding differs"
        );
        Ok(manifest)
    }
    fn permit_pool(&self, db: &Connection, job: &str) -> Result<String> {
        db.query_row(
            "SELECT pool FROM funding_permits WHERE run=?1 AND job=?2",
            params![self.session.binding.run, job],
            |r| r.get(0),
        )
        .optional()?
        .context("funding permit missing for preparation")
    }

    fn validate_pool_scope(&self, db: &Connection, manifest: &Value, pool: &str) -> Result<()> {
        ensure!(
            manifest["start"]["pools"]
                .as_array()
                .context("qualification pool scope missing")?
                .iter()
                .any(|p| p == pool),
            "qualification funding pool is outside reviewed scope"
        );
        let raw: String = db.query_row(
            &format!(
                "SELECT {} FROM pins WHERE run=?1 ORDER BY revision DESC LIMIT 1",
                crate::qualification::document_column("payload")
            ),
            [&self.session.binding.run],
            |r| crate::qualification::row_document(r, 0),
        )?;
        let pins = qualification::bounded(raw)?;
        ensure!(
            pins["resolved_config"]["resolved_wallets"][pool]["mode"] == "zcash_rotation",
            "qualification funding pool is not managed"
        );
        Ok(())
    }

    fn limits(&self, db: &Connection, manifest: &Value) -> Result<(Limits, Limits)> {
        let run = Limits {
            jobs: manifest["limits"]["new_funding_jobs"]
                .as_u64()
                .context("run job limit missing")?
                .try_into()?,
        };
        let jobs = db.query_row(
            "SELECT jobs FROM authorizations ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        Ok((run, Limits { jobs }))
    }
    /// Reserve all bootstrap pools under one registry transaction before the
    /// first production allocation. Later per-pool calls reuse these job IDs.
    fn reserve_batch(
        &self,
        tx: &mut rusqlite::Transaction<'_>,
        treasury: &str,
        manifest: &Value,
        allocations: &[(&str, i64)],
    ) -> Result<Vec<String>> {
        let (run_limit, cumulative_limit) = self.limits(tx, manifest)?;
        let mut requests = Vec::new();
        let mut jobs = Vec::new();
        for (pool, sequence) in allocations {
            self.validate_pool_scope(tx, manifest, pool)?;
            ensure!(*sequence >= 0, "invalid allocation sequence");
            // Length-delimited JSON input, domain separated from all payment and
            // network identities. Session/process/quote changes do not change it.
            let input =
                serde_json::to_vec(&("qualification-allocation-v1", treasury, pool, sequence))?;
            let hash = Sha256::digest(input);
            requests.push(Request {
                intent: alloy_primitives::hex::encode(hash),
                pool: (*pool).into(),
            });
            jobs.push(uuid::Uuid::from_bytes(hash[..16].try_into()?).to_string());
        }
        super::reserve(
            tx,
            &self.session.binding.run,
            &requests,
            run_limit,
            cumulative_limit,
            qualification::now()?,
        )?;
        for (request, job) in requests.iter().zip(&jobs) {
            let saved: Option<String> = tx.query_row(
                "SELECT job FROM funding_permits WHERE intent=?1",
                [&request.intent],
                |r| r.get(0),
            )?;
            ensure!(
                saved.as_ref().is_none_or(|saved| saved == job),
                "qualification allocation job binding changed"
            );
            tx.execute(
                "UPDATE funding_permits SET job=?1 WHERE intent=?2",
                params![job, request.intent],
            )?;
        }
        Ok(jobs)
    }
}
impl FundingPermits for RegistryPermits {
    fn validate_treasury(&self, treasury: &str) -> Result<()> {
        let mut db = self.session.database()?;
        let tx = db.transaction()?;
        self.authority(&tx, treasury)?;
        tx.commit()?;
        Ok(())
    }
    fn validate_state(&self, snapshot: &Value) -> Result<()> {
        state::validate(self, snapshot)
    }
    fn reserve_allocations(
        &self,
        treasury: &str,
        pool: &str,
        sequences: &[i64],
    ) -> Result<Vec<String>> {
        let mut db = self.session.database()?;
        let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let manifest = self.authority(&tx, treasury)?;
        let allocations: Vec<_> = sequences.iter().map(|sequence| (pool, *sequence)).collect();
        let jobs = self.reserve_batch(&mut tx, treasury, &manifest, &allocations)?;
        tx.commit()?;
        Ok(jobs)
    }
    fn check_preparation(&self, treasury: &str, job: &str) -> Result<()> {
        let mut db = self.session.database()?;
        let tx = db.transaction()?;
        let manifest = self.authority(&tx, treasury)?;
        let pool = self.permit_pool(&tx, job)?;
        self.validate_pool_scope(&tx, &manifest, &pool)?;
        tx.commit()?;
        Ok(())
    }
    fn reserve_preparation(
        &self,
        treasury: &str,
        job: &str,
        operation: &str,
        input_with_fee: u64,
    ) -> Result<()> {
        let mut db = self.session.database()?;
        let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let manifest = self.authority(&tx, treasury)?;
        let pool = self.permit_pool(&tx, job)?;
        self.validate_pool_scope(&tx, &manifest, &pool)?;
        super::reserve_source(
            &mut tx,
            &self.session.binding.run,
            job,
            operation,
            input_with_fee,
        )?;
        tx.commit()?;
        Ok(())
    }
    fn retire_unprepared(&self, treasury: &str, job: &str, operation: &str) -> Result<()> {
        let mut db = self.session.database()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.authority(&tx, treasury)?;
        super::retire_unprepared(&tx, &self.session.binding.run, job, operation)?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_ownership_has_no_zec_budget_and_survives_restart() {
        let (_dir, permits, db) = fixture();
        let jobs = permits
            .reserve_allocations("treasury", "pool", &[0, 1])
            .unwrap();
        // Source input can vary independently of the API-only USDC budget.
        permits
            .reserve_preparation("treasury", &jobs[0], "large", 9_000_000)
            .unwrap();
        permits
            .reserve_preparation("treasury", &jobs[1], "small", 100)
            .unwrap();
        let restarted = RegistryPermits::new(permits.session.binding.clone());
        restarted
            .reserve_preparation("treasury", &jobs[0], "large", 9_000_000)
            .unwrap();
        restarted
            .reserve_preparation("treasury", &jobs[0], "large", 9_000_001)
            .unwrap();
        assert_eq!(
            db.query_row(
                "SELECT input_zatoshis FROM funding_source_attempts WHERE operation='large'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
            9_000_000,
            "preserve the first proposal observation"
        );
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM funding_source_attempts", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);
        let raw: String = db
            .query_row("SELECT manifest FROM runs", [], |r| r.get(0))
            .unwrap();
        let mut manifest: Value = serde_json::from_str(&raw).unwrap();
        manifest["start"]["pools"] = serde_json::json!([]);
        db.execute("UPDATE runs SET manifest=?1", [manifest.to_string()])
            .unwrap();
        assert!(permits.check_preparation("treasury", &jobs[0]).is_err());
    }

    pub(super) fn fixture() -> (tempfile::TempDir, RegistryPermits, Connection) {
        let (dir, guard, db) = qualification::tests::fixture();
        db.execute_batch("CREATE UNIQUE INDEX runs_id ON runs(id); ALTER TABLE authorizations ADD COLUMN jobs INTEGER; UPDATE authorizations SET jobs=2,budget=200;").unwrap();
        db.execute_batch(super::super::SCHEMA).unwrap();
        let mut binding = guard.binding.clone();
        let raw: String = db
            .query_row("SELECT manifest FROM runs", [], |r| r.get(0))
            .unwrap();
        let mut manifest: Value = serde_json::from_str(&raw).unwrap();
        manifest["start"] = serde_json::json!({"pools":["pool"]});
        manifest["limits"] =
            serde_json::json!({"new_funding_jobs":2,"total_test_budget_usdc":"0.000200"});
        manifest["windows"] =
            serde_json::json!([{"not_before":0,"not_after":qualification::now().unwrap()+600}]);
        db.execute("UPDATE runs SET manifest=?1", [manifest.to_string()])
            .unwrap();
        let raw: String = db
            .query_row("SELECT payload FROM pins", [], |r| r.get(0))
            .unwrap();
        let mut pins: Value = serde_json::from_str(&raw).unwrap();
        pins["resolved_config"] = serde_json::json!({"resolved_wallets":{"pool":{"mode":"zcash_rotation","reserves":{"small":{"funding_amount_usdc":"2"}}}}});
        let raw = pins.to_string();
        binding.pin_digest = alloy_primitives::hex::encode(Sha256::digest(raw.as_bytes()));
        db.execute(
            "UPDATE pins SET payload=?1,digest=?2",
            params![raw, binding.pin_digest],
        )
        .unwrap();
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='application_session'",
            [serde_json::to_string(&binding).unwrap()],
        )
        .unwrap();
        (dir, RegistryPermits::new(binding), db)
    }
    #[test]
    fn registry_adapter_revalidates_authority_and_reuses_stable_jobs() {
        let (_dir, permits, db) = fixture();
        permits.validate_treasury("treasury").unwrap();
        assert!(permits.validate_treasury("other").is_err());
        assert!(
            permits
                .reserve_allocations("treasury", "other", &[0])
                .is_err()
        );
        let jobs = permits
            .reserve_allocations("treasury", "pool", &[0, 1])
            .unwrap();
        let restarted = RegistryPermits::new(permits.session.binding.clone());
        assert_eq!(
            restarted
                .reserve_allocations("treasury", "pool", &[0, 1])
                .unwrap(),
            jobs
        );
        assert!(
            restarted
                .reserve_allocations("treasury", "pool", &[2])
                .is_err()
        );
        permits.check_preparation("treasury", &jobs[0]).unwrap();
        permits
            .reserve_preparation("treasury", &jobs[0], "operation", 100)
            .unwrap();
        permits
            .reserve_preparation("treasury", &jobs[0], "operation", 100)
            .unwrap();
        assert!(
            permits
                .reserve_preparation("treasury", &jobs[1], "operation", 100)
                .is_err()
        );
        permits
            .retire_unprepared("treasury", &jobs[0], "operation")
            .unwrap();
        permits
            .reserve_preparation("treasury", &jobs[0], "new_operation", 100)
            .unwrap();
        assert!(
            permits
                .reserve_preparation("treasury", &jobs[0], "operation", 100)
                .is_err()
        );
        db.execute(
            "INSERT INTO authorizations(id,seq,jobs,budget) VALUES('new',2,100,100000)",
            [],
        )
        .unwrap();
        assert!(permits.check_preparation("treasury", &jobs[0]).is_err());
        assert!(
            permits
                .reserve_allocations("treasury", "pool", &[2])
                .is_err()
        );
    }
    #[test]
    fn changed_pins_and_closed_windows_deny_even_existing_permits() {
        let (_dir, permits, db) = fixture();
        let jobs = permits
            .reserve_allocations("treasury", "pool", &[0])
            .unwrap();
        db.execute(
            "UPDATE runs SET manifest=json_set(manifest,'$.windows[0].not_after',0)",
            [],
        )
        .unwrap();
        assert!(permits.check_preparation("treasury", &jobs[0]).is_err());
        db.execute(
            "UPDATE runs SET manifest=json_set(manifest,'$.windows[0].not_after',?1)",
            [qualification::now().unwrap() + 600],
        )
        .unwrap();
        db.execute("UPDATE pins SET payload='{}'", []).unwrap();
        assert!(permits.check_preparation("treasury", &jobs[0]).is_err());
    }
}
