//! Fair, bounded receipt verification during managed reconciliation, outside the payer gate.
use super::*;
use crate::rotation::{
    base::{BaseRpc, TransferExpectation, TransferProof},
    store::StoreHandle,
};
use std::collections::BTreeMap;

pub async fn reconcile_debit(base: &BaseRpc, store: &StoreHandle, pool: &str) -> Result<()> {
    let Some(guard) = active_guard().filter(|g| g.managed).cloned() else {
        return Ok(());
    };
    let binding = guard.clone();
    let pool = pool.to_owned();
    let candidate = tokio::task::spawn_blocking(move || candidate(&binding, &pool))
        .await?
        .inspect_err(|_| observation_failed("receipt_selection"))?;
    let Some(candidate) = candidate else {
        return Ok(());
    };
    let snapshot = store.call(|s| s.qualification_state()).await?;
    let binding = guard.clone();
    let (candidate, expected) = tokio::task::spawn_blocking(move || {
        let expected = checked_expectation(&binding, &candidate, &snapshot)?;
        Ok::<_, anyhow::Error>((candidate, expected))
    })
    .await??;
    let result = base.verify_transfer(&expected).await;
    let binding = guard.clone();
    tokio::task::spawn_blocking(move || record(&binding, &candidate, Check::Transfer(result)))
        .await??;
    Ok(())
}
fn observation_failed(stage: &'static str) {
    tracing::warn!(
        category = "qualification_debit_observation_failed",
        stage,
        "qualification receipt observation failed before RPC verification; payment evidence remains incomplete, no paid retry is permitted"
    );
}
struct Candidate {
    payment: events::ApplicationPayment,
    receipt: events::ApplicationReceipt,
}
fn candidate(guard: &Guard, pool: &str) -> Result<Option<Candidate>> {
    let mut db = guard.database()?;
    let binding = &guard.binding;
    // One receipt per reconciliation pass. Oldest checked goes last, so a missing
    // receipt cannot indefinitely starve later payments in the same pool.
    let tx = db.transaction()?;
    let run = &binding.run;
    let mut last = BTreeMap::new();
    events::visit(
        &tx,
        run,
        "application_debit_check",
        |seq, _, e: events::ApplicationDebitCheck| {
            last.insert(e.attempt_id, seq);
            Ok(())
        },
    )?;
    let mut pending = BTreeMap::new();
    events::visit(
        &tx,
        run,
        "application_payment",
        |seq, _, p: events::ApplicationPayment| {
            if p.pool == pool {
                let key = (*last.get(&p.attempt_id).unwrap_or(&0), seq);
                ensure!(
                    pending.insert(p.attempt_id.clone(), (key, p)).is_none(),
                    "duplicate payment attempt"
                );
            }
            Ok(())
        },
    )?;
    events::visit(
        &tx,
        run,
        "application_debit_verified",
        |_, _, e: events::ApplicationDebitCheck| {
            pending.remove(&e.attempt_id);
            Ok(())
        },
    )?;
    let mut best: Option<((i64, i64), i64, String, events::ApplicationReceipt)> = None;
    let mut count = 0;
    events::visit(
        &tx,
        run,
        "application_receipt",
        |seq, _, r: events::ApplicationReceipt| {
            if let Some((key, payment)) = pending.get(&r.attempt_id)
                && r.case == payment.case
                && r.receipt["classification"] == "seller_success"
            {
                count += 1;
                ensure!(
                    count <= 10000,
                    "debit verification queue exceeds 10000 receipts"
                );
                let order = (*key, seq);
                if best
                    .as_ref()
                    .is_none_or(|(old_key, old_seq, _, _)| order < (*old_key, *old_seq))
                {
                    let id = r.attempt_id.clone();
                    best = Some((*key, seq, id, r));
                }
            }
            Ok(())
        },
    )?;
    if count > 1 {
        tracing::info!(
            pending_receipts = count,
            checked_per_pass = 1,
            "qualification debit verification backlog; remaining receipts stay queued for later reconciliation passes"
        );
    }
    Ok(best.map(|(_, _, id, receipt)| {
        let (_, payment) = pending.remove(&id).expect("selected pending payment");
        Candidate { payment, receipt }
    }))
}

struct PaymentRef<'a> {
    case: &'a str,
    session: &'a str,
    attempt_id: &'a str,
    pool: &'a str,
    wallet: &'a str,
    generation: i64,
    amount: &'a str,
    requirements_hash: &'a str,
    address: &'a str,
}

