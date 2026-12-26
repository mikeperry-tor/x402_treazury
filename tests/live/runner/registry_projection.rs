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
    #[serde(default)]
    pub phase: String,
}

#[derive(Default)]
pub(crate) struct RoundState {
    pub started: bool,
    pub generation: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TimelineBounds {
    pub valid_timestamps: bool,
    pub latest_at: Option<u64>,
    pub started_count: u64,
    pub started_at: Option<u64>,
}

use super::decisions::{Outcome, Readiness, Status};
pub(crate) struct Evaluation {
    pub timeline: TimelineBounds,
    pub application: bool,
    pub outage: bool,
    pub outcome: Outcome,
}
#[derive(Default)]
pub(crate) struct PhaseReadiness {
    pub rounds: BTreeMap<usize, RoundState>,
    pub cases_ready: bool,
    pub scenario: Readiness,
}
pub(crate) struct QualificationProjection {
    pub phases: BTreeMap<String, PhaseReadiness>,
    pub admitted: BTreeSet<String>,
    pub payments: VerifiedPayments,
    pub cases: Vec<CaseRow>,
    pub evaluation: Option<Evaluation>,
    pub skipped: BTreeSet<String>,
}
impl QualificationProjection {
    fn from_run(
        m: &Manifest,
        cases: Vec<CaseRow>,
        events: &[CurrentEvent],
        skipped: BTreeSet<String>,
        payments: VerifiedPayments,
    ) -> Result<Self> {
        let mut phases = BTreeMap::new();
        let mut admitted = BTreeSet::new();
        for record in events {
            let e = &record.detail;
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
                    ensure!(
                        m.phases.iter().any(|p| p.id == *phase
                            && matches!(p.scenario, crate::manifest::Scenario::Lifecycle { .. })),
                        "restart outside lifecycle"
                    );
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
                    row.settlement == "USED" && payments.proofs.contains_key(id)
                };
                ready &= row.execution == "COMPLETED" && row.semantic == "PASSED" && settled;
            }
            phases.entry(phase.id.clone()).or_default().cases_ready = ready;
        }
        Ok(Self {
            phases,
            admitted,
            payments,
            cases,
            evaluation: None,
            skipped,
        })
    }
}

pub(super) enum Scope {
    Admissions,
    Payments,
    Claims,
    Dispatch,
    Scenarios,
}

pub(crate) struct CurrentEvent {
    pub(crate) detail: QualificationEvent,
    pub(crate) at: Option<u64>,
}

impl CurrentEvent {
    pub(crate) fn decode_matching(events: &[Value], kinds: &[&str]) -> Result<Vec<Self>> {
        let mut decoded = Vec::new();
        for event in events {
            let Some(kind) = event["kind"].as_str() else {
                continue;
            };
            if kinds.contains(&kind) {
                decoded.push(Self {
                    detail: QualificationEvent::decode_value(kind, &event["detail"])?,
                    at: event.get("at").and_then(Value::as_u64),
                });
            }
        }
        Ok(decoded)
    }

    #[cfg(test)]
    pub(crate) fn from_values(events: &[Value]) -> Result<Vec<Self>> {
        events
            .iter()
            .map(|event| {
                let kind = event["kind"]
                    .as_str()
                    .context("event kind missing")?;
                Ok(Self {
                    detail: QualificationEvent::decode_value(kind, &event["detail"])?,
                    at: event.get("at").and_then(Value::as_u64),
                })
            })
            .collect()
    }
}

pub(super) const HELP_EVENT_KINDS: &[&str] = &[
    "application_claim",
    "application_help",
    "application_finished",
];

pub(super) const SCENARIO_EVENT_KINDS: &[&str] = &[
    "execution_started",
    "mcp_dispatch_intent",
    "mcp_finished",
    "child_finished",
    "application_session",
    "application_claim",
    "application_help",
    "application_payment",
    "application_receipt",
    "application_debit_verified",
    "application_finished",
    "payment_observed",
    "tor_outage_qualified",
    "rotation_promotion",
    "pool_observation_requested",
    "application_pool_observation",
    "rotation_started",
    "rotation_refill_ready",
    "restart_requested",
    "restart_drained",
    "restart_completed",
];

impl Registry {
    pub(super) fn current_events(&self, run: &str, scope: Scope) -> Result<Vec<CurrentEvent>> {
        let limit = if matches!(scope, Scope::Claims) { 20000 } else { 50000 };
        let scenario_in = SCENARIO_EVENT_KINDS
            .iter()
            .map(|kind| format!("'{kind}'"))
            .collect::<Vec<_>>()
            .join(",");
        let mut statement = self.db.prepare(
            &format!("SELECT kind,{},at FROM events WHERE run=?1 AND (
                ((?5 OR ?7) AND kind IN ('application_claim','application_finished'))
                OR (NOT ?5 AND kind='application_payment') OR (?4 AND kind IN ('application_receipt','application_debit_verified','payment_observed'))
                OR (?2 AND kind IN ('rotation_started','restart_requested','restart_drained','restart_completed'))
                OR (?3 AND kind IN ({scenario_in}))
             ) ORDER BY seq LIMIT ?6", document_column("detail")),
        )?;
        let mut rows = statement.query(params![
            run,
            matches!(scope, Scope::Scenarios | Scope::Dispatch),
            matches!(scope, Scope::Scenarios),
            matches!(scope, Scope::Scenarios | Scope::Payments),
            matches!(scope, Scope::Claims),
            i64::try_from(limit + 1)?,
            matches!(scope, Scope::Admissions)
        ])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            ensure!(
                records.len() < limit,
                "projection exceeds {limit} runtime events"
            );
            records.push(CurrentEvent {
                detail: QualificationEvent::decode(
                    &row.get::<_, String>(0)?,
                    &row_document(row, 1)?,
                )?,
                at: row
                    .get::<_, Option<i64>>(2)?
                    .and_then(|v| u64::try_from(v).ok()),
            });
        }
        Ok(records)
    }
}

