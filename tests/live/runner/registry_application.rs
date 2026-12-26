//! Validate application acceptance/completion separately from driver observations.
use super::*;
use super::projection::{CaseRow, CurrentEvent, Scope};
use events::QualificationEvent as Event;
use std::collections::BTreeMap;
pub(super) struct Admissions<'a> {
    claims: BTreeMap<&'a str, &'a events::ApplicationClaim>,
    pub finished: BTreeMap<&'a str, &'a events::ApplicationFinished>,
    pub payments: BTreeMap<&'a str, &'a events::ApplicationPayment>,
}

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
        let records = self.current_events(run, Scope::Payments)?;
        let verified = super::debits::verified(&records)?;
        Ok(self.read_application(run, records, &verified.proofs)?.0)
    }

    pub(super) fn read_application(&self, run: &str, mut records: Vec<CurrentEvent>, debits: &BTreeMap<String, Value>) -> Result<(Value, usize, bool)> {
        records.extend(self.current_events(run, Scope::Claims)?);
        Self::application_observation(&self.observed_manifest(run)?, &self.case_rows(run)?, &records, debits)
    }

    pub(super) fn application_observation(
        m: &Manifest,
        rows: &[CaseRow],
        records: &[CurrentEvent],
        debits: &BTreeMap<String, Value>,
    ) -> Result<(Value, usize, bool)> {
        let Admissions { claims, finished, payments } = Self::admissions(m, rows, records)?;
        for state in rows {
            let id = state.case.as_str();
            if state.execution == "COMPLETED" {
                let event = finished
                    .get(id)
                    .context("completed MCP case lacks application completion evidence")?;
                ensure!(
                    (state.semantic == "PASSED") != event.is_error,
                    "MCP/application result disagreement"
                );
            }
        }
        let pending: Vec<_> = claims.keys().filter(|id| !finished.contains_key(*id)).collect();
        let payment_attempts = payments.len();
        let receipts = Self::receipt_evidence(records, &payments)?;
        Ok((
            json!({"verified_debits":debits,"seller_receipts":receipts,"claims":claims.len(),"finished":finished.len(),"without_completion":pending,"payment_attempts_correlated":payment_attempts,"scope":"application acceptance/completion, versioned admission-intent correlation and canonical receipt debit proofs; intent alone does not prove financial commit, settlement or Tor isolation"}),
            claims.len(),
            pending.is_empty(),
        ))
    }
    pub(super) fn admissions<'a>(m: &Manifest, rows: &[CaseRow], records: &'a [CurrentEvent]) -> Result<Admissions<'a>> {
        let states: BTreeMap<_, _> = rows.iter().map(|r| (r.case.as_str(), r)).collect();
        let cases: BTreeMap<_, _> = m.cases.iter().map(|c| (c.id.as_str(), c)).collect();
        let mut claims = BTreeMap::new();
        let mut finished = BTreeMap::new();
        for row in records {
            if let Event::ApplicationClaim(event) = &row.detail {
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
                        states.get(event.case.as_str()).context("missing case")?.execution.as_str(),
                        "UNATTEMPTED" | "SKIPPED_TARGET_REACHED"
                    ),
                    "application accepted an unreserved case"
                );
                ensure!(
                    claims.insert(event.case.as_str(), event.as_ref()).is_none(),
                    "duplicate application claim"
                );
            } else if let Event::ApplicationFinished(event) = &row.detail {
                let claim = claims
                    .get(event.case.as_str())
                    .context("application completed without a claim")?;
                ensure!(
                    claim.session == event.session && event.finished_micros >= claim.started_micros,
                    "invalid application completion"
                );
                ensure!(
                    finished.insert(event.case.as_str(), event.as_ref()).is_none(),
                    "duplicate application completion"
                );
            }
        }
        ensure!(claims.len() + finished.len() <= 20000, "application evidence exceeds 20000-event run limit");
        ensure!(states.len() == cases.len() && cases.keys().all(|id| states.contains_key(id)), "missing or unexpected case");
        let payments = Self::payment_evidence(&cases, records, &claims)?;
        Ok(Admissions { claims, finished, payments })
    }
    fn receipt_evidence(
        records: &[CurrentEvent],
        payments: &BTreeMap<&str, &events::ApplicationPayment>,
    ) -> Result<Value> {
        let mut seen = std::collections::BTreeSet::new();
        let mut counts = BTreeMap::<String, usize>::new();
        for row in records {
            let Event::ApplicationReceipt(event) = &row.detail else { continue };
            ensure!(seen.len() < 10000, "receipt evidence exceeds 10000-event limit");
            ensure!(
                seen.insert(event.attempt_id.as_str()),
                "duplicate receipt observation"
            );
            let payment = payments
                .get(event.attempt_id.as_str())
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
            json!({"recorded":seen.len(),"without_observation":payments.len().checked_sub(seen.len()).context("receipts exceed admissions")?,
            "classifications":counts,"meaning":"seller claims only; transaction receipt and USDC debit still require chain verification"}),
        )
    }
    fn payment_evidence<'a>(
        cases: &BTreeMap<&str, &crate::manifest::Case>,
        records: &'a [CurrentEvent],
        claims: &BTreeMap<&str, &events::ApplicationClaim>,
    ) -> Result<BTreeMap<&'a str, &'a events::ApplicationPayment>> {
        let mut totals = BTreeMap::<String, u64>::new();
        let mut attempts = BTreeMap::new();
        for row in records {
            let Event::ApplicationPayment(event) = &row.detail else { continue };
            ensure!(attempts.len() < 10000, "payment evidence exceeds 10000-attempt run limit");
            let case = event.case.as_str();
            let reviewed = cases.get(case)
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
            event.validate_admission_balance()?;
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
                attempts.insert(event.attempt_id.as_str(), event.as_ref()).is_none(),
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
