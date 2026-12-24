//! Observe production evidence; never infer settlement from an MCP/seller result.
use super::*;
/// An attempt belongs to exactly one admission in the run.
#[cfg(test)]
pub(crate) fn outcomes(events: &[Value]) -> Result<std::collections::BTreeMap<String, String>> {
    let admissions = by_attempt(events, "application_payment")?;
    let observations = events
        .iter()
        .filter(|e| e["kind"] == "payment_observed")
        .map(|e| events::decode_object::<events::PaymentObserved>(&e["detail"]))
        .collect::<Result<Vec<_>>>()?;
    checked_outcomes(&observations, |attempt, case| {
        admissions.get(attempt).is_some_and(|p| p["case"] == case)
    })
}

pub(super) fn checked_outcomes<'a>(
    observations: impl IntoIterator<Item = &'a events::PaymentObserved>,
    admitted: impl Fn(&str, &str) -> bool,
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut result = std::collections::BTreeMap::new();
    for event in observations {
        for row in &event.attempts {
            ensure!(
                admitted(&row.attempt_id, &event.case),
                "canonical observation differs from payment admission"
            );
            let resolution = &row.resolution;
            ensure!(
                resolution.attempt_id == row.attempt_id
                    && resolution.height >= 0
                    && resolution.block_time >= 0
                    && !resolution.hash.is_empty(),
                "canonical attempt observation incomplete"
            );
            ensure!(
                matches!(resolution.outcome.as_str(), "USED" | "EXPIRED_UNUSED"),
                "unknown canonical authorization outcome"
            );
            ensure!(
                result
                    .insert(row.attempt_id.clone(), resolution.outcome.clone())
                    .is_none(),
                "duplicate canonical authorization outcome"
            );
        }
    }
    Ok(result)
}
impl Registry {
    pub fn observe_settlement(&mut self, run: &str, owner_closed: bool) -> Result<()> {
        let state = self
            .root
            .parent()
            .context("registry state directory missing")?;
        // Absence of signing evidence is meaningful only once accepted store work
        // has drained and this supervisor owns the treasury.
        // A child may outlive the supervisor that owned the registry lock.
        // Snapshot the Store before beginning the registry write transaction.
        let _stopped = owner_closed
            .then(|| {
                files::Ownership::acquire(
                    x402_treazury::private_fs::directory(&self.root)?,
                    "qualification",
                )
                .context("a supervised application still has the registry open")
            })
            .transpose()?;
        let owner = owner_closed
            .then(|| files::lock(&state.join("owner.lock")))
            .transpose()?;
        let snapshot = match owner.as_ref() {
            Some(owner) => x402_treazury::rotation::store::qualification_state_owned(
                state,
                owner,
                x402_treazury::rotation::store::ExpectedIdentity::MustMatch(
                    &self.manifest(run)?.treasury_id,
                ),
            )?,
            None => x402_treazury::rotation::store::qualification_state(
                state,
                x402_treazury::rotation::store::ExpectedIdentity::MustMatch(
                    &self.manifest(run)?.treasury_id,
                ),
            )?,
        };
        self.project(
            run,
            &snapshot.treasury_status.treasury_id,
            &snapshot.payment_attempts,
            &snapshot.payment_resolutions,
            owner_closed,
        )
    }

