use super::*;
use std::collections::BTreeSet;
#[derive(Clone, Copy)]
pub enum Outcome {
    ResponseSaved,
    TransportUncertain,
}
impl Registry {
    pub fn dependencies_ready(&self, run: &str, phase: &str) -> Result<bool> {
        let m = self.manifest(run)?;
        let phase = m
            .phases
            .iter()
            .find(|p| p.id == phase)
            .context("unknown phase")?;
        Ok(self.scenario_dependencies_ready(run, &m, &phase.depends_on)?
            && self.check_dependencies(run, &m, &phase.depends_on)?)
    }
    fn scenario_dependencies_ready(
        &self,
        run: &str,
        m: &Manifest,
        dependencies: &[String],
    ) -> Result<bool> {
        if dependencies.is_empty() {
            return Ok(true);
        }
        Self::scenario_dependencies_match(&self.report(Some(run), 0)?, m, dependencies, &["passed"])
    }

    pub(crate) fn scenario_dependencies_match(
        report: &Value,
        m: &Manifest,
        dependencies: &[String],
        statuses: &[&str],
    ) -> Result<bool> {
        use crate::manifest::Scenario;
        let selected: Vec<_> = m
            .phases
            .iter()
            .filter(|p| dependencies.contains(&p.id))
            .collect();
        let cases = selected
            .iter()
            .flat_map(|p| p.cases.clone())
            .collect::<Vec<_>>();
        let (_, provider_passed) = crate::semantics::qualification(report, Some(&cases))?;
        let (_, help_passed) = crate::help::qualification(report, Some(&cases))?;
        if !provider_passed || !help_passed {
            return Ok(false);
        }
        for phase in selected {
            let matches = |row: &Value| {
                row["phase"] == phase.id
                    && row["status"]
                        .as_str()
                        .is_some_and(|s| statuses.contains(&s))
            };
            let qualified = match &phase.scenario {
                Scenario::Rotation { .. }
                | Scenario::RefillService { .. }
                | Scenario::Lifecycle { .. } => report["rotation"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(matches)),
                Scenario::Concurrency { batches } => {
                    let rows = report["concurrency"]
                        .as_array()
                        .context("concurrency report missing")?;
                    batches.iter().all(|batch| {
                        let cases = json!(batch);
                        rows.iter().any(|row| matches(row) && row["cases"] == cases)
                    })
                }
                // Later observations in the same group may depend on this phase.
                Scenario::Reliability { .. } => {
                    let groups = report["reliability"]
                        .as_array()
                        .context("reliability report missing")?;
                    phase.cases.iter().all(|id| {
                        groups.iter().any(|group| {
                            group["samples"].as_array().is_some_and(|rows| {
                                rows.iter().any(|row| matches(row) && row["case"] == *id)
                            })
                        })
                    })
                }
                _ => true,
            };
            if !qualified {
                return Ok(false);
            }
        }
        Ok(true)
    }
    // Kept private to the supervisor modules; no CLI exposes synthetic reservations.
    pub fn reserve_batch(
        &mut self,
        run: &str,
        batch: &str,
        ids: &[String],
        now: i64,
    ) -> Result<()> {
        ensure!(
            identifier(batch) && !ids.is_empty(),
            "invalid/empty reservation batch"
        );
        let m = self.manifest(run)?;
        let p = m
            .phases
            .iter()
            .find(|p| p.cases.contains(&ids[0]))
            .context("unknown batch case")?;
        ensure!(
            ids.iter().all(|id| p.cases.contains(id)),
            "batch crosses phase boundary"
        );
        match &p.scenario {
            super::super::manifest::Scenario::Concurrency { batches } => ensure!(
                batches.contains(&ids.to_vec()),
                "batch does not match reviewed concurrency members/order"
            ),
            _ => ensure!(
                ids.len() == 1,
                "non-concurrent phase permits one case per batch"
            ),
        }
        ensure!(
            ids.len() <= m.limits.max_in_flight,
            "batch exceeds max_in_flight"
        );
        ensure!(
            self.scenario_dependencies_ready(run, &m, &p.depends_on)?,
            "prerequisite scenario or provider assertions have not passed"
        );
        // Registry proof readers must see the same snapshot as the reservation.
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let authority: String = tx.query_row(
            "SELECT id FROM authorizations ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            authority == m.registry_authorization,
            "run authority has changed; no new dispatch allowed"
        );
        ensure!(
            self.check_dependencies(run, &m, &p.depends_on)?,
            "prerequisite cases lack completion or settlement evidence"
        );
        let mut sum = 0i64;
        let mut unique = BTreeSet::new();
        for id in ids {
            ensure!(unique.insert(id), "duplicate case in reservation batch");
            let (cost,start,end,state):(i64,i64,i64,String)=tx.query_row("SELECT reservation,window_start,window_end,execution FROM cases WHERE run=?1 AND id=?2",params![run,id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            ensure!(
                state == "UNATTEMPTED",
                "case {id} already reserved: observe only, never replay"
            );
            ensure!(
                now >= start && now < end,
                "case {id} outside absolute execution window"
            );
            sum = sum
                .checked_add(cost)
                .context("batch reservation overflow")?;
        }
        tx.execute(
            "INSERT INTO batches VALUES(?1,?2,?3,?4)",
            params![run, batch, bounded_json(&ids)?, now],
        )?;
        for id in ids {
            tx.execute(
                "UPDATE cases SET execution='RESERVED' WHERE run=?1 AND id=?2",
                params![run, id],
            )?;
        }
        tx.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES(?1,'batch_reserved',?2,?3)",
            params![
                run,
                bounded_json(&json!({"batch":batch,"cases":ids,"reservation":sum}))?,
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn dispatching(&mut self, run: &str, id: &str) -> Result<()> {
        ensure!(self.db.execute("UPDATE cases SET execution='DISPATCHING' WHERE run=?1 AND id=?2 AND execution='RESERVED'",params![run,id])?==1,"case must be durably reserved before dispatch");
        Ok(())
    }
    pub fn finish(
        &mut self,
        run: &str,
        id: &str,
        outcome: Outcome,
        body: Option<&[u8]>,
    ) -> Result<()> {
        let execution = match outcome {
            Outcome::ResponseSaved => "RESPONSE_SAVED",
            Outcome::TransportUncertain => "TRANSPORT_UNCERTAIN",
        };
        ensure!(
            matches!(outcome, Outcome::ResponseSaved) == body.is_some(),
            "result evidence does not match outcome"
        );
        let m = self.manifest(run)?;
        if let Some(bytes) = body {
            ensure!(
                bytes.len() <= m.limits.result_bytes,
                "result exceeds configured result_bytes={}",
                m.limits.result_bytes
            );
            let path = self.root.join(format!(
                "response-{}.bin",
                files::hash(format!("{run}:{id}"))
            ));
            files::publish(&path, bytes)?;
        }
        let tx = self.db.transaction()?;
        ensure!(tx.execute("UPDATE cases SET execution=?3,result_hash=?4,settlement='PENDING' WHERE run=?1 AND id=?2 AND execution='DISPATCHING'",params![run,id,execution,body.map(files::hash)])?==1,"only dispatched cases can finish; result is immutable");
        // Settlement is deliberately unknown. A body/error cannot prove debit or unused authorization.
        tx.commit()?;
        Ok(())
    }
}

impl Registry {
    fn check_dependencies(
        &self,
        run: &str,
        manifest: &Manifest,
        dependencies: &[String],
    ) -> Result<bool> {
        let skipped = self.validated_skips(run)?;
        let debits = self.verified_debits(run)?;
        let mut status = self.db.prepare(
            "SELECT execution,semantic,settlement FROM cases WHERE run=?1 AND phase=?2 AND id=?3",
        )?;
        for dependency in dependencies {
            let phase = manifest
                .phases
                .iter()
                .find(|p| p.id == *dependency)
                .context("unknown dependency phase")?;
            for id in &phase.cases {
                let (execution, semantic, settlement): (String, String, String) = status
                    .query_row(params![run, dependency, id], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?;
                if skipped.contains(id) {
                    continue;
                }
                let case = manifest
                    .cases
                    .iter()
                    .find(|c| c.id == *id)
                    .context("unknown dependency case")?;
                let settlement_verified = if case.unsigned {
                    settlement == "NOT_SIGNED"
                } else {
                    settlement == "USED" && debits.contains_key(id)
                };
                if execution != "COMPLETED" || semantic != "PASSED" || !settlement_verified {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub fn response(&self, run: &str, id: &str) -> Result<Value> {
        let hash: String = self.db.query_row(
            "SELECT result_hash FROM cases WHERE run=?1 AND id=?2 AND execution='COMPLETED'",
            params![run, id],
            |r| r.get(0),
        )?;
        let bytes = files::read_private(&self.root.join(format!(
            "response-{}.bin",
            files::hash(format!("{run}:{id}"))
        )))?;
        ensure!(
            files::hash(&bytes) == hash,
            "case response evidence changed"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }
    pub fn uncertain_unsigned(&mut self, run: &str, id: &str) -> Result<()> {
        let manifest = self.manifest(run)?;
        ensure!(
            manifest
                .cases
                .iter()
                .find(|c| c.id == id)
                .is_some_and(|c| c.unsigned),
            "unsigned result requires an unsigned case"
        );
        self.finish(run, id, Outcome::TransportUncertain, None)?;
        ensure!(self.db.execute("UPDATE cases SET settlement='NOT_SIGNED' WHERE run=?1 AND id=?2 AND execution='TRANSPORT_UNCERTAIN'", params![run,id])? == 1, "unsigned uncertainty state changed");
        Ok(())
    }
    pub fn finish_unsigned(
        &mut self,
        run: &str,
        id: &str,
        body: &[u8],
        passed: bool,
    ) -> Result<()> {
        let manifest = self.manifest(run)?;
        ensure!(
            manifest
                .cases
                .iter()
                .find(|c| c.id == id)
                .is_some_and(|c| c.unsigned),
            "unsigned result requires an unsigned case"
        );
        self.finish(run, id, Outcome::ResponseSaved, Some(body))?;
        // The keyless executable contract establishes NOT_SIGNED, not the seller body.
        ensure!(self.db.execute("UPDATE cases SET execution='COMPLETED',semantic=?3,settlement='NOT_SIGNED' WHERE run=?1 AND id=?2 AND execution='RESPONSE_SAVED'",
            params![run,id,if passed { "PASSED" } else { "FAILED" }])? == 1, "unsigned completion state changed");
        Ok(())
    }
}

impl Registry {
    /// MCP completion is not settlement evidence, even when the provider says success.
    pub fn finish_managed(
        &mut self,
        run: &str,
        id: &str,
        body: Option<&[u8]>,
        passed: bool,
    ) -> Result<()> {
        ensure!(
            self.manifest(run)?
                .cases
                .iter()
                .any(|c| c.id == id && !c.unsigned),
            "managed result requires a paid case"
        );
        self.finish(
            run,
            id,
            if body.is_some() {
                Outcome::ResponseSaved
            } else {
                Outcome::TransportUncertain
            },
            body,
        )?;
        if body.is_some() {
            ensure!(self.db.execute(
                "UPDATE cases SET execution='COMPLETED',semantic=?3 WHERE run=?1 AND id=?2 AND execution='RESPONSE_SAVED'",
                params![run,id,if passed { "PASSED" } else { "FAILED" }])? == 1,
                "managed completion state changed");
        }
        // Retain PENDING until durable application and canonical chain observations
        // establish whether an authorization escaped and whether it was consumed.
        Ok(())
    }
}