struct ReceiptRef<'a> {
    case: &'a str,
    session: &'a str,
    attempt_id: &'a str,
    receipt: &'a Value,
}

fn expectation(
    payment: PaymentRef<'_>,
    receipt: ReceiptRef<'_>,
    snapshot: &state::QualificationState,
) -> Result<TransferExpectation> {
    for (field, p, r) in [
        ("case", payment.case, receipt.case),
        ("attempt_id", payment.attempt_id, receipt.attempt_id),
        ("session", payment.session, receipt.session),
    ] {
        ensure!(
            !p.is_empty() && p == r,
            "receipt correlation missing or mismatched: {field}"
        );
    }
    ensure!(
        receipt.receipt["classification"] == "seller_success"
            && receipt.receipt["network"] == "eip155:8453",
        "receipt is not a successful Base seller claim"
    );
    let mut attempts = snapshot
        .payment_attempts
        .iter()
        .filter(|a| a.id == payment.attempt_id);
    let attempt = attempts.next().context("receipt payment attempt missing")?;
    ensure!(
        attempts.next().is_none(),
        "duplicate receipt payment attempt"
    );
    ensure!(
        payment.pool == attempt.pool,
        "receipt admission differs from journal: pool"
    );
    ensure!(
        payment.wallet == attempt.wallet,
        "receipt admission differs from journal: wallet"
    );
    ensure!(
        payment.generation == attempt.generation,
        "receipt admission differs from journal: generation"
    );
    ensure!(
        payment.amount == attempt.amount,
        "receipt admission differs from journal: amount"
    );
    ensure!(
        attempt.requirements_hash.as_deref() == Some(payment.requirements_hash),
        "receipt admission differs from journal: requirements_hash"
    );
    ensure!(
        matches!(attempt.state.as_str(), "POSSIBLY_SUBMITTED" | "RESOLVED"),
        "receipt has no journaled authorization"
    );
    let payer = attempt.payer.as_deref().context("payer missing")?.parse()?;
    let admitted: alloy_primitives::Address = payment.address.parse()?;
    ensure!(payer == admitted, "receipt payer differs from admission");
    if let Some(claimed) = receipt.receipt.get("payer") {
        let claimed: alloy_primitives::Address = claimed
            .as_str()
            .context("receipt payer malformed")?
            .parse()?;
        ensure!(payer == claimed, "seller receipt names a different payer");
    }
    let amount = super::balance::parse_atomic(&attempt.amount)?;
    ensure!(
        amount > alloy_primitives::U256::ZERO,
        "zero expected payment amount"
    );
    Ok(TransferExpectation {
        transaction: receipt.receipt["transaction"]
            .as_str()
            .context("receipt transaction missing")?
            .parse()?,
        payer,
        payee: attempt.payee.as_deref().context("payee missing")?.parse()?,
        amount,
        nonce: attempt.nonce.as_deref().context("nonce missing")?.parse()?,
    })
}

pub(crate) fn receipt_expectation_typed(
    payment: &events::ApplicationPayment,
    receipt: &events::ApplicationReceipt,
    snapshot: &state::QualificationState,
) -> Result<TransferExpectation> {
    expectation(
        PaymentRef {
            case: &payment.case,
            session: &payment.session,
            attempt_id: &payment.attempt_id,
            pool: &payment.pool,
            wallet: &payment.wallet,
            generation: i64::try_from(payment.generation)?,
            amount: &payment.amount,
            requirements_hash: &payment.requirements_hash,
            address: &payment.address,
        },
        ReceiptRef {
            case: &receipt.case,
            session: &receipt.session,
            attempt_id: &receipt.attempt_id,
            receipt: &receipt.receipt,
        },
        snapshot,
    )
}