    fn project(
        &self,
        run: &str,
        treasury: &str,
        attempts: &[PaymentAttempt],
        resolutions: &[PaymentResolution],
        closed: bool,
    ) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let manifest = self.manifest(run)?;
        let identity: String =
            tx.query_row("SELECT treasury FROM identity WHERE singleton=1", [], |r| {
                r.get(0)
            })?;
        ensure!(
            manifest.run_id == run && manifest.treasury_id == treasury && identity == treasury,
            "settlement run or treasury mismatch"
        );
        let records = self.current_events(run, projection::Scope::Admissions)?;
        let rows = self.case_rows(run)?;
        let admissions = Self::admissions(&manifest, &rows, &records)?;
        if closed {
            x402_treazury::qualification::funding::registry::verify_attempt_ownership(
                &tx,
                run,
                &admissions.payments.keys().copied().collect(),
            )?;
        }
        let journal = Journal::new(attempts, resolutions)?;
        let mut prior = BTreeMap::new();
        events::visit(
            &tx,
            run,
            "payment_observed",
            |_, _, event: events::PaymentObserved| {
                ensure!(
                    prior.insert(event.case.clone(), event).is_none(),
                    "duplicate case settlement"
                );
                Ok(())
            },
        )?;
        let mut grouped = BTreeMap::<_, Vec<_>>::new();
        for payment in admissions.payments.values() {
            grouped
                .entry(payment.case.as_str())
                .or_default()
                .push(*payment);
        }
        let cases: BTreeMap<_, _> = manifest
            .cases
            .iter()
            .map(|case| (case.id.as_str(), case))
            .collect();
        for row in &rows {
            let case = cases.get(row.case.as_str()).context("unknown case")?;
            if case.unsigned {
                continue;
            }
            let interrupted = matches!(row.execution.as_str(), "DISPATCHING" | "RESPONSE_SAVED");
            if !(closed && interrupted
                || matches!(row.execution.as_str(), "COMPLETED" | "TRANSPORT_UNCERTAIN"))
            {
                continue;
            }
            let payments = grouped.remove(row.case.as_str()).unwrap_or_default();
            let reservation: i64 = tx.query_row(
                "SELECT reservation FROM cases WHERE run=?1 AND id=?2",
                params![run, row.case],
                |r| r.get(0),
            )?;
            ensure!(
                reservation == usdc(&case.reserve_usdc)?
                    && (payments.is_empty() || reservation > 0),
                "settlement reservation mismatch"
            );
            let result = journal.observe(
                &payments,
                closed,
                admissions.finished.contains_key(row.case.as_str()),
            )?;
            record(&tx, run, row, prior.remove(&row.case), result, closed)?;
        }
        ensure!(!closed || grouped.is_empty(), "admission lacks a dispatched managed case");
        ensure!(prior.is_empty(), "settlement lacks a matching charged case");
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn apply_settlement(&self, run: &str, snapshot: &Value, closed: bool) -> Result<()> {
        use x402_treazury::config_io::decode_json;
        self.project(
            run,
            snapshot["treasury_status"]["treasury_id"]
                .as_str()
                .context("treasury missing")?,
            &decode_json::<Vec<PaymentAttempt>>(&snapshot["payment_attempts"])?,
            &decode_json::<Vec<PaymentResolution>>(&snapshot["payment_resolutions"])?,
            closed,
        )
    }
}

use std::collections::BTreeMap;
use x402_treazury::qualification::state::{PaymentAttempt, PaymentResolution};

struct Journal<'a> {
    attempts: BTreeMap<&'a str, &'a PaymentAttempt>,
    resolutions: BTreeMap<&'a str, &'a PaymentResolution>,
}

struct Settlement<'a> {
    outcome: &'static str,
    attempts: BTreeMap<&'a str, &'a PaymentResolution>,
}

impl<'a> Journal<'a> {
    fn new(attempts: &'a [PaymentAttempt], resolutions: &'a [PaymentResolution]) -> Result<Self> {
        let journal = Self {
            attempts: attempts.iter().map(|a| (a.id.as_str(), a)).collect(),
            resolutions: resolutions
                .iter()
                .map(|r| (r.attempt_id.as_str(), r))
                .collect(),
        };
        ensure!(
            journal.attempts.len() == attempts.len()
                && journal.resolutions.len() == resolutions.len(),
            "duplicate Store payment evidence"
        );
        Ok(journal)
    }