impl Registry {
    pub(super) fn case_rows(&self, run: &str) -> Result<Vec<CaseRow>> {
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
        Ok(rows)
    }

    fn timeline_bounds(&self, run: &str) -> Result<TimelineBounds> {
        let (invalid, latest, started_count, started_at): (i64, Option<i64>, i64, Option<i64>) =
            self.db.query_row(
                "SELECT COUNT(CASE WHEN at IS NULL OR typeof(at)!='integer' OR at < 0 THEN 1 END),\
                 MAX(CASE WHEN typeof(at)='integer' AND at >= 0 THEN at END),\
                 COUNT(CASE WHEN kind='execution_started' THEN 1 END),\
                 MIN(CASE WHEN kind='execution_started' AND typeof(at)='integer' AND at >= 0 THEN at END) \
                 FROM events WHERE run=?1",
                [run],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        Ok(TimelineBounds {
            valid_timestamps: invalid == 0,
            latest_at: latest.and_then(|v| u64::try_from(v).ok()),
            started_count: u64::try_from(started_count).unwrap_or(u64::MAX),
            started_at: started_at.and_then(|v| u64::try_from(v).ok()),
        })
    }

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
        let rows = self.case_rows(run)?;
        ensure!(
            rows.len() == m.cases.len(),
            "case inventory differs from manifest"
        );
        let skipped = self.validated_skips(run)?;
        let scope = if scenarios {
            Scope::Scenarios
        } else {
            Scope::Dispatch
        };
        let records = self.current_events(run, scope)?;
        // Without scenario evaluation, keep the separate payment and dispatch
        // row budgets. Neither projection can crowd the other out.
        let payments = if scenarios {
            super::debits::verified(&records)?
        } else {
            super::debits::verified(&self.current_events(run, Scope::Payments)?)?
        };
        let mut result = QualificationProjection::from_run(m, rows, &records, skipped, payments)?;
        if scenarios {
            let (_, count, completion) = Self::application_observation(
                m,
                &result.cases,
                &records,
                &result.payments.proofs,
            )?;
            let claims = decisions::Application::Verified(count);
            let timeline = self.timeline_bounds(run)?;
            let outage = records
                .iter()
                .any(|e| matches!(e.detail, QualificationEvent::TorOutageQualified(_)));
            let decisions = self.evaluate_scenarios_typed(
                m,
                &result.cases,
                ScenarioEvents {
                    help: Ok(&records),
                    scenarios: Ok(&records),
                    degrade_help: false,
                },
                claims,
                Ok(&result.payments),
            )?;
            for phase in &m.phases {
                result
                    .phases
                    .get_mut(&phase.id)
                    .context("missing phase")?
                    .scenario = decisions.readiness(phase);
            }
            result.evaluation = Some(Evaluation {
                timeline,
                application: completion,
                outage,
                outcome: decisions.outcome(),
            });
            for ((phase, round), generation) in decisions.generations {
                let status = result
                    .phases
                    .get_mut(&phase)
                    .and_then(|p| p.rounds.get_mut(&round))
                    .context("verified rotation lacks start")?;
                status.generation = Some(generation);
            }
        }
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(result)
    }
    /// Archived interval checks use only the retained session and network facts.
    /// They must not depend on current dispatch eligibility or current pins.
    pub(crate) fn network_evidence(&self, run: &str) -> Result<Value> {
        let mut stmt=self.db.prepare(&format!("SELECT kind,{},at FROM events WHERE run=?1 AND kind IN ('application_session','child_finished','application_claim','application_payment','application_network_scope') ORDER BY seq LIMIT 50001", document_column("detail")))?;
        let mut rows = stmt.query([run])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            ensure!(
                events.len() < 50000,
                "network evidence exceeds 50000 runtime events"
            );
            events.push(events::archive_observation(
                run.to_owned(),
                row.get(0)?,
                &row_document(row, 1)?,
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
                .is_some_and(|phase| phase.cases_ready && phase.scenario == Readiness::Passed)
        })
    }
}

impl QualificationProjection {
    pub fn summary(&self, m: &Manifest) -> Result<Outcome> {
        let evaluation = self
            .evaluation
            .as_ref()
            .context("missing scenario evidence")?;
        let mut outcome = evaluation.outcome;
        for c in &self.cases {
            if self.skipped.contains(&c.case) {
                continue;
            }
            if c.execution != "COMPLETED"
                || !matches!(
                    c.settlement.as_str(),
                    "NOT_SIGNED" | "USED" | "EXPIRED_UNUSED"
                )
                || !crate::execution::has_debit(
                    &c.case,
                    Some(&c.settlement),
                    Some(&c.semantic),
                    m,
                    &self.payments.proofs,
                )
            {
                return Ok(Outcome::Incomplete);
            }
            let expected_failure = evaluation.outage
                && c.semantic == "FAILED"
                && crate::tor::outage::uncached(m, &c.case);
            if c.semantic != "PASSED" && !expected_failure {
                outcome.include(Status::Failed);
            }
        }
        Ok(outcome)
    }
}
