//! Private qualification evidence: identifiers and accounting, never key material.
use super::*;
use crate::qualification::state::*;
use serde_json::{Value, json};

impl Store {
    /// Unresolved exposure after applying a fresh chain view, while the pool gate is held.
    pub(crate) fn qualification_exposure(&self, pool: &str) -> Result<Value> {
        let mut query = self.db.prepare(
            "SELECT wallet_id,amount FROM payment_attempts WHERE pool_id=?1 AND state!='RESOLVED'",
        )?;
        let mut totals = std::collections::BTreeMap::<String, U256>::new();
        for row in query.query_map([pool], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (wallet, value) = row?;
            let sum = totals.entry(wallet).or_default();
            *sum = sum
                .checked_add(amount(&value)?)
                .context("pool observation exposure overflow")?;
        }
        Ok(json!(
            totals
                .into_iter()
                .map(|(w, a)| (w, a.to_string()))
                .collect::<std::collections::BTreeMap<_, _>>()
        ))
    }
    pub fn qualification_payment(&self, attempt: &str) -> Result<Value> {
        let tx = self.db.unchecked_transaction()?;
        let value = payment_evidence(
            StoreSnapshot::verified(&tx, self.network, ExpectedIdentity::MustMatch(self.id()))?,
            attempt,
        )?;
        tx.commit()?;
        Ok(serde_json::to_value(value)?)
    }
    /// Public structural state for case-correlated lifecycle observations. No
    /// seeds, signatures, quote bodies, upstream error prose or wallet bytes.
    pub fn qualification_lifecycle(&self) -> Result<Value> {
        let tx = self.db.unchecked_transaction()?;
        let value = read_lifecycle(
            StoreSnapshot::verified(&tx, self.network, ExpectedIdentity::MustMatch(self.id()))?,
            Some(self),
        )?;
        tx.commit()?;
        Ok(serde_json::to_value(value)?)
    }
    pub fn qualification_state(&self) -> Result<QualificationState> {
        let tx = self.db.unchecked_transaction()?;
        let value = read(StoreSnapshot::verified(
            &tx,
            self.network,
            ExpectedIdentity::MustMatch(self.id()),
        )?)?;
        tx.commit()?;
        Ok(value)
    }
}
pub(super) fn payment_evidence(
    snapshot: StoreSnapshot<'_>,
    attempt: &str,
) -> Result<crate::qualification::events::AdmissionEvidence> {
    struct Row {
        attempt_id: String,
        pool: String,
        pool_name: String,
        wallet: String,
        generation: u64,
        amount: String,
        requirements_hash: String,
        address: String,
        balance: Option<String>,
        block_height: Option<i64>,
        block_hash: Option<String>,
        reserved_before: Option<String>,
        valid_until: Option<String>,
        support: Option<String>,
        payer_role: String,
        reserve_slot: Option<String>,
        claim_generation: Option<u64>,
    }
    let row: Row = snapshot.db.query_row(
        "SELECT a.id,a.pool_id,p.name,a.wallet_id,a.generation,a.amount,a.requirements_hash,w.address,\
         e.balance,e.block_height,e.block_hash,e.reserved_before,e.valid_until,e.support,\
         e.payer_role,e.reserve_slot,e.claim_generation \
         FROM payment_attempts a JOIN pools p ON p.id=a.pool_id JOIN wallets w ON w.id=a.wallet_id \
         JOIN payment_admission_evidence e ON e.attempt_id=a.id \
         WHERE a.id=?1 AND a.state='POSSIBLY_SUBMITTED'",
        [attempt],
        |r| {
            let generation = sql_u64(r, 4)?;
            let claim_generation = r
                .get::<_, Option<i64>>(16)?
                .map(|v| {
                    u64::try_from(v).map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            16,
                            rusqlite::types::Type::Integer,
                            Box::new(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "negative claim_generation",
                            )),
                        )
                    })
                })
                .transpose()?;
            Ok(Row {
                attempt_id: r.get(0)?,
                pool: r.get(1)?,
                pool_name: r.get(2)?,
                wallet: r.get(3)?,
                generation,
                amount: r.get(5)?,
                requirements_hash: r.get(6)?,
                address: r.get(7)?,
                balance: r.get(8)?,
                block_height: r.get(9)?,
                block_hash: r.get(10)?,
                reserved_before: r.get(11)?,
                valid_until: r.get(12)?,
                support: r.get(13)?,
                payer_role: r.get(14)?,
                reserve_slot: r.get(15)?,
                claim_generation,
            })
        },
    )?;
    let balance_evidence = if row.valid_until.is_none() {
        // New admissions record only an advisory estimate, never a solvency proof.
        let estimate = row
            .balance
            .as_deref()
            .and_then(|value| amount(value).ok())
            .map(|value| value.to_string());
        json!({"schema_version":3,"estimate_atomic":estimate})
    } else {
        let mut evidence = json!({
            "confirmed_balance_atomic": row.balance,
            "block_height": row.block_height,
            "block_hash": row.block_hash,
            "reserved_before_atomic": row.reserved_before,
            "valid_until": row.valid_until,
            "support": row.support,
        });
        exact_admission_balance(&row.amount, &mut evidence)?;
        evidence
    };
    let lifecycle = read_lifecycle(snapshot, None)
        .and_then(|state| Ok(serde_json::to_value(state)?))
        .unwrap_or_else(|_| json!({"available":false,"reason":"status_observation_unavailable"}));
    let payment = crate::qualification::events::AdmissionEvidence {
        attempt_id: row.attempt_id,
        pool: row.pool,
        pool_name: row.pool_name,
        wallet: row.wallet,
        generation: row.generation,
        amount: row.amount,
        address: row.address,
        requirements_hash: row.requirements_hash,
        ownership_evidence_version: 1,
        payer_role: row.payer_role,
        reserve_slot: row.reserve_slot,
        claim_generation: row.claim_generation,
        balance_evidence,
        lifecycle,
    };
    payment.validate_admission_balance()?;
    Ok(payment)
}
fn exact_admission_balance(admitted_amount: &str, evidence: &mut Value) -> Result<()> {
    // The journal captured these exact values under the same group gate. Reading
    // its keyed record never scans historical liabilities or substitutes a newer
    // mutable wallet snapshot for the original admission support.
    let cost = amount(admitted_amount)?;
    let before = amount(
        evidence["reserved_before_atomic"]
            .as_str()
            .context("admitted prior exposure missing")?,
    )?;
    let after = before
        .checked_add(cost)
        .context("admission accounting reservation overflow")?;
    let balance = amount(
        evidence["confirmed_balance_atomic"]
            .as_str()
            .context("admitted balance missing")?,
    )?;
    evidence["reserved_after_atomic"] = json!(after.to_string());
    evidence["available_after_atomic"] = json!(
        balance
            .checked_sub(after)
            .context("admission accounting exceeds observed balance")?
            .to_string()
    );
    let encoded = evidence["support"]
        .as_str()
        .context("unsupported admission evidence: original exact support missing")?;
    let support: super::evidence::BalanceSupport =
        crate::strict_json::from_str(encoded).context("malformed exact admission support")?;
    support.observation.validate()?;
    ensure!(
        balance == support.observation.available()
            && evidence["block_height"].as_u64()
                == Some(support.observation.confirmed.anchor.height)
            && evidence["block_hash"].as_str()
                == Some(support.observation.confirmed.anchor.hash.as_str()),
        "admission balance disagrees with exact support"
    );
    evidence
        .as_object_mut()
        .context("admission evidence missing")?
        .extend(
            crate::qualification::observed_balance(&support.observation)
                .as_object()
                .expect("balance evidence object")
                .clone(),
        );
    evidence["support"] = serde_json::to_value(support)?;
    Ok(())
}

