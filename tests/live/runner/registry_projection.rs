//! One read snapshot for dispatch and settlement decisions.
use super::*;
use events::QualificationEvent;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize, Deserialize)]
pub(crate) struct CaseRow {
    pub case: String,
    pub execution: String,
    pub semantic: String,
    pub settlement: String,
    pub phase: String,
}

#[derive(Default)]
pub(crate) struct RoundState {
    pub started: bool,
    pub generation: Option<u64>,
    pub restart: RestartState,
}
#[derive(Default)]
pub(crate) struct RestartState {
    pub requested: Option<usize>,
    pub drained: Option<usize>,
    pub completed: Option<usize>,
}
impl RestartState {
    pub fn record(&mut self, kind: &str, at: usize) -> Result<()> {
        match kind {
            "restart_requested" if self.requested.is_none() => self.requested = Some(at),
            "restart_drained" if self.requested.is_some() && self.drained.is_none() => {
                self.drained = Some(at)
            }
            "restart_completed" if self.drained.is_some() && self.completed.is_none() => {
                self.completed = Some(at)
            }
            _ => anyhow::bail!("unexpected restart transition"),
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ScenarioStatus {
    #[default]
    Failed,
    Incomplete,
    Passed,
}

impl ScenarioStatus {
    pub fn evaluate(evidence: &Value, phase: &crate::manifest::Phase) -> Result<Self> {
        use crate::manifest::Scenario;
        let (_, provider) = crate::semantics::qualification(evidence, Some(&phase.cases))?;
        let (_, help) = crate::help::qualification(evidence, Some(&phase.cases))?;
        if !provider || !help {
            return Ok(Self::Failed);
        }
        let status = |row: &Value| match row["status"].as_str() {
            Some("passed") => Self::Passed,
            Some("incomplete") => Self::Incomplete,
            _ => Self::Failed,
        };
        let matching = |row: &&Value| row["phase"] == phase.id;
        let worst = |rows: Vec<Self>| rows.into_iter().min().unwrap_or_default();
        Ok(match &phase.scenario {
            Scenario::Rotation { .. }
            | Scenario::RefillService { .. }
            | Scenario::Lifecycle { .. } => worst(
                evidence["rotation"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(matching)
                    .map(status)
                    .collect(),
            ),
            Scenario::Concurrency { batches } => {
                let rows = evidence["concurrency"]
                    .as_array()
                    .context("concurrency evidence missing")?;
                worst(
                    batches
                        .iter()
                        .map(|batch| {
                            let cases = json!(batch);
                            worst(
                                rows.iter()
                                    .filter(matching)
                                    .filter(|row| row["cases"] == cases)
                                    .map(status)
                                    .collect(),
                            )
                        })
                        .collect(),
                )
            }
            Scenario::Reliability { .. } => {
                let groups = evidence["reliability"]
                    .as_array()
                    .context("reliability evidence missing")?;
                worst(
                    phase
                        .cases
                        .iter()
                        .map(|id| {
                            worst(
                                groups
                                    .iter()
                                    .flat_map(|g| g["samples"].as_array().into_iter().flatten())
                                    .filter(matching)
                                    .filter(|row| row["case"] == *id)
                                    .map(status)
                                    .collect(),
                            )
                        })
                        .collect(),
                )
            }
            _ => Self::Passed,
        })
    }
}
#[derive(Default)]
pub(crate) struct PhaseReadiness {
    pub rounds: BTreeMap<usize, RoundState>,
    pub cases_ready: bool,
    pub scenario: ScenarioStatus,
}
pub(crate) struct QualificationProjection {
    pub phases: BTreeMap<String, PhaseReadiness>,
    pub admitted: BTreeSet<String>,
    pub debits: BTreeMap<String, Value>,
    pub cases: Vec<CaseRow>,
    pub evidence: Value,
}
impl QualificationProjection {
    fn from_run(
        m: &Manifest,
        cases: Vec<CaseRow>,
        events: &[QualificationEvent],
        skipped: &BTreeSet<String>,
        debits: BTreeMap<String, Value>,
    ) -> Result<Self> {
        let mut phases = BTreeMap::new();
        let mut admitted = BTreeSet::new();
        for (at, e) in events.iter().enumerate() {
            use QualificationEvent::*;
            let (phase, round) = match e {
                ApplicationPayment(p) => {
                    admitted.insert(p.case.clone());
                    continue;
                }
                RotationStarted(v) => (&v.phase, v.round),
                RestartRequested(v) => (&v.phase, v.round),
                RestartDrained(v) => (&v.phase, v.round),
                RestartCompleted(v) => (&v.phase, v.round),
                _ => continue,
            };
            let state = phases
                .entry(phase.clone())
                .or_insert_with(PhaseReadiness::default)
                .rounds
                .entry(round)
                .or_default();
            match e {
                RotationStarted(_) => {
                    ensure!(!state.started, "duplicate rotation start");
                    state.started = true;
                }
                RestartRequested(_) | RestartDrained(_) | RestartCompleted(_) => {
                    ensure!(state.started && round == 0, "restart outside initial round");
                    state.restart.record(e.kind(), at)?;
                }
                _ => unreachable!(),
            }
        }
        let by_id: BTreeMap<_, _> = cases.iter().map(|c| (c.case.as_str(), c)).collect();
        let reviewed: BTreeMap<_, _> = m.cases.iter().map(|c| (c.id.as_str(), c)).collect();
        for phase in &m.phases {
            let mut ready = true;
            for id in &phase.cases {
                let row = by_id.get(id.as_str()).context("phase case missing")?;
                ensure!(row.phase == phase.id, "case phase changed");
                if skipped.contains(id) {
                    continue;
                }
                let case = reviewed.get(id.as_str()).context("case not reviewed")?;
                let settled = if case.unsigned {
                    row.settlement == "NOT_SIGNED"
                } else {
                    row.settlement == "USED" && debits.contains_key(id)
                };
                ready &= row.execution == "COMPLETED" && row.semantic == "PASSED" && settled;
            }
            phases.entry(phase.id.clone()).or_default().cases_ready = ready;
        }
        Ok(Self {
            phases,
            admitted,
            debits,
            cases,
            evidence: Value::Null,
        })
    }
}

impl Registry {
    pub(crate) fn projection(
        &self,
        m: &Manifest,
        scenarios: bool,
    ) -> Result<QualificationProjection> {
        let tx = self
            .db
            .is_autocommit()
            .then(|| self.db.unchecked_transaction())
            .transpose()?;
        let run = &m.run_id;
        let rows = self
            .db
            .prepare(
                "SELECT phase,id,execution,semantic,settlement FROM cases WHERE run=?1 ORDER BY id",
            )?
            .query_map([run], |r| {
                Ok(CaseRow {
                    phase: r.get(0)?,
                    case: r.get(1)?,
                    execution: r.get(2)?,
                    semantic: r.get(3)?,
                    settlement: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            rows.len() == m.cases.len(),
            "case inventory differs from manifest"
        );
        let skipped = self.validated_skips(run)?;
        let payments = self.payment_events(run)?;
        let debits = super::debits::verified(&payments)?;
        let mut records = Vec::new();
        let mut stmt=self.db.prepare("SELECT kind,detail FROM events WHERE run=?1 AND kind IN ('application_payment','rotation_started','restart_requested','restart_drained','restart_completed') ORDER BY seq")?;
        let mut cursor = stmt.query([run])?;
        while let Some(row) = cursor.next()? {
            ensure!(
                records.len() < 50000,
                "projection exceeds 50000 runtime events"
            );
            records.push(QualificationEvent::decode(
                &row.get::<_, String>(0)?,
                &row.get::<_, String>(1)?,
            )?);
        }
        drop(cursor);
        let mut result = QualificationProjection::from_run(m, rows, &records, &skipped, debits)?;
        if scenarios {
            let events = self.report_runtime_events(Some(run))?;
            let application = match self.application_evidence(run) {
                Ok(application) => application,
                Err(error) if !result.debits.is_empty() => return Err(error),
                Err(_) => json!({"status":"invalid_or_incomplete"}),
            };
            let mut evidence = json!({"cases":result.cases,"application_evidence":application});
            evidence["runtime_events"] = Value::Array(events);
            let passed = self.evaluate_scenarios(m, &mut evidence, Ok(&result.debits))?;
            for ((phase, round), generation) in passed {
                let status = result
                    .phases
                    .get_mut(&phase)
                    .and_then(|p| p.rounds.get_mut(&round))
                    .context("verified rotation lacks start")?;
                status.generation = Some(generation);
            }
            for phase in &m.phases {
                result
                    .phases
                    .get_mut(&phase.id)
                    .context("missing phase")?
                    .scenario = ScenarioStatus::evaluate(&evidence, phase)?;
            }
            result.evidence = evidence;
        }
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(result)
    }
    /// Archived interval checks use only the retained session and network facts.
    /// They must not depend on current dispatch eligibility or current pins.
    pub(crate) fn network_evidence(&self, run: &str) -> Result<Value> {
        let mut stmt=self.db.prepare("SELECT kind,detail,at FROM events WHERE run=?1 AND kind IN ('application_session','child_finished','application_claim','application_payment','application_network_scope') ORDER BY seq LIMIT 50001")?;
        let mut rows = stmt.query([run])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            ensure!(
                events.len() < 50000,
                "network evidence exceeds 50000 runtime events"
            );
            events.push(x402_treazury::qualification::archive::observation(
                run.to_owned(),
                row.get(0)?,
                &row.get::<_, String>(1)?,
                row.get(2)?,
            )?);
        }
        let mut evidence = json!({});
        evidence["runtime_events"] = Value::Array(events);
        Ok(evidence)
    }
    pub(crate) fn receipt_evidence_for_recovery(&self, run: &str) -> Result<Value> {
        let tx = self.db.unchecked_transaction()?;
        self.application_evidence(run)?;
        let mut evidence = json!({});
        evidence["runtime_events"] = Value::Array(self.payment_events(run)?);
        tx.commit()?;
        Ok(evidence)
    }
}
impl QualificationProjection {
    pub(crate) fn dependencies(&self, ids: &[String]) -> bool {
        ids.iter().all(|id| {
            self.phases
                .get(id)
                .is_some_and(|phase| phase.cases_ready && phase.scenario == ScenarioStatus::Passed)
        })
    }
}
