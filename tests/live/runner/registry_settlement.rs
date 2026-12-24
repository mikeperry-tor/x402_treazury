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
        self.apply_settlement(run, &serde_json::to_value(snapshot)?, owner_closed)
    }
    pub(crate) fn apply_settlement(
        &mut self,
        run: &str,
        snapshot: &Value,
        owner_closed: bool,
    ) -> Result<()> {
        let manifest = self.manifest(run)?;
        ensure!(
            snapshot["treasury_status"]["treasury_id"] == manifest.treasury_id,
            "settlement observation treasury mismatch"
        );
        self.application_evidence(run)?;
        let attempts = snapshot["payment_attempts"]
            .as_array()
            .context("payment attempts missing")?;
        let resolutions = snapshot["payment_resolutions"]
            .as_array()
            .context("payment resolutions missing")?;
        let tx = self.db.transaction()?;
        let mut admitted = std::collections::BTreeMap::<_, Vec<Value>>::new();
        events::visit(
            &tx,
            run,
            "application_payment",
            |_, _, p: events::ApplicationPayment| {
                admitted
                    .entry(p.case.clone())
                    .or_default()
                    .push(serde_json::to_value(p)?);
                Ok(())
            },
        )?;
        let mut completed = std::collections::BTreeSet::new();
        events::visit(
            &tx,
            run,
            "application_finished",
            |_, _, e: events::ApplicationFinished| {
                ensure!(completed.insert(e.case), "duplicate completion");
                Ok(())
            },
        )?;
        for case in manifest.cases.iter().filter(|c| !c.unsigned) {
            let (execution, previous): (String, String) = tx.query_row(
                "SELECT execution,settlement FROM cases WHERE run=?1 AND id=?2",
                params![run, case.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if !matches!(execution.as_str(), "COMPLETED" | "TRANSPORT_UNCERTAIN")
                || previous != "PENDING"
            {
                continue;
            }
            let completion = completed.contains(&case.id);
            let mut evidence = json!({"case":case.id,"owner_closed":owner_closed});
            let mut outcomes = Vec::new();
            let mut pending = false;
            let mut canonical = Vec::new();
            for payment in admitted.get(&case.id).into_iter().flatten() {
                let outcome = {
                    let attempt = attempts.iter().find(|a| a["id"] == payment["attempt_id"]);
                    let resolution = resolutions
                        .iter()
                        .find(|r| r["attempt_id"] == payment["attempt_id"]);
                    if let Some(attempt) = attempt {
                        for (field, recorded) in [
                            ("pool", "pool"),
                            ("wallet", "wallet"),
                            ("generation", "generation"),
                            ("amount", "amount"),
                        ] {
                            ensure!(
                                attempt[field] == payment[recorded],
                                "payment evidence changed: {field}"
                            );
                        }
                        if let Some(resolution) = resolution {
                            ensure!(
                                attempt["state"] == "RESOLVED"
                                    && resolution["height"].as_u64().is_some()
                                    && resolution["block_time"].as_u64().is_some()
                                    && resolution["hash"].as_str().is_some_and(|s| !s.is_empty()),
                                "invalid canonical payment resolution"
                            );
                            let outcome = resolution["outcome"]
                                .as_str()
                                .context("resolution outcome missing")?;
                            ensure!(
                                matches!(outcome, "USED" | "EXPIRED_UNUSED"),
                                "unknown payment resolution"
                            );
                            canonical.push(
                                json!({"attempt_id":payment["attempt_id"],"resolution":resolution}),
                            );
                            Some(outcome.to_owned())
                        } else {
                            None
                        }
                    } else {
                        ensure!(
                            resolution.is_none(),
                            "canonical resolution lacks payment attempt"
                        );
                        (owner_closed && completion).then(|| "NOT_SIGNED".into())
                    }
                };
                match outcome {
                    Some(outcome) => outcomes.push(outcome),
                    None => pending = true,
                }
            }
            evidence["attempts"] = json!(canonical);
            let outcome = if pending {
                None
            } else if outcomes.iter().any(|v| v == "USED") {
                Some("USED".to_owned())
            } else if outcomes.iter().any(|v| v == "EXPIRED_UNUSED") {
                Some("EXPIRED_UNUSED".to_owned())
            } else {
                (owner_closed && completion).then(|| "NOT_SIGNED".to_owned())
            };
            if let Some(outcome) = outcome {
                evidence["outcome"] = json!(outcome);
                tx.execute("UPDATE cases SET settlement=?3 WHERE run=?1 AND id=?2 AND settlement='PENDING'",
                    params![run,case.id,outcome])?;
                tx.execute(
                    "INSERT INTO events(run,kind,detail,at) VALUES(?1,'payment_observed',?2,?3)",
                    params![
                        run,
                        bounded_json(&evidence)?,
                        i64::try_from(x402_treazury::rotation::base::now()?)?
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