// The same projection fields adapt either complete Status or narrow SQL rows.
impl From<&funding::FundingJob> for LifecycleJob {
    fn from(job: &funding::FundingJob) -> Self {
        Self {
            id: job.id.clone(),
            pool_id: job.pool_id.clone(),
            pool_name: job.pool_name.clone(),
            wallet_id: job.wallet_id.clone(),
            recipient: job.recipient.clone(),
            target: job.target.clone(),
            operation_id: job.operation_id.clone(),
            quoted: job.quoted,
            source_status: job.source_status.clone(),
            credit_recorded: job.credit_recorded,
            complete: job.complete,
            provider_outcome: job.provider_outcome.clone(),
            timed_out: job.timed_out,
        }
    }
}

fn lifecycle_jobs(db: &Connection) -> Result<Vec<LifecycleJob>> {
    let mut query = db.prepare(
        &format!("SELECT f.id,w.pool_id,p.name,w.id,w.address,f.target,j.operation_id,\
         j.quote IS NOT NULL,\
         CASE WHEN EXISTS(SELECT 1 FROM {EFFECTIVE_EXPIRY} e WHERE e.id=j.operation_id) THEN 'EXPIRED' \
              WHEN o.submission IS NOT NULL THEN o.submission \
              WHEN EXISTS(SELECT 1 FROM operation_network n WHERE n.operation_id=j.operation_id AND n.preparation IS NOT NULL) THEN 'PREPARING' \
              ELSE NULL END,\
         f.readiness_requirement IS NOT NULL,\
         f.completion_outcome IS NOT NULL,\
         CASE WHEN typeof(j.provider_success)='integer' AND j.provider_success!=0 THEN 'SUCCESS' \
              WHEN typeof(j.provider_refunded)='integer' AND j.provider_refunded!=0 THEN 'REFUNDED' \
              WHEN typeof(j.provider_failed)='integer' AND j.provider_failed!=0 THEN 'FAILED' \
              WHEN typeof(j.provider_incomplete)='integer' AND j.provider_incomplete!=0 THEN 'INCOMPLETE_DEPOSIT' \
              ELSE NULL END,\
         COALESCE(h.timed_out,0) \
         FROM funding_jobs f \
         LEFT JOIN funding_progress j ON j.job_id=f.id \
         JOIN wallets w ON w.id=f.wallet_id AND w.pool_id=f.pool_id \
         JOIN pools p ON p.id=w.pool_id \
         LEFT JOIN treasury_operations o ON o.id=j.operation_id \
         LEFT JOIN funding_health h ON h.job_id=f.id \
         ORDER BY f.rowid"),
    )?;
    let rows = query.query_map([], |row| {
        Ok(LifecycleJob {
            id: row.get(0)?,
            pool_id: row.get(1)?,
            pool_name: row.get(2)?,
            wallet_id: row.get(3)?,
            recipient: row.get(4)?,
            target: row.get(5)?,
            operation_id: row.get(6)?,
            quoted: row.get(7)?,
            source_status: row.get(8)?,
            credit_recorded: row.get(9)?,
            complete: row.get(10)?,
            provider_outcome: row.get(11)?,
            timed_out: row.get(12)?,
        })
    })?;
    rows.map(|row| row.map_err(Into::into)).collect()
}

