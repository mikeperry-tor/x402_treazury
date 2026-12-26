//! Task-scoped case identity, copied explicitly into the accepted store command.
use super::*;
use alloy_primitives::U256;
#[cfg(test)]
use axum::serve::Listener as _;
mod offers;
pub use offers::record as record_challenge;
mod help;
pub use help::{HelpCache, record as record_help};

#[derive(Clone)]
pub struct PaymentContext {
    guard: Arc<Guard>,
    claim: Arc<ApplicationClaim>,
    unsigned: bool,
}
tokio::task_local! {
    static CASE: PaymentContext;
}
/// Moving accepted work to an owned task preserves the exact reviewed case,
/// including unsigned restrictions. Capturing a context grants no authority.
pub(crate) fn capture_case() -> Option<PaymentContext> {
    CASE.try_with(Clone::clone).ok()
}
pub(crate) async fn inherit_case<T>(
    context: Option<PaymentContext>,
    work: impl std::future::Future<Output = T>,
) -> T {
    match context {
        Some(context) => CASE.scope(context, work).await,
        None => work.await,
    }
}
pub fn unsigned_case() -> bool {
    CASE.try_with(|c| c.unsigned).unwrap_or(false)
}
#[derive(Debug)]
pub(crate) struct RetryAuthorityDenied;
impl std::fmt::Display for RetryAuthorityDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("qualification current retry authority could not be established")
    }
}
impl std::error::Error for RetryAuthorityDenied {}

pub async fn check_retry_authority() -> Result<()> {
    match CASE.try_with(Clone::clone) {
        Ok(context) => context.check_retry_start().await,
        Err(_) if ACTIVE.get().is_some() => Err(anyhow::anyhow!(
            "qualification_payment_denied: payment has no reviewed case context"
        )),
        Err(_) => Ok(()),
    }
    .context(RetryAuthorityDenied)
}
pub fn payment_context() -> Result<Option<PaymentContext>> {
    match CASE.try_with(Clone::clone) {
        Ok(context) => {
            ensure!(
                !context.unsigned && context.guard.managed,
                "qualification_payment_denied: unsigned case cannot sign"
            );
            Ok(Some(context))
        }
        Err(_) => {
            ensure!(
                ACTIVE.get().is_none(),
                "qualification_payment_denied: payment has no reviewed case context"
            );
            Ok(None)
        }
    }
}
impl Claim {
    pub async fn invoke<F: std::future::Future>(&self, future: F) -> F::Output {
        CASE.scope(
            PaymentContext {
                guard: self.guard.clone(),
                claim: self.claim.clone(),
                unsigned: self.unsigned,
            },
            future,
        )
        .await
    }
}
/// Recheck the effective immutable managed wallet and cap independently of the
/// supervisor's planner; a valid claim is not authority for a static payer.
pub(super) fn reviewed_wallet(pins: &Value, reviewed: &Value) -> Result<String> {
    let config = &pins["resolved_config"];
    let server = reviewed["server"]
        .as_str()
        .context("case listener missing")?;
    let source = reviewed["source"].as_str().context("case source missing")?;
    let wallet = config["wallet_bindings"][server][source]["wallet"]
        .as_str()
        .context("case wallet binding missing")?;
    let profile = &config["resolved_wallets"][wallet];
    ensure!(
        profile["mode"] == "zcash_rotation",
        "qualification requires a managed payment binding"
    );
    let reserved = crate::payment::SpendPolicy::dollars(
        reviewed["reserve_usdc"]
            .as_str()
            .context("case reservation missing")?,
    )?
    .max_atomic
    .context("qualification requires finite case reservation")?;
    // Frozen historical evidence remains readable; current TOML rejects old names.
    let cap = crate::payment::SpendPolicy::dollars(
        profile
            .get("max_api_payment_usdc")
            .unwrap_or(&Value::Null)
            .as_str()
            .context("pinned wallet cap missing")?,
    )?
    .max_atomic
    .context("qualification requires finite wallet cap")?;
    ensure!(
        reserved >= cap && cap > U256::ZERO,
        "case reservation is below effective payment cap"
    );
    Ok(wallet.to_owned())
}
#[derive(serde::Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ApplicationClaim {
    pub case: String,
    pub session: String,
    pub server: String,
    pub source: String,
    pub tool: String,
    pub mode: String,
    pub started_micros: u64,
}

impl ApplicationClaim {
    pub(super) fn verify(&self, db: &Connection, run: &str) -> Result<()> {
        let stored = events::unique::<Self>(db, run, "application_claim", |claim| {
            claim.case == self.case
        })?;
        let matched = stored.as_ref() == Some(self);
        ensure!(matched, "missing application claim");
        Ok(())
    }
}

impl PaymentContext {
    fn require_claim(&self, db: &Connection) -> Result<()> {
        self.claim.verify(db, &self.guard.binding.run)
    }

