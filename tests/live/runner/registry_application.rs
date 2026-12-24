//! Validate application acceptance/completion separately from driver observations.
use super::*;
use std::collections::BTreeMap;
impl Registry {
    pub fn application_failure(&self, run: &str, case: &str) -> Result<Option<String>> {
        let completion = events::unique(
            &self.db,
            run,
            "application_finished",
            |e: &events::ApplicationFinished| e.case == case,
        )?
        .context("expected exactly one application completion")?;
        Ok(completion.failure_category)
    }
    pub fn application_evidence(&self, run: &str) -> Result<Value> {
        Ok(self
            .application_observation(run, &self.verified_debits(run)?)?
            .0)
    }
    pub(super) fn application_observation(
        &self,
        run: &str,
        debits: &BTreeMap<String, Value>,
    ) -> Result<(Value, usize, bool)> {
        let m = self.observed_manifest(run)?;
        let cases: BTreeMap<_, _> = m.cases.iter().map(|c| (c.id.as_str(), c)).collect();
        let mut query=self.db.prepare(&format!("SELECT kind,{} FROM events WHERE run=?1 AND kind IN ('application_claim','application_finished') ORDER BY seq LIMIT 20001", document_column("detail")))?;
        let rows = query
            .query_map([run], |r| Ok((r.get::<_, String>(0)?, row_document(r, 1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            rows.len() <= 20000,
            "application evidence exceeds 20000-event run limit"
        );
        let mut claims = BTreeMap::new();
        let mut finished = BTreeMap::new();
        for (kind, raw) in rows {
            if kind == "application_claim" {
                let event: events::ApplicationClaim = events::object(&raw)?;
                let case = cases
                    .get(event.case.as_str())
                    .context("unreviewed application claim")?;
                ensure!(
                    identifier(&event.session)
                        && event.mode == if case.unsigned { "unsigned" } else { "managed" }
                        && event.server == case.server
                        && event.source == case.source
                        && event.tool == case.tool,
                    "application claim differs from reviewed binding"
                );
                ensure!(
                    !matches!(
                        self.execution_state(run, &event.case)?.as_str(),
                        "UNATTEMPTED" | "SKIPPED_TARGET_REACHED"
                    ),
                    "application accepted an unreserved case"
                );
                ensure!(
                    claims.insert(event.case.clone(), event).is_none(),
                    "duplicate application claim"
                );
            } else {
                let event: events::ApplicationFinished = events::object(&raw)?;
                let claim = claims
                    .get(&event.case)
                    .context("application completed without a claim")?;
                ensure!(
                    claim.session == event.session && event.finished_micros >= claim.started_micros,
                    "invalid application completion"
                );
                ensure!(
                    finished.insert(event.case.clone(), event).is_none(),
                    "duplicate application completion"
                );
            }
        }
        for id in cases.keys() {
            let (execution, semantic): (String, String) = self.db.query_row(
                "SELECT execution,semantic FROM cases WHERE run=?1 AND id=?2",
                params![run, id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if execution == "COMPLETED" {
                let event = finished
                    .get(*id)
                    .context("completed MCP case lacks application completion evidence")?;
                ensure!(
                    (semantic == "PASSED") != event.is_error,
                    "MCP/application result disagreement"
                );
            }
        }
        let pending: Vec<_> = claims
            .keys()
            .filter(|id| !finished.contains_key(*id))
            .collect();
        let payments = self.payment_evidence(run, &claims)?;
        let payment_attempts = payments.len();
        let receipts = self.receipt_evidence(run, &payments)?;
        Ok((
            json!({"verified_debits":debits,"seller_receipts":receipts,"claims":claims.len(),"finished":finished.len(),"without_completion":pending,"payment_attempts_correlated":payment_attempts,"scope":"application acceptance/completion, versioned admission-intent correlation and canonical receipt debit proofs; intent alone does not prove financial commit, settlement or Tor isolation"}),
            claims.len(),
            pending.is_empty(),
        ))
    }
    fn receipt_evidence(
        &self,
        run: &str,
        payments: &BTreeMap<String, events::ApplicationPayment>,
    ) -> Result<Value> {
        let mut query = self.db.prepare(&format!("SELECT {} FROM events WHERE run=?1 AND kind='application_receipt' ORDER BY seq LIMIT 10001", document_column("detail")))?;
        let rows = query
            .query_map([run], |r| row_document(r, 0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            rows.len() <= 10000,
            "receipt evidence exceeds 10000-event limit"
        );
        let mut seen = std::collections::BTreeSet::new();
        let mut counts = BTreeMap::<String, usize>::new();
        for raw in &rows {
            let event: events::ApplicationReceipt = events::object(raw)?;
            ensure!(
                seen.insert(event.attempt_id.clone()),
                "duplicate receipt observation"
            );
            let payment = payments
                .get(&event.attempt_id)
                .filter(|p| p.case == event.case)
                .context("receipt lacks payment admission")?;
            ensure!(
                event.session == payment.session,
                "receipt differs from admitted payment"
            );
            let receipt = &event.receipt;
            let classification = receipt["classification"]
                .as_str()
                .context("receipt classification missing")?;
            ensure!(
                matches!(
                    classification,
                    "missing"
                        | "duplicate"
                        | "oversized"
                        | "malformed"
                        | "seller_success"
                        | "seller_failure"
                        | "transport_unknown"
                ),
                "unknown receipt classification"
            );
            if classification == "seller_success" {
                validate_success(receipt, &payment.address)?;
            }
            *counts.entry(classification.into()).or_default() += 1;
        }
        Ok(
            json!({"recorded":rows.len(),"without_observation":payments.len().checked_sub(rows.len()).context("receipts exceed admissions")?,
            "classifications":counts,"meaning":"seller claims only; transaction receipt and USDC debit still require chain verification"}),
        )
    }
    fn payment_evidence(
        &self,
        run: &str,
        claims: &BTreeMap<String, events::ApplicationClaim>,
    ) -> Result<BTreeMap<String, events::ApplicationPayment>> {
        let m = self.observed_manifest(run)?;
        let mut query = self.db.prepare(&format!("SELECT {} FROM events WHERE run=?1 AND kind='application_payment' ORDER BY seq LIMIT 10001", document_column("detail")))?;
        let rows = query
            .query_map([run], |r| row_document(r, 0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            rows.len() <= 10000,
            "payment evidence exceeds 10000-attempt run limit"
        );
        let mut totals = BTreeMap::<String, u64>::new();
        let mut attempts = BTreeMap::new();
        for raw in &rows {
            let event: events::ApplicationPayment = events::object(raw)?;
            let case = event.case.as_str();
            let reviewed = m
                .cases
                .iter()
                .find(|c| c.id == case)
                .context("payment has unreviewed case")?;
            let claim = claims
                .get(case)
                .context("payment lacks application claim")?;
            ensure!(
                !reviewed.unsigned
                    && claim.session == event.session
                    && event.stage == "signed_admission_pending"
                    && event.admission_evidence_version == 2,
                "payment differs from accepted case"
            );
            x402_treazury::qualification::validate_admission_balance(&serde_json::to_value(
                &event,
            )?)?;
            let amount: u64 = event.amount.parse()?;
            let total = totals.entry(case.to_owned()).or_default();
            *total = total
                .checked_add(amount)
                .context("case attempt charges overflow")?;
            ensure!(
                amount > 0 && *total <= super::atomic_usdc(&reviewed.reserve_usdc)?,
                "payment exceeds case reservation"
            );
            ensure!(
                attempts.insert(event.attempt_id.clone(), event).is_none(),
                "duplicate payment attempt evidence"
            );
        }
        Ok(attempts)
    }
}

pub(super) fn validate_success(receipt: &Value, address: &str) -> Result<()> {
    ensure!(
        receipt["network"] == "eip155:8453"
            && receipt["transaction"]
                .as_str()
                .and_then(|s| s.parse::<alloy_primitives::B256>().ok())
                .is_some_and(|v| !v.is_zero()),
        "invalid successful seller receipt"
    );
    if let Some(payer) = receipt.get("payer") {
        let payer: alloy_primitives::Address =
            payer.as_str().context("receipt payer malformed")?.parse()?;
        let admitted: alloy_primitives::Address = address.parse()?;
        ensure!(
            payer == admitted,
            "seller receipt payer differs from admitted wallet"
        );
    }
    Ok(())
}
