//! Validate case-correlated canonical debit proofs independently of seller claims.
use super::*;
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
    pub fn verified_debits(&self, run: &str) -> Result<BTreeMap<String, Value>> {
        let events = self.payment_events(run)?;
        verified(&events)
    }
    pub(super) fn payment_events(&self, run: &str) -> Result<Vec<Value>> {
        let mut query=self.db.prepare("SELECT kind,detail,at FROM events WHERE run=?1 AND kind IN ('application_payment','application_receipt','application_debit_verified','payment_observed') ORDER BY seq LIMIT 50001")?;
        let mut rows = query.query([run])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            ensure!(
                events.len() < 50000,
                "payment evidence exceeds 50000 events"
            );
            events.push(x402_treazury::qualification::archive::observation(
                run.to_owned(),
                row.get(0)?,
                &row.get::<_, String>(1)?,
                row.get(2)?,
            )?);
        }
        Ok(events)
    }
}
pub(super) fn verified(events: &[Value]) -> Result<BTreeMap<String, Value>> {
    let payments = by_attempt(events, "application_payment")?;
    let receipts = by_attempt(events, "application_receipt")?;
    let outcomes = super::settlement::indexed_outcomes(events, &payments)?;
    let mut proofs = BTreeMap::new();
    let mut authorizations = std::collections::BTreeSet::new();
    let mut verified_attempts = std::collections::BTreeSet::new();
    for row in events
        .iter()
        .filter(|row| row["kind"] == "application_debit_verified")
    {
        ensure!(
            verified_attempts.len() < 10000,
            "debit proof report exceeds 10000-event limit"
        );
        let event = &row["detail"];
        let case = event["case"].as_str().context("debit proof case missing")?;
        let attempt = event["attempt_id"]
            .as_str()
            .context("debit attempt missing")?;
        ensure!(
            event["status"] == "verified" && verified_attempts.insert(attempt.to_owned()),
            "expected one verified debit per payment attempt"
        );
        let payment = payments
            .get(attempt)
            .filter(|p| p["case"] == case)
            .context("missing debit payment")?;
        let receipt = receipts
            .get(attempt)
            .filter(|r| r["case"] == case)
            .context("missing debit receipt")?;
        let proof = &event["proof"];
        let payer = validate_proof(event, payment, receipt)?;
        ensure!(
            authorizations.insert((
                payer,
                proof["nonce"]
                    .as_str()
                    .context("debit nonce missing")?
                    .parse::<alloy_primitives::B256>()?,
            )),
            "canonical payment attributed to more than one case"
        );
        let summary = proofs
            .entry(case.to_owned())
            .or_insert_with(|| json!({"verified_total_atomic":"0","attempts":[]}));
        let total: alloy_primitives::U256 = summary["verified_total_atomic"]
            .as_str()
            .context("debit total missing")?
            .parse()?;
        let amount: alloy_primitives::U256 = proof["amount_atomic"]
            .as_str()
            .context("debit amount missing")?
            .parse()?;
        summary["verified_total_atomic"] = json!(
            total
                .checked_add(amount)
                .context("case debit total overflow")?
                .to_string()
        );
        summary["attempts"]
            .as_array_mut()
            .context("debit attempts missing")?
            .push(json!({"attempt_id":event["attempt_id"],"proof":proof}));
    }
    // A later debit cannot turn an earlier unknown charge into zero. Keep
    // partial proofs in their original events; publish a case total only
    // when every attempted authorization has a debit or proven non-use.
    let mut incomplete = std::collections::BTreeSet::new();
    for (attempt, payment) in payments {
        let case = payment["case"].as_str().context("payment case missing")?;
        if !proofs.contains_key(case) {
            continue;
        }
        let verified = verified_attempts.contains(attempt);
        let unused = outcomes.get(attempt).copied() == Some("EXPIRED_UNUSED");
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
    Ok(proofs)
}

pub(crate) fn by_attempt<'a>(events: &'a [Value], kind: &str) -> Result<BTreeMap<&'a str, &'a Value>> {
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
    event: &Value,
    payment: &Value,
    receipt: &Value,
) -> Result<alloy_primitives::Address> {
    super::application::validate_success(&receipt["receipt"], payment)?;
    for original in [payment, receipt] {
        ensure!(
            event["attempt_id"] == original["attempt_id"]
                && event["session"] == original["session"],
            "canonical debit proof correlation differs"
        );
    }
    let proof = &event["proof"];
    let payer: alloy_primitives::Address = proof["payer"]
        .as_str()
        .context("debit payer missing")?
        .parse()?;
    let admitted: alloy_primitives::Address = payment["address"]
        .as_str()
        .context("admitted payer missing")?
        .parse()?;
    let _: alloy_primitives::Address = proof["payee"]
        .as_str()
        .context("debit payee missing")?
        .parse()?;
    let _: alloy_primitives::B256 = proof["block_hash"]
        .as_str()
        .context("debit block hash missing")?
        .parse()?;
    ensure!(
        payer == admitted
            && proof["amount_atomic"] == payment["amount"]
            && proof["transaction"] == receipt["receipt"]["transaction"]
            && proof["block_height"].as_u64().is_some()
            && receipt["receipt"]["classification"] == "seller_success",
        "canonical debit proof differs from admitted payment or seller receipt"
    );
    Ok(payer)
}