// Callers supply the SAME connection's existing transaction. Runtime enrichment
// uses only this owner's immutable-in-command cache and this physical connection.
fn read_lifecycle(
    StoreSnapshot { db, id }: StoreSnapshot<'_>,
    runtime: Option<&Store>,
) -> Result<LifecycleSnapshot> {
    let version = 23;
    let mut pools = reporting::read_pools(db)?;
    let jobs = lifecycle_jobs(db)?;
    let reserve_releases = super::reserve_replacement::read_releases(db)?;
    let released_jobs: std::collections::BTreeSet<_> = reserve_releases
        .iter()
        .map(|release| release.job_id.as_str())
        .collect();
    for pool in &mut pools {
        pool.funding_degraded = pool
            .reserve_claims
            .iter()
            .any(|claim| claim.blocked_funding_job_id.is_some())
            || jobs.iter().any(|job| {
                job.pool_id == pool.id
                    && !released_jobs.contains(job.id.as_str())
                    && funding::job_degraded(
                        job.complete,
                        job.timed_out,
                        job.provider_outcome.as_deref(),
                        job.source_status.as_deref(),
                    )
            });
    }
    if let Some(store) = runtime {
        reporting::enrich_runtime_pools(store, &mut pools)?;
    }
    lifecycle_parts(
        db,
        version,
        &id,
        &pools,
        &jobs,
        &reporting::read_operations(db)?,
        &reserve_releases,
    )
}

fn prepared_record_hashes(db: &Connection) -> Result<std::collections::BTreeMap<String, String>> {
    use sha2::{Digest, Sha256};
    let mut query = db.prepare("SELECT o.id,x.raw FROM treasury_operations o LEFT JOIN outgoing x ON x.id=o.id ORDER BY o.id")?;
    let rows = query.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
    })?;
    rows.map(|row| {
        let (id, raw) = row?;
        let raw = raw.context("source operation prepared record missing")?;
        Ok((id, alloy_primitives::hex::encode(Sha256::digest(&raw))))
    })
    .collect()
}

