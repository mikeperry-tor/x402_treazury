//! Validate case-correlated canonical debit proofs independently of seller claims.
use super::projection::CurrentEvent;
use super::*;
use events::QualificationEvent as Event;
use std::collections::BTreeMap;
impl Registry {
    pub fn record_receipt_observations(&self, run: &str, events: &[Value], now: i64) -> Result<()> {
        self.application_evidence(run)?;
        let tx = self.db.unchecked_transaction()?;
        let mut verified = std::collections::BTreeSet::new();
        events::visit(
            &tx,
            run,
            "application_debit_verified",
            |_, _, proof: events::ApplicationDebitCheck| {
                ensure!(
                    verified.insert(proof.attempt_id),
                    "duplicate verified attempt"
                );
                Ok(())
            },
        )?;
        for event in events {
            let attempt = event["attempt_id"]
                .as_str()
                .context("observation attempt missing")?;
            if verified.contains(attempt) {
                continue;
            }
            self.event(run, "application_debit_check", event, now)?;
            if event["status"] == "verified" {
                self.event(run, "application_debit_verified", event, now)?;
                verified.insert(attempt.to_owned());
            }
        }
        self.application_evidence(run)?;
        tx.commit()?;
        Ok(())
    }
    #[cfg(test)]
    pub fn verified_debits(&self, run: &str) -> Result<BTreeMap<String, Value>> {
        let events = self.current_events(run, super::projection::Scope::Payments)?;
        Ok(verified(&events)?.proofs)
    }
    pub(super) fn payment_events(&self, run: &str) -> Result<Vec<Value>> {
        let mut stmt = self.db.prepare(&format!(
            "SELECT kind,{},at FROM events WHERE run=?1 AND kind IN ('application_payment','application_receipt','application_debit_verified','payment_observed') ORDER BY seq LIMIT 50001",
            document_column("detail")
        ))?;
        let mut rows = stmt.query([run])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            ensure!(
                events.len() < 50000,
                "payment evidence exceeds 50000 runtime events"
            );
            events.push(events::archive_observation(
                run.to_owned(),
                row.get(0)?,
                &row_document(row, 1)?,
                row.get(2)?,
            )?);
        }
        Ok(events)
    }
}
pub(crate) struct VerifiedPayments {
    pub proofs: BTreeMap<String, Value>,
    pub outcomes: BTreeMap<String, String>,
}

pub(super) fn verified(rows: &[CurrentEvent]) -> Result<VerifiedPayments> {
    let mut payments = BTreeMap::new();
    let mut receipts = BTreeMap::new();
    let mut observed = Vec::new();
    let mut checks = Vec::new();
    for row in rows {
        match &row.detail {
            Event::ApplicationPayment(p) => ensure!(
                payments.insert(p.attempt_id.as_str(), p.as_ref()).is_none(),
                "duplicate payment"
            ),
            Event::ApplicationReceipt(r) => ensure!(
                receipts.insert(r.attempt_id.as_str(), r.as_ref()).is_none(),
                "duplicate receipt"
            ),
            Event::PaymentObserved(o) => observed.push(o.as_ref()),
            Event::ApplicationDebitVerified(d) => checks.push(d.as_ref()),
            _ => {}
        }
    }
    ensure!(
        checks.len() <= 10000,
        "debit proof report exceeds 10000-event limit"
    );
    let outcomes = super::settlement::checked_outcomes(observed, |attempt, case| {
        payments.get(attempt).is_some_and(|p| p.case == case)
    })?;
    let mut proofs = BTreeMap::<String, (alloy_primitives::U256, Vec<Value>)>::new();
    let mut authorizations = std::collections::BTreeSet::new();
    let mut verified_attempts = std::collections::BTreeSet::new();
    for event in checks {
        let attempt = event.attempt_id.as_str();
        ensure!(
            event.status == "verified" && verified_attempts.insert(attempt),
            "expected one verified debit per payment attempt"
        );
        let payment = payments.get(attempt).context("missing debit payment")?;
        let receipt = receipts.get(attempt).context("missing debit receipt")?;
        let payer = validate_proof(event, payment, receipt)?;
        let proof = event.proof.as_ref().context("missing debit proof")?;
        ensure!(
            authorizations.insert((payer, proof.nonce.parse::<alloy_primitives::B256>()?)),
            "canonical payment attributed to more than one case"
        );
        let (total, attempts) = proofs.entry(event.case.clone()).or_default();
        *total = total
            .checked_add(proof.amount_atomic.parse()?)
            .context("case debit total overflow")?;
        attempts.push(json!({"attempt_id":attempt,"proof":proof}));
    }
    // A later debit cannot turn an earlier unknown charge into zero. Keep
    // partial proofs in their original events; publish a case total only
    // when every attempted authorization has a debit or proven non-use.
    let mut incomplete = std::collections::BTreeSet::new();
    for (attempt, payment) in payments {
        let case = payment.case.as_str();
        if !proofs.contains_key(case) {
            continue;
        }
        let verified = verified_attempts.contains(attempt);
        let unused = outcomes.get(attempt).map(String::as_str) == Some("EXPIRED_UNUSED");
        ensure!(
            !(unused && verified),
            "unused authorization has a debit proof"
        );
        if !verified && !unused {
            incomplete.insert(case.to_owned());
        }
    }
    for case in incomplete {
        proofs.remove(&case);
    }
    let proofs = proofs
        .into_iter()
        .map(|(id, (total, attempts))| {
            (
                id,
                json!({"verified_total_atomic":total.to_string(),"attempts":attempts}),
            )
        })
        .collect();
    Ok(VerifiedPayments { proofs, outcomes })
}

pub(crate) fn by_attempt<'a>(
    events: &'a [Value],
    kind: &str,
) -> Result<BTreeMap<&'a str, &'a Value>> {
    let mut result = BTreeMap::new();
    for e in events.iter().filter(|e| e["kind"] == kind) {
        let detail = &e["detail"];
        let attempt = detail["attempt_id"].as_str().context("attempt missing")?;
        ensure!(
            result.insert(attempt, detail).is_none(),
            "duplicate attempt evidence"
        );
    }
    Ok(result)
}

fn validate_proof(
    event: &events::ApplicationDebitCheck,
    payment: &events::ApplicationPayment,
    receipt: &events::ApplicationReceipt,
) -> Result<alloy_primitives::Address> {
    super::application::validate_success(&receipt.receipt, &payment.address)?;
    ensure!(
        event.case == payment.case
            && event.case == receipt.case
            && event.session == payment.session
            && event.session == receipt.session,
        "canonical debit proof correlation differs"
    );
    let proof = event.proof.as_ref().context("missing debit proof")?;
    let payer: alloy_primitives::Address = proof.payer.parse()?;
    let admitted: alloy_primitives::Address = payment.address.parse()?;
    let _: alloy_primitives::Address = proof.payee.parse()?;
    let _: alloy_primitives::B256 = proof.block_hash.parse()?;
    ensure!(
        payer == admitted
            && proof.amount_atomic == payment.amount
            && receipt.receipt["transaction"] == proof.transaction
            && receipt.receipt["classification"] == "seller_success",
        "canonical debit proof differs from admitted payment or seller receipt"
    );
    Ok(payer)
}