    /// A new unsigned attempt may itself reach a free handler. Reuse the run's
    /// current authority/window before starting it; capture grants no renewal.
    pub(crate) async fn check_retry_start(&self) -> Result<()> {
        self.retry_start_at(now).await
    }
    async fn retry_start_at(&self, clock: impl FnOnce() -> Result<i64>) -> Result<()> {
        let context = self.clone();
        let (start, end) = tokio::task::spawn_blocking(move || -> Result<(i64, i64)> {
            let mut connection = context.guard.database()?;
            let db = connection.transaction()?;
            let at = now()?;
            session_authority(&db, &context.guard.binding, at)?;
            context.require_claim(&db)?;
            let (state, start, end): (String, i64, i64) = db.query_row(
                "SELECT execution,window_start,window_end FROM cases WHERE run=?1 AND id=?2",
                params![context.guard.binding.run, context.claim.case],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            ensure!(
                state == "DISPATCHING" && at >= start && at < end,
                "qualification retry is outside its authorized case window"
            );
            Ok((start, end.min(context.guard.binding.expires_at)))
        })
        .await??;
        ensure!(
            (start..end).contains(&clock()?),
            "qualification retry window closed during admission"
        );
        Ok(())
    }
    pub fn elapsed_micros(&self) -> Result<u64> {
        self.guard.elapsed_micros()
    }
    /// Observations may finish after authority expires; they grant no new work.
    pub async fn record_response(
        &self,
        attempt: String,
        signed_request_started_micros: u64,
        response_observed_micros: u64,
        lifecycle: Result<Value>,
        result: &anyhow::Result<reqwest::Response>,
    ) -> Result<()> {
        let context = self.clone();
        let mut receipt = super::receipt::evidence(result);
        receipt["signed_request_started_micros"] = json!(signed_request_started_micros);
        receipt["response_observed_micros"] = json!(response_observed_micros);
        match lifecycle {
            Ok(observation) => receipt["lifecycle"] = observation,
            Err(_) => {
                tracing::warn!(
                    category = "qualification_lifecycle_observation_failed",
                    "post-response lifecycle evidence unavailable; retain payment receipt, do not retry the paid request"
                );
                receipt["lifecycle"] = json!({"status":"unavailable"});
            }
        }
        tokio::task::spawn_blocking(move || context.save_receipt(&attempt, receipt))
            .await
            .context("receipt evidence worker stopped")?
    }
    fn save_receipt(&self, attempt: &str, receipt: Value) -> Result<()> {
        let mut db = self.guard.database()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let run = &self.guard.binding.run;
        events::require_receipt_target(
            &tx,
            run,
            attempt,
            &self.claim.case,
            &self.guard.binding.session,
        )?;
        let exists = events::unique(&tx, run, "application_receipt", |r: &events::AttemptId| {
            r.attempt_id == attempt
        })?
        .is_some();
        ensure!(!exists, "receipt already recorded for attempt");
        let event = events::ApplicationReceipt {
            case: self.claim.case.clone(),
            session: self.guard.binding.session.clone(),
            attempt_id: attempt.to_owned(),
            receipt,
            meaning: Some("unverified seller claim; never releases payment exposure".into()),
        };
        tx.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_receipt',?2,?3)",
            params![
                self.guard.binding.run,
                serde_json::to_string(&event)?,
                now()?
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
    /// Invoked synchronously by the exclusive store worker after local signing
    /// and admission validation, before its financial transaction commits.
    /// A crash between databases can leave an attempted case without a committed
    /// payment; it cannot dispatch an uncorrelated signature or authorize replay.
    pub fn record(&self, attempt: &events::AdmissionEvidence) -> Result<i64> {
        ensure!(
            !self.unsigned && self.guard.managed,
            "qualification_payment_denied: unsigned case cannot sign"
        );
        let mut db = self.guard.database()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let at = now()?;
        let (manifest, pins) = session_authority(&tx, &self.guard.binding, at)?;
        let cases = manifest["cases"]
            .as_array()
            .context("qualification cases missing")?;
        let reviewed = cases
            .iter()
            .find(|c| c["id"] == self.claim.case)
            .context("unreviewed payment case")?;
        ensure!(
            reviewed["unsigned"] == false,
            "qualification unsigned case cannot pay"
        );
        let wallet = reviewed_wallet(&pins, reviewed)?;
        ensure!(
            attempt.pool_name == wallet
                && manifest["start"]["pools"]
                    .as_array()
                    .context("selected pools missing")?
                    .iter()
                    .any(|p| p == &wallet),
            "payment payer is outside reviewed pool binding"
        );
        let amount = super::balance::parse_atomic(&attempt.amount)?;
        let (reservation,state,start,end): (i64,String,i64,i64) = tx.query_row("SELECT reservation,execution,window_start,window_end FROM cases WHERE run=?1 AND id=?2", params![self.guard.binding.run,self.claim.case], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        ensure!(amount > U256::ZERO, "payment exceeds reserved case budget");
        ensure!(
            state == "DISPATCHING" && at >= start && at < end,
            "payment case is outside its execution window"
        );
        self.require_claim(&tx)?;
        let event = events::ApplicationPayment {
            case: self.claim.case.clone(),
            session: self.guard.binding.session.clone(),
            attempt_id: attempt.attempt_id.clone(),
            amount: attempt.amount.clone(),
            address: attempt.address.clone(),
            pool: attempt.pool.clone(),
            pool_name: attempt.pool_name.clone(),
            wallet: attempt.wallet.clone(),
            generation: attempt.generation,
            requirements_hash: attempt.requirements_hash.clone(),
            stage: "signed_admission_pending".into(),
            admission_evidence_version: 2,
            admitted_micros: self.elapsed_micros()?,
            ownership_evidence_version: attempt.ownership_evidence_version,
            payer_role: attempt.payer_role.clone(),
            reserve_slot: attempt.reserve_slot.clone(),
            claim_generation: attempt.claim_generation,
            balance_evidence: attempt.balance_evidence.clone(),
            lifecycle: attempt.lifecycle.clone(),
        };
        let encoded = serde_json::to_string(&event)?;
        // Every authorization consumes this case's existing permit. Earlier
        // attempts remain charged even when another wallet later succeeds.
        tx.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_payment',?2,?3)",
            params![self.guard.binding.run, encoded, at],
        )
        .context("qualification payment already recorded or evidence journal unavailable")?;
        let totals =
            super::budget::admission_totals(&tx, &self.guard.binding.run, &self.claim.case, cases)?;
        ensure!(
            totals.case <= U256::from(u64::try_from(reservation)?),
            "payment exceeds reserved case budget"
        );
        super::budget::check(&tx, &manifest, &totals)?;
        tx.commit()?;
        Ok(end.min(self.guard.binding.expires_at))
    }
}

#[cfg(test)]
pub(crate) async fn managed_claim_fixture() -> (tempfile::TempDir, Claim, PathBuf) {
    let (dir, guard, _db) = tests::fixture(true);
    let path = guard.binding.registry.clone();
    let claim = tests::claim(guard).await;
    (dir, claim, path)
}
#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    pub(super) fn fixture(paid: bool) -> (tempfile::TempDir, Arc<Guard>, Connection) {
        let (dir, guard, db) = super::super::tests::fixture();
        let mut binding = guard.binding.clone();
        db.execute_batch("ALTER TABLE cases ADD COLUMN reservation INTEGER; UPDATE cases SET reservation=20000;
        CREATE UNIQUE INDEX application_payment_attempt_once ON events(run,json_extract(detail,'$.attempt_id')) WHERE kind='application_payment';").unwrap();
        let raw: String = db
            .query_row("SELECT manifest FROM runs", [], |r| r.get(0))
            .unwrap();
        let mut manifest: Value = serde_json::from_str(&raw).unwrap();
        manifest["cases"][0]["unsigned"] = json!(!paid);
        manifest["cases"][0]["reserve_usdc"] = json!("0.02");
        manifest["start"] = json!({"pools":["pool"]});
        db.execute("UPDATE runs SET manifest=?1", [manifest.to_string()])
            .unwrap();
        let raw: String = db
            .query_row("SELECT payload FROM pins", [], |r| r.get(0))
            .unwrap();
        let mut pins: Value = serde_json::from_str(&raw).unwrap();
        pins["resolved_config"] = json!({"resolved_wallets":{"pool":{"mode":"zcash_rotation","max_api_payment_usdc":"0.02"}},"wallet_bindings":{"listener":{"api":{"wallet":"pool"}}}});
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
        (dir, Guard::new(binding, true).unwrap(), db)
    }
    fn attempt(amount: &str) -> events::AdmissionEvidence {
        events::AdmissionEvidence {
            attempt_id: "attempt".into(),
            pool: "pool_uuid".into(),
            pool_name: "pool".into(),
            wallet: "wallet_uuid".into(),
            generation: 0,
            amount: amount.into(),
            address: "0x00".into(),
            requirements_hash: "hash".into(),
            ownership_evidence_version: 1,
            payer_role: "ACTIVE".into(),
            reserve_slot: None,
            claim_generation: None,
            balance_evidence: json!({"schema_version":3,"estimate_atomic":null}),
            lifecycle: json!({"available":false,"reason":"status_observation_unavailable"}),
        }
    }
    pub(super) async fn claim(guard: Arc<Guard>) -> Claim {
        super::super::claim_with(
            guard,
            "listener",
            "read",
            &super::super::tests::args(),
            &super::super::tests::id(),
        )
        .await
        .unwrap()
    }
    #[tokio::test]
    async fn challenge_evidence_is_case_scoped_bounded_and_never_payment_authority() {
        let (_dir, guard, db) = fixture(false);
        let claim = claim(guard).await;
        let headers = reqwest::header::HeaderMap::new();
        record_challenge(&headers).await.unwrap();
        let count = || {
            db.query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_challenge'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(count(), 0);
        claim
            .invoke(async {
                assert!(payment_context().is_err());
                record_challenge(&headers).await.unwrap();
                record_challenge(&headers).await.unwrap();
                record_challenge(&headers).await.unwrap();
            })
            .await;
        assert_eq!(count(), 3);
        let event: String = db
            .query_row(
                "SELECT detail FROM events WHERE kind='application_challenge' ORDER BY seq LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let event: Value = serde_json::from_str(&event).unwrap();
        assert_eq!(event["case"], "case");
        assert_eq!(event["ordinal"], 0);
        assert_eq!(event["observation"]["status"], "header_absent");
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_payment'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
    #[tokio::test]
    async fn ambiguous_claim_cannot_admit_payment_retry_or_observations() {
        for rewrite in [
            r#"UPDATE events SET detail=substr(detail,1,length(detail)-1)||',"session":"different"}' WHERE kind='application_claim'"#,
            "UPDATE events SET detail=json_set(detail,'$.tool','different') WHERE kind='application_claim'",
            "UPDATE events SET detail=json_array(detail->>'case',detail->>'session',detail->>'server',detail->>'source',detail->>'tool',detail->>'mode',detail->>'started_micros') WHERE kind='application_claim'",
        ] {
            let (_dir, guard, db) = fixture(true);
            let claim = claim(guard.clone()).await;
            assert_eq!(db.execute(rewrite, []).unwrap(), 1);
            assert!(
                super::super::claim_with(
                    guard,
                    "listener",
                    "read",
                    &super::super::tests::args(),
                    &super::super::tests::id()
                )
                .await
                .is_err()
            );
            claim
                .invoke(async {
                    let context = payment_context().unwrap().unwrap();
                    assert!(context.check_retry_start().await.is_err());
                    assert!(context.record(&attempt("10000")).is_err());
                    assert!(
                        record_challenge(&reqwest::header::HeaderMap::new())
                            .await
                            .is_err()
                    );
                    assert!(record_help(true, None, None).await.is_err());
                })
                .await;
            let writes:i64=db.query_row("SELECT COUNT(*) FROM events WHERE kind IN ('application_payment','application_challenge','application_help')",[],|r|r.get(0)).unwrap();
            assert_eq!(writes, 0);
            assert_eq!(
                db.query_row(
                    "SELECT COUNT(*) FROM events WHERE kind='application_claim'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                1
            );
        }
    }

    #[tokio::test]
    async fn repeated_wallet_attempts_share_existing_case_permit_and_keep_both_receipts() {
        let (_dir, guard, db) = fixture(true);
        let claim = claim(guard).await;
        claim
            .invoke(async {
                let context = payment_context().unwrap().unwrap();
                let a = attempt("10000");
                context.record(&a).unwrap();
                let mut b = attempt("10000");
                b.attempt_id = "attempt-b".into();
                context.record(&b).unwrap();
                let mut c = attempt("1");
                c.attempt_id = "attempt-c".into();
                assert!(context.record(&c).is_err());
                context
                    .save_receipt("attempt", json!({"classification":"seller_failure"}))
                    .unwrap();
                context
                    .save_receipt("attempt-b", json!({"classification":"seller_success"}))
                    .unwrap();
                assert!(context.save_receipt("attempt", json!({})).is_err());
                context.check_retry_start().await.unwrap();
                let expiry = context.guard.binding.expires_at;
                db.execute("UPDATE cases SET window_end=?1", [expiry + 1])
                    .unwrap();
                assert!(context.retry_start_at(|| Ok(expiry)).await.is_err());
                db.execute("UPDATE cases SET window_end=?1", [expiry - 1])
                    .unwrap();
                assert!(context.retry_start_at(|| Ok(expiry - 1)).await.is_err());
                db.execute("UPDATE cases SET window_end=0", []).unwrap();
                assert!(context.check_retry_start().await.is_err());
            })
            .await;
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM events WHERE kind='application_payment'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM events WHERE kind='application_receipt'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
    }
    #[tokio::test]
    async fn concurrent_api_admissions_share_a_durable_running_budget() {
        let (_dir, guard, db) = fixture(true);
        db.execute(
            "UPDATE runs SET manifest=json_set(manifest,'$.limits.total_test_budget_usdc','0.01')",
            [],
        )
        .unwrap();
        let claim = claim(guard).await;
        claim
            .invoke(async {
                let context = payment_context().unwrap().unwrap();
                let gate = Arc::new(std::sync::Barrier::new(2));
                let mut workers = Vec::new();
                for id in ["first", "second"] {
                    let (context, gate) = (context.clone(), gate.clone());
                    workers.push(tokio::task::spawn_blocking(move || {
                        let mut event = attempt("6000");
                        event.attempt_id = id.into();
                        gate.wait();
                        context.record(&event)
                    }));
                }
                let mut accepted = 0;
                for worker in workers {
                    match worker.await.unwrap() {
                        Ok(_) => accepted += 1,
                        Err(error) => assert!(
                            error
                                .to_string()
                                .contains("qualification_test_budget_exceeded")
                        ),
                    }
                }
                assert_eq!(accepted, 1);
                assert_eq!(super::super::budget::used(&db, Some("run")).unwrap(), 6000);
                // Each admission opens the registry again: earlier accepted work
                // remains charged, without a mutable in-memory counter.
                let mut final_attempt = attempt("4000");
                final_attempt.attempt_id = "remaining".into();
                context.record(&final_attempt).unwrap();
                context
                    .save_receipt("remaining", json!({"classification":"seller_failure"}))
                    .unwrap();
                assert_eq!(super::super::budget::used(&db, Some("run")).unwrap(), 10000);
                let mut over = attempt("1");
                over.attempt_id = "over".into();
                assert!(
                    context
                        .record(&over)
                        .unwrap_err()
                        .to_string()
                        .contains("qualification_test_budget_exceeded")
                );
                assert_eq!(super::super::budget::used(&db, Some("run")).unwrap(), 10000);
            })
            .await;
    }

    #[tokio::test]
    async fn concurrent_runs_share_registry_budget_after_reopening() {
        let (_dir, first, db) = fixture(true);
        db.execute("UPDATE authorizations SET budget=10000", [])
            .unwrap();
        db.execute(
            "UPDATE runs SET manifest=json_set(manifest,'$.limits.total_test_budget_usdc','0.01')",
            [],
        )
        .unwrap();
        db.execute_batch("INSERT INTO runs SELECT 'other',manifest,authorization FROM runs WHERE id='run';
            INSERT INTO pins SELECT 'other',payload,digest,revision FROM pins WHERE run='run';
            INSERT INTO cases SELECT 'other',id,execution,window_start,window_end,reservation FROM cases WHERE run='run';").unwrap();
        let mut binding = first.binding.clone();
        binding.run = "other".into();
        binding.session = "other_session".into();
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('other','application_session',?1,0)",
            [serde_json::to_string(&binding).unwrap()],
        )
        .unwrap();
        let second = Guard::new(binding, true).unwrap();
        let (first, second) = tokio::join!(claim(first), claim(second));
        let first = first
            .invoke(async { payment_context().unwrap().unwrap() })
            .await;
        let second = second
            .invoke(async { payment_context().unwrap().unwrap() })
            .await;
        let contexts = [first, second];
        let gate = Arc::new(std::sync::Barrier::new(2));
        let mut workers = Vec::new();
        for (index, context) in contexts.iter().cloned().enumerate() {
            let gate = gate.clone();
            workers.push(tokio::task::spawn_blocking(move || {
                // The same attempt ID is independent in each run. Each run fits
                // alone, while the shared registry can accept only one.
                gate.wait();
                (index, context.record(&attempt("6000")))
            }));
        }
        let mut accepted = 0;
        let mut refused = None;
        for worker in workers {
            let (index, result) = worker.await.unwrap();
            match result {
                Ok(_) => accepted += 1,
                Err(error) => {
                    assert!(
                        error
                            .to_string()
                            .contains("qualification_test_budget_exceeded: registry")
                    );
                    refused = Some(index);
                }
            }
        }
        assert_eq!(accepted, 1);
        let refused = refused.unwrap();
        drop(db);
        let db = connection(&contexts[0].guard.binding).unwrap();
        assert_eq!(super::super::budget::used(&db, None).unwrap(), 6000);
        for (index, context) in contexts.iter().enumerate() {
            assert_eq!(
                super::super::budget::used(&db, Some(&context.guard.binding.run)).unwrap(),
                if index == refused { 0 } else { 6000 },
                "a refused admission leaves no charge in its run"
            );
        }
        // Reuse the refused attempt ID: its rolled-back admission was never
        // disclosed. Missing receipts for accepted work do not free any budget.
        contexts[refused].record(&attempt("4000")).unwrap();
        assert_eq!(super::super::budget::used(&db, None).unwrap(), 10000);
        for context in contexts {
            let mut over = attempt("1");
            over.attempt_id = "over".into();
            assert!(
                context
                    .record(&over)
                    .unwrap_err()
                    .to_string()
                    .contains("qualification_test_budget_exceeded: registry")
            );
        }
        assert_eq!(super::super::budget::used(&db, None).unwrap(), 10000);
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_payment'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn accepted_store_work_retains_case_context_and_journals_once_before_commit() {
        let (_dir, guard, db) = fixture(true);
        let claim = claim(guard).await;
        claim
            .invoke(async {
                assert!(!unsigned_case());
                let context = payment_context().unwrap().unwrap();
                tokio::task::spawn_blocking(move || {
                    assert!(context.record(&attempt("20001")).is_err());
                    let mut wrong = attempt("1");
                    wrong.pool_name = "other".into();
                    assert!(context.record(&wrong).is_err());
                    context.record(&attempt("1")).unwrap();
                    assert!(context.record(&attempt("1")).is_err());
                })
                .await
                .unwrap();
            })
            .await;
        assert!(payment_context().unwrap().is_none());
        let raw: String = db
            .query_row(
                "SELECT detail FROM events WHERE kind='application_payment'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let event: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(event["case"], "case");
        assert_eq!(event["amount"], "1");
        assert_eq!(event["stage"], "signed_admission_pending");
        assert_eq!(event["admission_evidence_version"], 2);
        assert!(event["admitted_micros"].as_u64().is_some());
        claim.finish(false, None).await.unwrap();
    }
    #[tokio::test]
    async fn receipt_observation_is_correlated_unique_and_survives_revocation() {
        let (_dir, guard, db) = fixture(true);
        let claim = claim(guard).await;
        claim
            .invoke(async {
                let context = payment_context().unwrap().unwrap();
                let receipt = json!({"classification":"missing"});
                assert!(context.save_receipt("attempt", receipt.clone()).is_err());
                context.record(&attempt("1")).unwrap();
                assert!(context.save_receipt("wrong", receipt.clone()).is_err());
                db.execute("INSERT INTO authorizations(id,seq,budget) VALUES('revoked',2,100000000)", [])
                    .unwrap();
                let started = context.elapsed_micros().unwrap();
                context
                    .record_response(
                        "attempt".into(),
                        started,
                        context.elapsed_micros().unwrap(),
                        Ok(json!({"observed_micros":context.elapsed_micros().unwrap(),"state":{"pools":[]}})),
                        &Err(anyhow::anyhow!("fixture transport failure")),
                    )
                    .await
                    .unwrap();
                assert!(context.save_receipt("attempt", receipt).is_err());
            })
            .await;
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_receipt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        let raw: String = db
            .query_row(
                "SELECT detail FROM events WHERE kind='application_receipt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let event: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(event["receipt"]["classification"], "transport_unknown");
        let started = event["receipt"]["signed_request_started_micros"]
            .as_u64()
            .unwrap();
        assert!(
            event["receipt"]["response_observed_micros"]
                .as_u64()
                .unwrap()
                >= started
        );
    }
    #[tokio::test]
    async fn lifecycle_observation_failure_preserves_the_payment_receipt() {
        use base64::Engine as _;
        let (_dir, guard, db) = fixture(true);
        let claim = claim(guard).await;
        claim
            .invoke(async {
                let context = payment_context().unwrap().unwrap();
                context.record(&attempt("1")).unwrap();
                let transaction = format!("0x{:064x}", 1);
                let header = base64::engine::general_purpose::STANDARD.encode(
                    json!({"success":true,"network":"eip155:8453","transaction":transaction})
                        .to_string(),
                );
                let response = reqwest::Response::from(
                    axum::http::Response::builder()
                        .status(200)
                        .header("payment-response", header)
                        .body("")
                        .unwrap(),
                );
                let state = tempfile::tempdir().unwrap();
                let store = crate::rotation::store::Store::create(
                    &state.path().join("state"),
                    &state.path().join("key"),
                    1,
                    b"fixture",
                )
                .unwrap();
                let corrupt =
                    rusqlite::Connection::open(state.path().join("state/state.sqlite")).unwrap();
                corrupt.execute_batch("PRAGMA user_version=22").unwrap();
                let lifecycle = store.qualification_lifecycle();
                assert!(
                    lifecycle.is_err(),
                    "fixture must exercise an actual lifecycle projection failure"
                );
                let started = context.elapsed_micros().unwrap();
                context
                    .record_response(
                        "attempt".into(),
                        started,
                        context.elapsed_micros().unwrap(),
                        lifecycle,
                        &Ok(response),
                    )
                    .await
                    .unwrap();
                let raw: String = db
                    .query_row(
                        "SELECT detail FROM events WHERE kind='application_receipt'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let event: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(event["receipt"]["classification"], "seller_success");
                assert_eq!(event["receipt"]["transaction"], transaction);
                assert_eq!(event["receipt"]["lifecycle"]["status"], "unavailable");
                assert_eq!(
                    super::super::budget::used(&db, None).unwrap(),
                    1,
                    "unavailable lifecycle cannot release the admitted charge"
                );
            })
            .await;
    }
    #[tokio::test]
    async fn concurrent_unsigned_and_paid_scopes_do_not_leak_payment_permission() {
        let (_unsigned_dir, unsigned, _) = fixture(false);
        let (_paid_dir, paid, _) = fixture(true);
        let unsigned = claim(unsigned).await;
        let paid = claim(paid).await;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        tokio::join!(
            unsigned.invoke(async {
                barrier.wait().await;
                assert!(unsigned_case());
                assert!(payment_context().is_err());
            }),
            paid.invoke(async {
                barrier.wait().await;
                assert!(!unsigned_case());
                assert!(payment_context().unwrap().is_some());
            }),
        );
        assert!(!unsigned_case());
    }
    #[tokio::test]
    async fn direct_owned_task_preserves_unsigned_and_paid_case_identity() {
        for managed in [false, true] {
            let (_dir, guard, _) = fixture(managed);
            let claim = claim(guard).await;
            let owner = crate::server::work::Work::default();
            // Construction outside a case grants no context; the first poll
            // inside the case must capture its actual authority.
            let owned = crate::payment::ownership::run(&owner, async move {
                (
                    capture_case().unwrap(),
                    unsigned_case(),
                    payment_context().is_ok(),
                )
            });
            claim
                .invoke(async {
                    let original = capture_case().unwrap();
                    let (inherited, unsigned, payment_allowed) = owned.await.unwrap();
                    assert_eq!(inherited.claim.case, original.claim.case);
                    assert!(Arc::ptr_eq(&inherited.guard, &original.guard));
                    assert_eq!(unsigned, !managed);
                    assert_eq!(payment_allowed, managed);
                })
                .await;
            owner.drain().await;
        }
        assert!(capture_case().is_none());
    }
    #[tokio::test]
    async fn revocation_between_claim_and_admission_refuses_payment_correlation() {
        let (_dir, guard, db) = fixture(true);
        let claim = claim(guard).await;
        db.execute(
            "INSERT INTO authorizations(id,seq,budget) VALUES('revoked',2,100000000)",
            [],
        )
        .unwrap();
        claim
            .invoke(async {
                assert!(
                    payment_context()
                        .unwrap()
                        .unwrap()
                        .record(&attempt("1"))
                        .is_err()
                );
            })
            .await;
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_payment'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
    #[tokio::test]
    async fn unsigned_case_on_managed_client_never_loads_a_candidate_or_retries_402() {
        use crate::{
            payment::{PaidClient, SpendPolicy},
            rotation::{
                base::BaseRpc,
                manager::ManagedPool,
                store::{Store, StoreHandle},
            },
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_dir, guard, db) = fixture(false);
        let claim = claim(guard).await;
        let wallet_dir = tempfile::tempdir().unwrap();
        let store = Store::create(
            &wallet_dir.path().join("state"),
            &wallet_dir.path().join("key"),
            1,
            b"fixture",
        )
        .unwrap();
        let (handle, worker) = StoreHandle::spawn(store);
        let pool = ManagedPool::new(
            handle,
            "nonexistent_pool".into(),
            BaseRpc::new("http://127.0.0.1:1").unwrap(),
            SpendPolicy::dollars("1").unwrap(),
        )
        .unwrap();
        let client =
            PaidClient::managed(Arc::new(pool)).with_transport(crate::network::HttpPolicy {
                allow_http1: true,
                allow_tls12: false,
            });
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = requests.clone();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let observed = observed.clone();
                async move {
                    assert!(!headers.contains_key("payment-signature"));
                    observed.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::PAYMENT_REQUIRED
                }
            }),
        );
        let listener = crate::test_tls::listener().await;
        let url = format!("https://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let error = claim
            .invoke(client.execute_response(crate::catalog::RoutedRequest {
                json_media_type: None,
                headers: Default::default(),
                method: "GET".into(),
                url,
                query: Default::default(),
                body: None,
            }))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("qualification_payment_denied"),
            "{error:#}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let raw: String = db
            .query_row(
                "SELECT detail FROM events WHERE kind='application_challenge'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let event: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(event["observation"]["status"], "header_absent");
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_payment'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        drop(client);
        worker.await.unwrap();
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn relay_rechecks_case_window_after_origin_retry_after() {
        if std::env::var_os("TREAZURY_QUALIFIED_RELAY_WINDOW_CHILD").is_some() {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(relay_window_fixture());
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "qualification::payment::tests::relay_rechecks_case_window_after_origin_retry_after",
                "--nocapture",
            ])
            .env("TREAZURY_QUALIFIED_RELAY_WINDOW_CHILD", "1")
            .output()
            .unwrap();
        crate::exact::assert_passed(&output);
    }

    async fn relay_window_fixture() {
        use crate::{
            network::{Mode, NetworkContext, NetworkPolicy},
            payment::{PaidClient, Payer, SpendPolicy},
            test_socks::{Fault, Socks},
        };
        use axum::{
            http::StatusCode,
            response::IntoResponse,
            routing::{get, post},
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (_dir, guard, db) = fixture(true);
        let claim = claim(guard.clone()).await;
        let expire = Arc::new(AtomicBool::new(false));
        let origin_calls = Arc::new(AtomicUsize::new(0));
        let (expires, observed, binding) =
            (expire.clone(), origin_calls.clone(), guard.binding.clone());
        let origin = axum::Router::new().route(
            "/read",
            get(move |headers: axum::http::HeaderMap| {
                let (expires, observed, binding) =
                    (expires.clone(), observed.clone(), binding.clone());
                async move {
                    assert!(!headers.contains_key("payment-signature"));
                    observed.fetch_add(1, Ordering::SeqCst);
                    if expires.load(Ordering::SeqCst) {
                        // A two-second absolute case window ends during the valid
                        // origin-requested delay, before the first relay exchange.
                        connection(&binding)
                            .unwrap()
                            .execute("UPDATE cases SET window_end=?1", [now().unwrap() + 2])
                            .unwrap();
                    }
                    (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "2")]).into_response()
                }
            }),
        );
        let (origin_address, origin_task) = crate::test_tls::serve(origin).await;
        let relay_calls = Arc::new(AtomicUsize::new(0));
        let seen = relay_calls.clone();
        let relay = axum::Router::new().route("/curl", post(move |headers: axum::http::HeaderMap, axum::Json(request): axum::Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                assert!(!headers.contains_key("payment-signature"), "free relay must not sign");
                assert_eq!(request["method"], "GET");
                axum::Json(json!({"url":request["url"],"method":"GET","statusCode":200,"headers":{"content-type":"text/plain"},"body":"complete free relay result","redirectChain":[],"error":null}))
            }
        }));
        let listener = crate::test_tls::listener().await;
        let relay_address = listener.local_addr().unwrap();
        let relay_task = tokio::spawn(async move {
            axum::serve(listener, relay).await.unwrap();
        });
        let socks = Socks::start(
            std::collections::BTreeMap::from([
                ("api.example.com".into(), origin_address),
                ("127.0.0.1".into(), relay_address),
            ]),
            Fault::None,
        )
        .await;
        crate::network::install_test_context(
            NetworkContext::new(NetworkPolicy {
                mode: Mode::Tor,
                socks_endpoint: Some(socks.address.into()),
                tor_isolation_retries: Some(0),
                cover_traffic_enabled: Some(false),
                ..Default::default()
            })
            .unwrap()
            .with_test_root(crate::test_tls::CA),
        );
        let relay = Arc::new(
            crate::discovery_relay::SearchRelay::fixture(
                format!("https://{relay_address}/curl"),
                Default::default(),
            )
            .with_policy(crate::discovery_relay::Policy {
                api_requests: true,
                ..Default::default()
            }),
        );
        // No managed pool, wallet allocation, or funding service is constructed.
        let client = PaidClient::new(
            Payer::new(
                &format!("{:064x}", 1),
                SpendPolicy::dollars("0.01").unwrap(),
            )
            .unwrap(),
        )
        .with_document_relay(Some(relay));
        let route = || crate::catalog::RoutedRequest {
            json_media_type: None,
            headers: Default::default(),
            method: "GET".into(),
            url: "https://api.example.com/read".into(),
            query: Default::default(),
            body: None,
        };
        let positive = claim
            .invoke(client.execute_response(route()))
            .await
            .unwrap();
        assert_eq!(positive.bytes, b"complete free relay result");
        assert!(!positive.paid_submission);
        assert!(!positive.relay_payment_may_have_occurred);
        assert_eq!(
            relay_calls.load(Ordering::SeqCst),
            1,
            "current case must dispatch the configured relay"
        );

        expire.store(true, Ordering::SeqCst);
        let error = claim
            .invoke(client.execute_response(route()))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("qualification_authority"),
            "{error:#}"
        );
        assert!(!crate::payment::may_have_charged(&error));
        assert_eq!(origin_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            relay_calls.load(Ordering::SeqCst),
            1,
            "expired case must start zero new unsigned or signed relay HTTP requests"
        );
        let options = crate::discovery_relay::document::Options::new(
            "https://api.example.com/read",
            crate::network::IsolationId::discovery("https://api.example.com/read").unwrap(),
            1024,
            "max_help_bytes",
        );
        let document_error = claim
            .invoke(crate::discovery_relay::document::origin(&options))
            .await
            .unwrap_err();
        assert!(document_error.error.is::<RetryAuthorityDenied>());
        assert!(!document_error.fallback);
        assert_eq!(
            origin_calls.load(Ordering::SeqCst),
            2,
            "expired original document reads must not start HTTP"
        );

        // The first original API request can also wait on existing exchange
        // capacity. Observe its first acquired permit to prove it has entered
        // admission, then expire its authority before releasing the second.
        expire.store(false, Ordering::SeqCst);
        db.execute("UPDATE cases SET window_end=?1", [now().unwrap() + 600])
            .unwrap();
        let entered = Arc::new(crate::network::DiscoveryCapacity::new(1));
        let blocked = Arc::new(crate::network::DiscoveryCapacity::new(1));
        let gated = client
            .clone()
            .with_attempt_capacity(&[entered.clone(), blocked.clone()]);
        let control = claim.invoke(gated.execute_response(route())).await.unwrap();
        assert_eq!(control.bytes, b"complete free relay result");
        assert_eq!(origin_calls.load(Ordering::SeqCst), 3);
        assert_eq!(relay_calls.load(Ordering::SeqCst), 2);
        let holder_url = "https://capacity-holder.example.com/";
        let holder_transport = crate::network::global()
            .http_participating(
                &crate::network::IsolationId::discovery(holder_url).unwrap(),
                holder_url,
                None,
                true,
                Default::default(),
            )
            .unwrap();
        let held = blocked.acquire(&holder_transport).await.unwrap();
        assert!(held.is_some());
        let request = route();
        let pending =
            tokio::spawn(async move { claim.invoke(gated.execute_response(request)).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while entered.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!pending.is_finished());
        db.execute("UPDATE cases SET window_end=0", []).unwrap();
        drop(held);
        let queued_error = pending.await.unwrap().unwrap_err();
        assert!(
            queued_error.is::<RetryAuthorityDenied>(),
            "{queued_error:#}"
        );
        assert!(!crate::payment::may_have_charged(&queued_error));
        client.drain().await;
        assert_eq!(
            origin_calls.load(Ordering::SeqCst),
            3,
            "an expired first request must not send after capacity admission"
        );
        assert_eq!(
            relay_calls.load(Ordering::SeqCst),
            2,
            "local authority denial must not buy relay delivery"
        );
        assert_eq!(entered.available_permits(), 1);
        assert_eq!(blocked.available_permits(), 1);
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_payment'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            db.query_row("SELECT execution FROM cases LIMIT 1", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "DISPATCHING",
            "retained accepted case is not abandoned or reported complete"
        );
        origin_task.abort();
        relay_task.abort();
    }

    #[tokio::test]
    async fn raw_attempt_numeric_domain_refusals_leave_no_charge_and_leading_zeros_survive() {
        let (_dir, guard, db) = fixture(true);
        let claim = claim(guard).await;
        claim
            .invoke(async {
                let context = payment_context().unwrap().unwrap();
                for (index, amount) in [
                    "+1",
                    "1_0",
                    "0x1",
                    "0o1",
                    "0b1",
                    "",
                    "_",
                    "18446744073709551616",
                ]
                .into_iter()
                .enumerate()
                {
                    let mut bad = attempt(amount);
                    bad.attempt_id = format!("invalid-{index}");
                    assert!(
                        context.record(&bad).is_err(),
                        "raw attempt {amount:?} must not gain authority via U256 conversion"
                    );
                }
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM events WHERE kind='application_payment'",
                        [],
                        |row| row.get::<_, i64>(0)
                    )
                    .unwrap(),
                    0
                );
                let mut accepted = attempt("0001");
                accepted.attempt_id = "leading-zero".into();
                context.record(&accepted).unwrap();
            })
            .await;
        let raw: String = db
            .query_row(
                "SELECT detail FROM events WHERE kind='application_payment'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&raw).unwrap()["amount"],
            "0001",
            "accepted raw evidence is not rewritten"
        );
        assert_eq!(super::super::budget::used(&db, None).unwrap(), 1);
        claim.finish(false, None).await.unwrap();
        assert_eq!(
            super::super::budget::used(&db, None).unwrap(),
            1,
            "failed case does not release accepted charge"
        );
    }

    #[tokio::test]
    async fn unassigned_current_payment_rolls_back_another_admission() {
        for damaged in [
            "json_remove(detail,'$.case')",
            "json_set(detail,'$.case',NULL)",
            "json_set(detail,'$.case','')",
            "json_set(detail,'$.case','absent')",
            "json_set(detail,'$.case','free')",
        ] {
            let (_dir, guard, db) = fixture(true);
            let claim = claim(guard).await;
            db.execute("UPDATE runs SET manifest=json_insert(manifest,'$.cases[#]',json_set(json_extract(manifest,'$.cases[0]'),'$.id','free','$.unsigned',json('true')))",[]).unwrap();
            claim.invoke(async {
                let context=payment_context().unwrap().unwrap();
                context.record(&attempt("20000")).unwrap();
                assert_eq!(db.execute(&format!("UPDATE events SET detail={damaged} WHERE kind='application_payment'"),[]).unwrap(),1);
                let mut next=attempt("1");
                next.attempt_id="other".into();
                assert!(context.record(&next).is_err());
                assert_eq!(super::super::budget::used(&db,None).unwrap(),20000);
                assert_eq!(db.query_row("SELECT COUNT(*) FROM events WHERE kind='application_payment'", [],|row|row.get::<_,i64>(0)).unwrap(),1);
            }).await;
        }
    }

    #[tokio::test]
    async fn historical_plus_domain_depends_on_original_case_scope_and_rolls_back_refusals() {
        for (run, case, accepted) in [
            (Some("run"), "case", false),
            (Some("run"), "other", true),
            (Some("other"), "case", true),
            (None, "case", true),
        ] {
            let (_dir, guard, db) = fixture(true);
            let claim = claim(guard).await;
            db.execute("UPDATE runs SET manifest=json_insert(manifest,'$.cases[#]',json_set(json_extract(manifest,'$.cases[0]'),'$.id','other'))",[]).unwrap();
            let history =
                json!({"case":case,"amount":"+1","attempt_id":"previous","stage":"unknown"});
            db.execute(
                "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_payment',?2,1)",
                params![run, history.to_string()],
            )
            .unwrap();
            claim
                .invoke(async {
                    assert_eq!(
                        payment_context()
                            .unwrap()
                            .unwrap()
                            .record(&attempt("1"))
                            .is_ok(),
                        accepted
                    );
                })
                .await;
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM events WHERE kind='application_payment'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                1 + i64::from(accepted)
            );
            assert_eq!(
                super::super::budget::used(&db, None).unwrap(),
                1 + u64::from(accepted)
            );
            claim.finish(false, None).await.unwrap();
            assert_eq!(
                super::super::budget::used(&db, None).unwrap(),
                1 + u64::from(accepted)
            );
        }
    }
}