// Lifecycle versioning is independent of status JSON and database formats.
// Full export reuses its already-required Status fields; it never rereads pools,
// decodes funding scheduling twice or hashes records in ordinary Status.
fn lifecycle(db: &Connection, status: &Status) -> Result<LifecycleSnapshot> {
    let jobs: Vec<_> = status.funding_jobs.iter().map(LifecycleJob::from).collect();
    lifecycle_parts(
        db,
        status.state_schema_version,
        &status.treasury_id,
        &status.pools,
        &jobs,
        &status.treasury_operations,
        &status.reserve_releases,
    )
}
fn lifecycle_parts(
    db: &Connection,
    version: u32,
    treasury: &str,
    pools: &[PoolStatus],
    jobs: &[LifecycleJob],
    metadata: &[OperationStatus],
    reserve_releases: &[ReserveRelease],
) -> Result<LifecycleSnapshot> {
    let hashes = prepared_record_hashes(db)?;
    let operations = metadata
        .iter()
        .map(|operation| -> Result<SourceOperation> {
            let digest = hashes
                .get(&operation.operation_id)
                .context("source operation prepared record missing")?;
            Ok(SourceOperation {
                operation_id: operation.operation_id.clone(),
                submission: operation.submission.clone(),
                attempts: operation.attempts,
                facts: operation.facts.clone(),
                prepared_record_sha256: digest.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(LifecycleSnapshot {
        schema_version: 2,
        state_schema_version: version,
        treasury_id: treasury.to_owned(),
        pools: pools.to_vec(),
        funding_jobs: jobs.to_vec(),
        source_operations: operations,
        reserve_releases: reserve_releases.to_vec(),
    })
}

pub fn qualification_state(
    dir: &Path,
    expected: ExpectedIdentity<'_>,
) -> Result<QualificationState> {
    StoreSnapshot::open(dir, expected, read)
}
pub fn qualification_state_owned(
    dir: &Path,
    owner: &ExclusiveLock,
    expected: ExpectedIdentity<'_>,
) -> Result<QualificationState> {
    StoreSnapshot::open_owned(dir, owner, expected, read)
}
fn payment_history(db: &Connection) -> Result<(Vec<PaymentAttempt>, Vec<PaymentResolution>)> {
    let mut stmt = db.prepare(
        "SELECT id,pool_id,wallet_id,generation,amount,state,payer,payee,nonce,valid_after,valid_before,requirements_hash FROM payment_attempts ORDER BY id",
    )?;
    let attempts = stmt
        .query_map([], |r| {
            Ok(PaymentAttempt {
                id: r.get(0)?,
                pool: r.get(1)?,
                wallet: r.get(2)?,
                generation: r.get(3)?,
                amount: r.get(4)?,
                state: r.get(5)?,
                payer: r.get(6)?,
                payee: r.get(7)?,
                nonce: r.get(8)?,
                valid_after: r.get(9)?,
                valid_before: r.get(10)?,
                requirements_hash: r.get(11)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let resolutions = db.prepare("SELECT attempt_id,outcome,height,hash,block_time FROM payment_resolutions ORDER BY attempt_id")?
        .query_map([], |r| Ok(PaymentResolution{attempt_id:r.get(0)?,outcome:r.get(1)?, height:r.get(2)?,hash:r.get(3)?,block_time:r.get(4)?}))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((attempts, resolutions))
}
fn source_preparations(db: &Connection) -> Result<Vec<Preparation>> {
    use sha2::{Digest, Sha256};
    let preparations = db.prepare("SELECT operation_id,preparation FROM operation_network WHERE preparation IS NOT NULL UNION ALL SELECT id,preparation FROM outgoing ORDER BY 1")?
        .query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Vec<u8>>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut owners = std::collections::BTreeSet::new();
    let preparations = preparations.into_iter().map(|(id, bytes)| {
        ensure!(owners.insert(id.clone()), "duplicate source preparation owner");
        let binding: Option<(String,String)> = db.query_row("SELECT f.id,p.name FROM funding_jobs f JOIN pools p ON p.id=f.pool_id WHERE f.id IN (SELECT job_id FROM funding_progress WHERE operation_id=?1 UNION SELECT job_id FROM funding_recovery WHERE operation_id=?1)",[&id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        let raw:Option<Vec<u8>>=db.query_row("SELECT raw FROM outgoing WHERE id=?1",[&id],|r|r.get(0)).optional()?;
        let raw=raw.map(|bytes|alloy_primitives::hex::encode(Sha256::digest(&bytes)));
        let (job_id,pool_name)=binding.unzip();
        Ok(Preparation{operation_id:id,preparation_sha256:alloy_primitives::hex::encode(Sha256::digest(&bytes)),prepared_record_sha256:raw,job_id,pool_name})
    }).collect::<Result<Vec<_>>>()?;
    Ok(preparations)
}

fn read(StoreSnapshot { db, id }: StoreSnapshot<'_>) -> Result<QualificationState> {
    for (table, label) in [
        ("payment_attempts", "payment attempts"),
        ("outgoing", "source operations"),
        ("operation_network", "source preparation bindings"),
        ("wallets", "wallet observations"),
    ] {
        let count: i64 =
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
        if count > 10000 {
            tracing::warn!(
                resource = label,
                limit = 10000,
                "qualification snapshot exceeds row limit; export/review support required"
            );
        }
        ensure!(
            count <= 10000,
            "qualification snapshot exceeds 10000 {label}; export/review support required"
        );
    }
    let status = read_status_with_identity(db, id)?;
    let (attempts, resolutions) = payment_history(db)?;
    let preparations = source_preparations(db)?;
    let pending = db.prepare("SELECT n.operation_id FROM operation_network n WHERE n.preparation IS NOT NULL AND NOT EXISTS(SELECT 1 FROM funding_recovery r JOIN funding_quote_refreshes q ON q.operation_id=r.operation_id WHERE r.operation_id=n.operation_id AND NOT EXISTS(SELECT 1 FROM funding_progress j WHERE j.operation_id=n.operation_id AND j.job_id!=r.job_id) AND NOT EXISTS(SELECT 1 FROM outgoing WHERE id=n.operation_id) AND NOT EXISTS(SELECT 1 FROM treasury_operations WHERE id=n.operation_id) AND NOT EXISTS(SELECT 1 FROM expired_operations WHERE id=n.operation_id) AND NOT EXISTS(SELECT 1 FROM source_disposition_history WHERE id=n.operation_id)) UNION ALL SELECT id FROM outgoing WHERE state='PREPARED' ORDER BY 1")?
        .query_map([], |r| r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let archived = db.prepare("SELECT r.operation_id FROM funding_recovery r WHERE NOT EXISTS(SELECT 1 FROM outgoing o WHERE o.id=r.operation_id) AND NOT EXISTS(SELECT 1 FROM treasury_operations t WHERE t.id=r.operation_id) AND NOT EXISTS(SELECT 1 FROM expired_operations e WHERE e.id=r.operation_id) AND NOT EXISTS(SELECT 1 FROM source_disposition_history h WHERE h.id=r.operation_id) AND (NOT EXISTS(SELECT 1 FROM operation_network n WHERE n.operation_id=r.operation_id AND n.preparation IS NOT NULL) OR (EXISTS(SELECT 1 FROM funding_quote_refreshes q WHERE q.operation_id=r.operation_id) AND NOT EXISTS(SELECT 1 FROM funding_progress j WHERE j.operation_id=r.operation_id AND j.job_id!=r.job_id))) ORDER BY r.operation_id")?
        .query_map([], |r| r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let wallets = db
        .prepare("SELECT id,pool_id,role,balance FROM wallets ORDER BY id")?
        .query_map([], |r| {
            Ok(WalletObservation {
                id: r.get(0)?,
                pool: r.get(1)?,
                role: r.get(2)?,
                balance: r
                    .get::<_, String>(3)
                    .ok()
                    .and_then(|v| amount(&v).ok())
                    .map(|v| v.to_string()),
                height: None,
                hash: None,
                observation_model: "advisory_estimate".into(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(QualificationState {
        wallet_observations: wallets,
        lifecycle: lifecycle(db, &status)?,
        treasury_status: status,
        payment_attempts: attempts,
        payment_resolutions: resolutions,
        source_preparations: preparations,
        pending_source_operations: pending,
        unprepared_archives: archived,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotation::base::Anchor;
    #[test]
    fn malformed_advisory_estimates_export_unknown_without_hiding_other_wallets() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"initial",
        )
        .unwrap();
        super::super::test_support::declare_two_reserves(
            &mut store,
            "estimates",
            "1",
            Some(U256::from(100)),
            0,
        )
        .unwrap();
        let wallets = store.status().unwrap().pools.remove(0).addresses;
        store
            .db
            .execute(
                "UPDATE wallets SET balance=X'00' WHERE id=?1",
                [&wallets[0].id],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE wallets SET balance='7' WHERE id=?1",
                [&wallets[1].id],
            )
            .unwrap();
        let snapshot = serde_json::json!(store.qualification_state().unwrap());
        let rows = snapshot["wallet_observations"].as_array().unwrap();
        assert!(rows.iter().find(|v| v["id"] == wallets[0].id).unwrap()["balance"].is_null());
        assert_eq!(
            rows.iter().find(|v| v["id"] == wallets[1].id).unwrap()["balance"],
            "7"
        );
        store
            .db
            .execute(
                "UPDATE wallets SET balance='malformed' WHERE id=?1",
                [&wallets[0].id],
            )
            .unwrap();
        assert!(store.qualification_state().is_ok());
    }
    #[test]
    fn snapshot_row_bound_rejects_with_warning_and_consumer_error() {
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Writer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE payment_attempts(id); CREATE TABLE outgoing(id); CREATE TABLE operation_network(id); CREATE TABLE wallets(id); WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<10001) INSERT INTO wallets SELECT x FROM n;").unwrap();
        let writer = Writer(Arc::default());
        let sink = writer.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        let (schema_error, error) = tracing::subscriber::with_default(subscriber, || {
            // Schema and instance identity are verified before scanning state tables.
            let schema_error =
                StoreSnapshot::verified(&db, TreasuryNetwork::Mainnet, ExpectedIdentity::Unbound)
                    .and_then(read)
                    .err()
                    .expect("invalid snapshot accepted");
            assert!(writer.0.lock().unwrap().is_empty());
            db.execute_batch("PRAGMA user_version=23; CREATE TABLE instance(id TEXT PRIMARY KEY,version INTEGER NOT NULL,birthday INTEGER NOT NULL,network TEXT NOT NULL,account INTEGER NOT NULL); INSERT INTO instance VALUES('11111111-1111-4111-8111-111111111111',1,1,'mainnet',0);").unwrap();
            let error =
                StoreSnapshot::verified(&db, TreasuryNetwork::Mainnet, ExpectedIdentity::Unbound)
                    .and_then(read)
                    .err()
                    .expect("invalid snapshot accepted");
            (schema_error, error)
        });
        assert!(
            schema_error
                .to_string()
                .contains("unsupported state schema")
        );
        assert!(error.to_string().contains("10000 wallet observations"));
        let log = String::from_utf8(writer.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("limit=10000"));
        assert!(log.contains("qualification snapshot exceeds row limit"));
    }
    #[test]
    fn admission_evidence_pins_original_exposure_balance_and_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let pool = crate::rotation::test_capacity::declare_and_allocate!(
            store,
            "pool",
            crate::rotation::test_capacity::two_reserves("100"),
            Some(U256::from(100000000u64)),
            0
        )
        .unwrap();
        let wallet = store.status().unwrap().pools[0].addresses[0].id.clone();
        let snapshot = serde_json::json!(store.qualification_state().unwrap());
        assert!(
            snapshot["wallet_observations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|w| w["height"].is_null() && w["hash"].is_null())
        );
        let hash = format!("0x{:064x}", 1);
        store
            .db
            .execute(
                "UPDATE wallets SET balance='100',block_height=12,block_hash=?1 WHERE id=?2",
                params![hash, wallet],
            )
            .unwrap();
        for (id, cost, state) in [
            ("pending", "10", "POSSIBLY_SUBMITTED"),
            ("new", "7", "POSSIBLY_SUBMITTED"),
            ("resolved", "50", "RESOLVED"),
        ] {
            store.db.execute("INSERT INTO payment_attempts(id,pool_id,wallet_id,generation,amount,requirements_hash,state) VALUES(?1,?2,?3,0,?4,'requirements',?5)",params![id,pool,wallet,cost,state]).unwrap();
        }
        store
            .db
            .execute(
                "INSERT INTO payment_admission_evidence(attempt_id,block_height,block_hash,balance,reserved_before,valid_until,payer_role) VALUES ('new',12,?1,'100','10','1000','ACTIVE')",
                [&hash],
            )
            .unwrap();
        let snapshot = serde_json::json!(store.qualification_state().unwrap());
        let saved = snapshot["wallet_observations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["id"] == wallet)
            .unwrap();
        assert_eq!(saved["balance"], "100");
        assert!(saved["height"].is_null());
        assert!(saved["hash"].is_null());
        let original = serde_json::json!(store.qualification_state().unwrap());
        assert!(
            store
                .qualification_payment("new")
                .unwrap_err()
                .to_string()
                .contains("original exact support missing")
        );
        assert_eq!(
            serde_json::json!(store.qualification_state().unwrap()),
            original
        );
        let unsupported: Option<String> = store
            .db
            .query_row(
                "SELECT support FROM payment_admission_evidence WHERE attempt_id='new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(unsupported.is_none());
        let support = super::super::evidence::BalanceSupport {
            observation: crate::rotation::base::evidence::BalanceObservation {
                wallet: wallet.clone(),
                address: store.status().unwrap().pools[0].addresses[0]
                    .address
                    .clone(),
                network: "eip155:8453".into(),
                asset: crate::payment::USDC.into(),
                endpoint: "a".repeat(64),
                confirmations: 12,
                confirmed: crate::rotation::base::evidence::BalancePoint {
                    anchor: Anchor {
                        height: 12,
                        hash: hash.clone(),
                    },
                    amount: U256::from(300),
                },
                latest: crate::rotation::base::evidence::BalancePoint {
                    anchor: Anchor {
                        height: 24,
                        hash: format!("0x{:064x}", 2),
                    },
                    amount: U256::from(100),
                },
            },
            checkpoint: None,
        };
        store
            .db
            .execute(
                "UPDATE payment_admission_evidence SET support=?1 WHERE attempt_id='new'",
                [serde_json::to_string(&support).unwrap()],
            )
            .unwrap();
        let evidence = store.qualification_payment("new").unwrap();
        assert_eq!(evidence["ownership_evidence_version"], 1);
        assert_eq!(evidence["payer_role"], "ACTIVE");
        assert!(evidence["reserve_slot"].is_null());
        assert!(evidence["claim_generation"].is_null());
        assert_eq!(store.qualification_exposure(&pool).unwrap()[&wallet], "17");
        assert_eq!(
            evidence["lifecycle"]["funding_jobs"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        store
            .db
            .execute(
                "UPDATE funding_progress SET last_error='private upstream diagnostic'",
                [],
            )
            .unwrap();
        assert!(
            !store
                .qualification_lifecycle()
                .unwrap()
                .to_string()
                .contains("private upstream diagnostic")
        );
        assert_eq!(evidence["balance_evidence"]["schema_version"], 2);
        assert_eq!(
            evidence["balance_evidence"]["confirmed_balance_atomic"],
            "300"
        );
        assert_eq!(
            evidence["balance_evidence"]["conservative_balance_atomic"],
            "100"
        );
        assert_eq!(evidence["balance_evidence"]["reserved_before_atomic"], "10");
        assert_eq!(evidence["balance_evidence"]["reserved_after_atomic"], "17");
        assert_eq!(evidence["balance_evidence"]["available_after_atomic"], "83");
        assert!(store.qualification_payment("pending").is_err());
        store
            .db
            .execute(
                "UPDATE payment_attempts SET amount='94' WHERE id='pending'",
                [],
            )
            .unwrap();
        assert_eq!(
            store.qualification_payment("new").unwrap()["balance_evidence"],
            evidence["balance_evidence"]
        );
        let exact = store.qualification_payment("new").unwrap();
        assert_eq!(exact["balance_evidence"]["schema_version"], 2);
        assert_eq!(exact["balance_evidence"]["confirmed_balance_atomic"], "300");
        assert_eq!(exact["balance_evidence"]["latest_balance_atomic"], "100");
        assert_eq!(
            exact["balance_evidence"]["conservative_balance_atomic"],
            "100"
        );
        assert_eq!(exact["balance_evidence"]["available_after_atomic"], "83");
        // Exact labels require the original saved support. A presentation refusal
        // must not repair or rewrite accepted admission records.
        let original =
            serde_json::json!(store.qualification_state().unwrap())["payment_attempts"].clone();
        for (column, contradicted, restored) in [
            ("balance", "99".to_owned(), "100".to_owned()),
            ("block_height", "11".to_owned(), "12".to_owned()),
            ("block_hash", format!("0x{:064x}", 3), hash.clone()),
        ] {
            store
                .db
                .execute(
                    &format!(
                        "UPDATE payment_admission_evidence SET {column}=?1 WHERE attempt_id='new'"
                    ),
                    [&contradicted],
                )
                .unwrap();
            let saved: (Option<String>, Option<i64>, Option<String>, Option<String>) = store.db.query_row(
                "SELECT balance,block_height,block_hash,support FROM payment_admission_evidence WHERE attempt_id='new'",
                [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
            ).unwrap();
            assert!(store.qualification_payment("new").is_err(), "{column}");
            let after: (Option<String>, Option<i64>, Option<String>, Option<String>) = store.db.query_row(
                "SELECT balance,block_height,block_hash,support FROM payment_admission_evidence WHERE attempt_id='new'",
                [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
            ).unwrap();
            assert_eq!(saved, after);
            assert_eq!(
                serde_json::json!(store.qualification_state().unwrap())["payment_attempts"],
                original
            );
            store
                .db
                .execute(
                    &format!(
                        "UPDATE payment_admission_evidence SET {column}=?1 WHERE attempt_id='new'"
                    ),
                    [&restored],
                )
                .unwrap();
        }
        assert_eq!(store.qualification_payment("new").unwrap(), exact);
        store
            .db
            .execute(
                "UPDATE payment_admission_evidence SET support=NULL WHERE attempt_id='new'",
                [],
            )
            .unwrap();
        let raw = serde_json::json!(store.qualification_state().unwrap());
        assert!(store.qualification_payment("new").is_err());
        assert_eq!(serde_json::json!(store.qualification_state().unwrap()), raw);
        let (support, valid_until): (Option<String>, Option<String>) = store
            .db
            .query_row(
                "SELECT support,valid_until FROM payment_admission_evidence WHERE attempt_id='new'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(support.is_none());
        assert_eq!(valid_until.as_deref(), Some("1000"));
        // Presentation failure cannot erase signed attempts or release exposure.
        assert_eq!(store.qualification_exposure(&pool).unwrap()[&wallet], "101");
        store
            .db
            .execute(
                "UPDATE payment_attempts SET state='RESOLVED' WHERE id='pending'",
                [],
            )
            .unwrap();
        assert_eq!(store.qualification_exposure(&pool).unwrap()[&wallet], "7");
        assert_eq!(
            serde_json::json!(store.qualification_state().unwrap())["payment_attempts"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        // Fresh admissions remain advisory even without a usable balance estimate.
        store.db.execute("UPDATE payment_admission_evidence SET valid_until=NULL,balance=NULL WHERE attempt_id='new'", []).unwrap();
        let advisory = store.qualification_payment("new").unwrap();
        assert_eq!(
            advisory["balance_evidence"],
            json!({"schema_version":3,"estimate_atomic":null})
        );
        store
            .db
            .execute("UPDATE instance SET id=?1", [Uuid::new_v4().to_string()])
            .unwrap();
        assert!(store.qualification_payment("new").is_err());
    }
    #[test]
    fn lifecycle_retains_prepared_record_identity_without_exporting_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut store = Store::create(&state, &key, 1, b"fixture").unwrap();
        let id = store.id().to_owned();
        store
            .accept_preparation("operation", None, 100, None)
            .unwrap();
        let facts = TransactionFacts {
            txid: crate::rotation::store::test_support::transaction_txid(200),
            expiry_height: 200,
            amount_zatoshis: 90,
            fee_zatoshis: 10,
            deadline: Some(5000),
        };
        store
            .prepare_with_facts(
                "operation",
                1,
                b"prepared-wallet",
                crate::rotation::store::test_support::transaction_raw(200).as_slice(),
                Some(facts.clone()),
            )
            .unwrap();
        let before = store.qualification_lifecycle().unwrap();
        let operation = &before["source_operations"][0];
        assert_eq!(operation["facts"], serde_json::to_value(facts).unwrap());
        assert_eq!(
            operation["prepared_record_sha256"].as_str().unwrap().len(),
            64
        );
        assert!(!before.to_string().contains(&alloy_primitives::hex::encode(
            crate::rotation::store::test_support::transaction_raw(200)
        )));
        drop(store);
        let store = Store::open(&state, &key, &id).unwrap();
        assert_eq!(store.qualification_lifecycle().unwrap(), before);
        store
            .db
            .execute("UPDATE outgoing SET raw=X'00' WHERE id='operation'", [])
            .unwrap();
        assert_ne!(
            store.qualification_lifecycle().unwrap()["source_operations"][0]["prepared_record_sha256"],
            operation["prepared_record_sha256"]
        );
    }
    #[tokio::test]
    async fn canonical_resolution_snapshot_is_atomic_idempotent_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let key = dir.path().join("key");
        let mut store = Store::create(&state, &key, 1, b"fixture").unwrap();
        let treasury = store.id().to_owned();
        let pool = crate::rotation::test_capacity::declare_and_allocate!(
            store,
            "pool",
            crate::rotation::test_capacity::two_reserves("1"),
            Some(U256::from(1000000u64)),
            0
        )
        .unwrap();
        let wallets = store.status().unwrap().pools.remove(0).addresses;
        let used = format!("0x{:064x}", 1);
        for (index, (id, wallet)) in ["used", "expired"].into_iter().zip(&wallets).enumerate() {
            let nonce = format!("0x{:064x}", index + 1);
            store.db.execute("INSERT INTO payment_attempts(id,pool_id,wallet_id,generation,amount,requirements_hash,state,payer,nonce,valid_before,reconciliation_sequence) SELECT ?1,?2,id,0,'1','hash','POSSIBLY_SUBMITTED',address,?3,1,?4 FROM wallets WHERE id=?5",
                params![id, pool, nonce, i64::try_from(index + 1).unwrap(), wallet.id]).unwrap();
        }
        let view = crate::rpc_evidence::acquire_with_used_nonce(
            store.chain_query(&pool).unwrap(),
            wallets.iter().map(|w| (w.id.clone(), 1_000_000)).collect(),
            100,
            Some(used),
        )
        .await;
        let mut incomplete = view.clone();
        incomplete.balances.clear();
        assert!(store.publish_scoped_evidence(&pool, incomplete).is_err());
        assert_eq!(
            serde_json::json!(store.qualification_state().unwrap())["payment_resolutions"],
            json!([])
        );
        let mut incomplete = view.clone();
        incomplete.resolutions.remove("expired");
        assert!(store.publish_scoped_evidence(&pool, incomplete).is_err());
        store.publish_scoped_evidence(&pool, view.clone()).unwrap();
        let expected =
            serde_json::json!(store.qualification_state().unwrap())["payment_resolutions"].clone();
        assert_eq!(expected[0]["outcome"], "EXPIRED_UNUSED");
        assert_eq!(expected[1]["outcome"], "USED");
        assert_eq!(
            expected[1]["height"],
            view.resolutions["used"].anchor.as_ref().unwrap().height
        );
        store.publish_scoped_evidence(&pool, view).unwrap();
        assert_eq!(
            serde_json::json!(store.qualification_state().unwrap())["payment_resolutions"],
            expected
        );
        drop(store);
        let store = Store::open(&state, &key, &treasury).unwrap();
        assert_eq!(
            serde_json::json!(store.qualification_state().unwrap())["payment_resolutions"],
            expected
        );
        assert_eq!(
            serde_json::json!(
                qualification_state(&state, crate::rotation::store::ExpectedIdentity::Unbound)
                    .unwrap()
            )["payment_resolutions"],
            expected
        );
    }
}

#[cfg(test)]
#[path = "qualification_projection_tests.rs"]
mod projection_tests;