/// Construct a read-only chain query from correlated admission, seller receipt,
/// and public durable journal evidence. This grants no execution authority and
/// neither opens keys nor changes payment state. The caller must authenticate
/// the run/treasury provenance before accepting a returned chain proof.
pub fn receipt_expectation(
    payment: &Value,
    receipt: &Value,
    snapshot: &state::QualificationState,
) -> Result<TransferExpectation> {
    fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
        value[name]
            .as_str()
            .with_context(|| format!("receipt correlation missing or mismatched: {name}"))
    }
    expectation(
        PaymentRef {
            case: field(payment, "case")?,
            session: field(payment, "session")?,
            attempt_id: field(payment, "attempt_id")?,
            pool: payment["pool"]
                .as_str()
                .context("receipt admission differs from journal: pool")?,
            wallet: payment["wallet"]
                .as_str()
                .context("receipt admission differs from journal: wallet")?,
            generation: payment["generation"]
                .as_i64()
                .context("receipt admission differs from journal: generation")?,
            amount: payment["amount"]
                .as_str()
                .context("receipt admission differs from journal: amount")?,
            requirements_hash: payment["requirements_hash"]
                .as_str()
                .context("receipt admission differs from journal: requirements_hash")?,
            address: payment["address"]
                .as_str()
                .context("admitted address missing")?,
        },
        ReceiptRef {
            case: field(receipt, "case")?,
            session: field(receipt, "session")?,
            attempt_id: field(receipt, "attempt_id")?,
            receipt: &receipt["receipt"],
        },
        snapshot,
    )
}
// Invalid seller claims remain incomplete, but must take their turn in the same
// durable fair queue as pending and unavailable chain observations. Persist only
// a fixed category, never untrusted receipt or error prose.
fn checked_expectation(
    guard: &Guard,
    candidate: &Candidate,
    snapshot: &state::QualificationState,
) -> Result<TransferExpectation> {
    match receipt_expectation_typed(&candidate.payment, &candidate.receipt, snapshot) {
        Ok(expected) => Ok(expected),
        Err(error) => {
            observation_failed("journal_validation");
            record(guard, candidate, Check::Invalid)?;
            Err(error)
        }
    }
}
enum Check {
    Invalid,
    Transfer(Result<Option<TransferProof>>),
}
fn record(guard: &Guard, candidate: &Candidate, result: Check) -> Result<()> {
    let mut db = guard.database()?;
    let binding = &guard.binding;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (status, reason, proof) = match result {
        Check::Invalid => ("invalid", Some("journal_validation".to_owned()), None),
        Check::Transfer(Ok(Some(proof))) => ("verified", None, Some(proof)),
        Check::Transfer(Ok(None)) => ("pending", None, None),
        Check::Transfer(Err(error)) => (
            "unavailable",
            Some(crate::rotation::base::safe_diagnostic(&error).to_owned()),
            None,
        ),
    };
    let mut event = events::ApplicationDebitCheck {
        case: candidate.payment.case.clone(),
        session: candidate.payment.session.clone(),
        attempt_id: candidate.payment.attempt_id.clone(),
        status: status.to_owned(),
        reason,
        proof: None,
        producer: None,
        observation: None,
    };
    tx.execute(
        "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_debit_check',?2,?3)",
        params![binding.run, serde_json::to_string(&event)?, now()?],
    )?;
    if let Some(proof) = proof {
        let exists = events::debit_verified(&tx, &binding.run, &event.attempt_id)?;
        if !exists {
            event.proof = Some(proof);
            tx.execute(
                "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_debit_verified',?2,?3)",
                params![binding.run, serde_json::to_string(&event)?, now()?],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snapshot_with_attempts(attempts: Vec<state::PaymentAttempt>) -> state::QualificationState {
        state::QualificationState {
            wallet_observations: Vec::new(),
            lifecycle: state::LifecycleSnapshot {
                schema_version: 2,
                state_schema_version: 23,
                treasury_id: "treasury".into(),
                pools: Vec::new(),
                funding_jobs: Vec::new(),
                source_operations: Vec::new(),
                reserve_releases: Vec::new(),
            },
            treasury_status: crate::rotation::store::Status {
                schema_version: 2,
                state_schema_version: 23,
                treasury_id: "treasury".into(),
                birthday: 0,
                snapshot_revision: 1,
                pools: Vec::new(),
                sync: None,
                outgoing_pending: false,
                sync_complete: false,
                treasury_operations: Vec::new(),
                funding_jobs: Vec::new(),
                reserve_releases: Vec::new(),
            },
            payment_attempts: attempts,
            payment_resolutions: Vec::new(),
            source_preparations: Vec::new(),
            pending_source_operations: Vec::new(),
            unprepared_archives: Vec::new(),
        }
    }
    fn add(db: &Connection, id: &str, session: &str) -> state::PaymentAttempt {
        let payment = json!({"case":id,"attempt_id":id,"session":session,"pool":"pool","wallet":"w","generation":0,
            "amount":"7","address":format!("0x{:040x}",1),"requirements_hash":"requirements","pool_name":"pool","stage":"signed_admission_pending","admitted_micros":1,"admission_evidence_version":2,"ownership_evidence_version":1,"payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":3,"estimate_atomic":null},"lifecycle":{"available":false,"reason":"status_observation_unavailable"}});
        let receipt = json!({"case":id,"attempt_id":id,"session":session,
            "receipt":{"classification":"seller_success","network":"eip155:8453","transaction":format!("0x{:064x}",2)}});
        for (kind, event) in [
            ("application_payment", payment.clone()),
            ("application_receipt", receipt),
        ] {
            db.execute(
                "INSERT INTO events(run,kind,detail,at) VALUES('run',?1,?2,1)",
                params![kind, event.to_string()],
            )
            .unwrap();
        }
        state::PaymentAttempt {
            id: id.into(),
            pool: "pool".into(),
            wallet: "w".into(),
            generation: 0,
            amount: "7".into(),
            requirements_hash: Some("requirements".into()),
            state: "POSSIBLY_SUBMITTED".into(),
            payer: Some(format!("0x{:040x}", 1)),
            payee: Some(format!("0x{:040x}", 3)),
            nonce: Some(format!("0x{:064x}", 4)),
            valid_after: None,
            valid_before: None,
        }
    }
    #[test]
    fn detached_receipt_observation_requires_complete_unique_correlation() {
        let (_dir, guard, db) = super::super::tests::fixture();
        let attempt = add(&db, "first", &guard.binding.session);
        let selected = candidate(&guard, "pool").unwrap().unwrap();
        let selected_payment = serde_json::to_value(&selected.payment).unwrap();
        let selected_receipt = serde_json::to_value(&selected.receipt).unwrap();
        let snapshot = snapshot_with_attempts(vec![attempt.clone()]);
        let check = |payment: &Value, receipt: &Value, state: &state::QualificationState| {
            receipt_expectation(payment, receipt, state)
        };
        check(&selected_payment, &selected_receipt, &snapshot).unwrap();
        for field in ["case", "attempt_id", "session"] {
            let mut receipt = selected_receipt.clone();
            receipt[field] = json!("another");
            assert!(
                check(&selected_payment, &receipt, &snapshot).is_err(),
                "{field}"
            );
            let mut payment = selected_payment.clone();
            payment.as_object_mut().unwrap().remove(field);
            receipt.as_object_mut().unwrap().remove(field);
            assert!(
                check(&payment, &receipt, &snapshot).is_err(),
                "missing {field}"
            );
        }
        for (field, value) in [
            ("classification", json!("seller_failure")),
            ("network", json!("eip155:1")),
            ("network", Value::Null),
            ("payer", json!(format!("0x{:040x}", 9))),
            ("transaction", json!("malformed")),
        ] {
            let mut receipt = selected_receipt.clone();
            receipt["receipt"][field] = value;
            assert!(
                check(&selected_payment, &receipt, &snapshot).is_err(),
                "{field}"
            );
        }
        let duplicate = snapshot_with_attempts(vec![attempt.clone(), attempt]);
        assert!(check(&selected_payment, &selected_receipt, &duplicate).is_err());
        for field in [
            "pool",
            "wallet",
            "generation",
            "amount",
            "requirements_hash",
        ] {
            let mut state = snapshot.clone();
            let mut payment = selected_payment.clone();
            if field == "requirements_hash" {
                state.payment_attempts[0].requirements_hash = None;
            }
            payment.as_object_mut().unwrap().remove(field);
            assert!(
                check(&payment, &selected_receipt, &state).is_err(),
                "missing {field}"
            );
        }
        let mut state = snapshot.clone();
        state.payment_attempts[0].state = "ADMITTED".into();
        assert!(check(&selected_payment, &selected_receipt, &state).is_err());
        state.payment_attempts[0].state = "RESOLVED".into();
        check(&selected_payment, &selected_receipt, &state).unwrap();
        let mut payment = selected_payment.clone();
        payment["amount"] = json!("0");
        state.payment_attempts[0].amount = "0".into();
        assert!(check(&payment, &selected_receipt, &state).is_err());
    }
    #[test]
    fn invalid_receipts_advance_durable_fairness_without_verification() {
        for (field, value) in [
            ("payer", json!(format!("0x{:040x}", 9))),
            ("payer", json!("private malformed payer")),
            ("transaction", json!("private malformed transaction")),
            ("network", json!("eip155:1")),
        ] {
            let (_dir, guard, db) = super::super::tests::fixture();
            let first = add(&db, "first", &guard.binding.session);
            let second = add(&db, "second", &guard.binding.session);
            let mut invalid =
                serde_json::to_value(&candidate(&guard, "pool").unwrap().unwrap().receipt).unwrap();
            invalid["receipt"][field] = value;
            db.execute("UPDATE events SET detail=?1 WHERE kind='application_receipt' AND json_extract(detail,'$.attempt_id')='first'", [invalid.to_string()]).unwrap();
            let snapshot = snapshot_with_attempts(vec![first, second]);
            let selected = candidate(&guard, "pool").unwrap().unwrap();
            assert!(checked_expectation(&guard, &selected, &snapshot).is_err());
            let detail: String = db
                .query_row(
                    "SELECT detail FROM events WHERE kind='application_debit_check'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&detail).unwrap(),
                json!({
                    "case":"first", "attempt_id":"first", "session":guard.binding.session,
                    "status":"invalid", "reason":"journal_validation"
                })
            );
            // Reopen the registry to verify that selection fairness is durable.
            let binding = guard.binding.clone();
            drop(guard);
            let guard = Guard::new(binding, true).unwrap();
            let selected = candidate(&guard, "pool").unwrap().unwrap();
            assert_eq!(selected.payment.case, "second");
            let expected = checked_expectation(&guard, &selected, &snapshot).unwrap();
            record(
                &guard,
                &selected,
                Check::Transfer(Ok(Some(TransferProof {
                    transaction: expected.transaction.to_string(),
                    block_height: 100,
                    block_hash: format!("0x{:064x}", 5),
                    payer: expected.payer.to_string(),
                    payee: expected.payee.to_string(),
                    amount_atomic: "7".into(),
                    nonce: expected.nonce.to_string(),
                }))),
            )
            .unwrap();
            let verified: String = db.query_row("SELECT json_extract(detail,'$.attempt_id') FROM events WHERE kind='application_debit_verified'", [], |r| r.get(0)).unwrap();
            assert_eq!(verified, "second");
            let selected = candidate(&guard, "pool").unwrap().unwrap();
            assert_eq!(selected.payment.case, "first");
            assert!(checked_expectation(&guard, &selected, &snapshot).is_err());
            let count: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE kind='application_debit_verified'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
        }
    }
    #[test]
    fn pending_receipts_do_not_starve_others_and_verified_records_are_idempotent() {
        let (_dir, guard, db) = super::super::tests::fixture();
        // Legacy registries include plain-text preparation markers. Include
        // unrelated malformed prose and real indexes so query planning cannot
        // accidentally hide a join-order dependency in the regression.
        db.execute_batch(
            "INSERT INTO events(run,kind,detail,at) VALUES('run','prepared','not-json-digest',1);
            INSERT INTO events(run,kind,detail,at) VALUES('run','unrelated','also not JSON',1);
            CREATE INDEX receipt_lookup_fixture ON events(run,kind);
            CREATE UNIQUE INDEX receipt_expression_fixture ON events(run,json_extract(detail,'$.attempt_id')) WHERE kind='application_payment';",
        )
        .unwrap();
        let first = add(&db, "first", &guard.binding.session);
        let second = add(&db, "second", &guard.binding.session);
        assert!(candidate(&guard, "other_pool").unwrap().is_none());
        let selected = candidate(&guard, "pool").unwrap().unwrap();
        assert_eq!(selected.payment.case, "first");
        let snapshot = snapshot_with_attempts(vec![first, second]);
        let expected =
            receipt_expectation_typed(&selected.payment, &selected.receipt, &snapshot).unwrap();
        assert_eq!(expected.amount, alloy_primitives::U256::from(7));
        let mut wrong = snapshot.clone();
        wrong.payment_attempts[0].amount = "8".into();
        assert!(receipt_expectation_typed(&selected.payment, &selected.receipt, &wrong).is_err());
        record(&guard, &selected, Check::Transfer(Ok(None))).unwrap();
        let selected = candidate(&guard, "pool").unwrap().unwrap();
        assert_eq!(selected.payment.case, "second");
        let expected =
            receipt_expectation_typed(&selected.payment, &selected.receipt, &snapshot).unwrap();
        let proof = TransferProof {
            transaction: expected.transaction.to_string(),
            block_height: 100,
            block_hash: format!("0x{:064x}", 5),
            payer: expected.payer.to_string(),
            payee: expected.payee.to_string(),
            amount_atomic: "7".into(),
            nonce: expected.nonce.to_string(),
        };
        record(&guard, &selected, Check::Transfer(Ok(Some(proof.clone())))).unwrap();
        record(&guard, &selected, Check::Transfer(Ok(Some(proof)))).unwrap();
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_debit_verified'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            candidate(&guard, "pool").unwrap().unwrap().payment.case,
            "first"
        );
        db.execute(
            "UPDATE events SET detail='malformed receipt' WHERE kind='application_receipt'",
            [],
        )
        .unwrap();
        assert!(candidate(&guard, "pool").is_err());
    }
}