    fn observe(
        &self,
        payments: &[&events::ApplicationPayment],
        closed: bool,
        completed: bool,
    ) -> Result<Option<Settlement<'a>>> {
        let mut attempts = BTreeMap::new();
        let mut pending = false;
        for payment in payments {
            let id = payment.attempt_id.as_str();
            let resolution = self.resolutions.get(id);
            let Some(attempt) = self.attempts.get(id) else {
                ensure!(resolution.is_none(), "resolution lacks a payment attempt");
                // An intent can survive a failed Store commit. Even after drain,
                // absence alone cannot establish a NOT_SIGNED case.
                pending |= !closed;
                continue;
            };
            verify_admission(payment, attempt)?;
            if let Some(&resolution) = resolution {
                ensure!(
                    attempt.state == "RESOLVED"
                        && resolution.height >= 0
                        && resolution.block_time >= 0
                        && resolution.hash.parse::<alloy_primitives::B256>().is_ok()
                        && matches!(resolution.outcome.as_str(), "USED" | "EXPIRED_UNUSED"),
                    "invalid canonical payment resolution"
                );
                attempts.insert(attempt.id.as_str(), resolution);
            } else {
                pending = true;
            }
        }
        if pending {
            return Ok(None);
        }
        let outcome = if attempts.values().any(|r| r.outcome == "USED") {
            "USED"
        } else if !attempts.is_empty() {
            "EXPIRED_UNUSED"
        } else if closed && completed {
            "NOT_SIGNED"
        } else {
            return Ok(None);
        };
        Ok(Some(Settlement { outcome, attempts }))
    }
}

fn verify_admission(payment: &events::ApplicationPayment, attempt: &PaymentAttempt) -> Result<()> {
    use alloy_primitives::Address;
    ensure!(
        attempt.pool == payment.pool
            && attempt.wallet == payment.wallet
            && u64::try_from(attempt.generation)? == payment.generation
            && attempt.amount == payment.amount
            && attempt.requirements_hash.as_ref() == Some(&payment.requirements_hash)
            && attempt
                .payer
                .as_deref()
                .context("missing payer")?
                .parse::<Address>()?
                == payment.address.parse::<Address>()?,
        "payment admission differs from Store"
    );
    Ok(())
}

fn record(
    db: &Connection,
    run: &str,
    row: &projection::CaseRow,
    prior: Option<events::PaymentObserved>,
    result: Option<Settlement<'_>>,
    closed: bool,
) -> Result<()> {
    if let Some(old) = prior {
        let mut expected = result.context("prior settlement is no longer proven")?;
        ensure!(
            old.outcome == row.settlement && old.outcome == expected.outcome,
            "conflicting case settlement"
        );
        for item in old.attempts {
            let resolution = expected
                .attempts
                .remove(item.attempt_id.as_str())
                .context("unexpected prior observation")?;
            ensure!(
                serde_json::to_value(resolution)? == serde_json::to_value(item.resolution)?,
                "conflicting prior observation"
            );
        }
        ensure!(expected.attempts.is_empty(), "missing prior observation");
        return Ok(());
    }
    ensure!(
        matches!(row.settlement.as_str(), "PENDING" | "UNOBSERVED"),
        "missing settlement evidence"
    );
    let Some(result) = result else { return Ok(()) };
    let attempts: Vec<_> = result
        .attempts
        .into_iter()
        .map(|(id, r)| json!({"attempt_id":id,"resolution":r}))
        .collect();
    let evidence =
        json!({"case":row.case,"owner_closed":closed,"outcome":result.outcome,"attempts":attempts});
    ensure!(
        db.execute(
            "UPDATE cases SET settlement=?3 WHERE run=?1 AND id=?2 AND settlement=?4",
            params![run, row.case, result.outcome, row.settlement]
        )? == 1,
        "settlement changed"
    );
    db.execute(
        "INSERT INTO events(run,kind,detail,at) VALUES(?1,'payment_observed',?2,?3)",
        params![
            run,
            bounded_json(&evidence)?,
            i64::try_from(x402_treazury::rotation::base::now()?)?
        ],
    )?;
    Ok(())
}
