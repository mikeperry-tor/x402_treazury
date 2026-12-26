//! Scenario evaluators retain the decision separately from its display fields.
use super::*;
use crate::manifest::{Phase, Scenario};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Passed,
    Failed,
    Incomplete,
    Invalid,
    ManualReviewRequired,
    NotExecuted,
    Unobserved,
}
#[derive(Serialize)]
pub(crate) struct Assessment {
    pub status: Status,
    #[serde(flatten)]
    pub detail: Value,
}
impl Assessment {
    pub fn new(status: Status, detail: Value) -> Self {
        Self { status, detail }
    }
}
#[derive(Serialize)]
pub(crate) struct Check {
    pub case: String,
    pub required: bool,
    #[serde(flatten)]
    pub assessment: Assessment,
}
#[derive(Default)]
pub(crate) struct Section {
    pub rows: Vec<Assessment>,
    pub phases: BTreeMap<String, Vec<Status>>,
}
impl Section {
    pub fn record(&mut self, phase: &str, status: Status) {
        self.phases
            .entry(phase.to_owned())
            .or_default()
            .push(status);
    }
    pub fn invalid(error: anyhow::Error) -> Self {
        Self {
            rows: vec![Assessment::new(
                Status::Invalid,
                json!({"reason":error.to_string()}),
            )],
            ..Self::default()
        }
    }
}
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    #[default]
    Failed,
    Incomplete,
    Passed,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Outcome {
    Passed,
    Failed,
    Incomplete,
}
impl Outcome {
    pub fn include(&mut self, status: Status) {
        match status {
            Status::Passed => (),
            Status::Failed if *self != Self::Incomplete => *self = Self::Failed,
            _ => *self = Self::Incomplete,
        }
    }
}
#[derive(Default)]
pub(crate) struct Scenarios {
    pub provider: Vec<Check>,
    pub help: Vec<Check>,
    pub help_invalid: Option<Assessment>,
    pub reliability: Section,
    pub rotation: Section,
    pub concurrency: Section,
    pub generations: crate::rotation_report::PassedRounds,
}
impl Scenarios {
    fn assertions(&self, selected: Option<&[String]>) -> Outcome {
        let mut status = Outcome::Passed;
        for check in self
            .provider
            .iter()
            .chain(&self.help)
            .filter(|c| c.required && selected.is_none_or(|ids| ids.contains(&c.case)))
        {
            status.include(check.assessment.status);
        }
        status
    }
    pub fn readiness(&self, phase: &Phase) -> Readiness {
        use Readiness::*;
        if self.assertions(Some(&phase.cases)) != Outcome::Passed {
            return Failed;
        }
        let (section, count) = match &phase.scenario {
            Scenario::Rotation { .. }
            | Scenario::Lifecycle { .. }
            | Scenario::RefillService { .. } => (&self.rotation, 1),
            Scenario::Reliability { .. } => (&self.reliability, phase.cases.len()),
            Scenario::Concurrency { batches } => (&self.concurrency, batches.len()),
            _ => return Passed,
        };
        let Some(rows) = section.phases.get(&phase.id) else {
            return Failed;
        };
        if rows.len() != count
            || rows
                .iter()
                .any(|v| !matches!(v, Status::Passed | Status::Incomplete))
        {
            Failed
        } else if rows.contains(&Status::Incomplete) {
            Incomplete
        } else {
            Passed
        }
    }
    pub fn outcome(&self) -> Outcome {
        let mut result = self.assertions(None);
        if let Some(invalid) = &self.help_invalid {
            result.include(invalid.status);
        }
        for row in self
            .rotation
            .rows
            .iter()
            .chain(&self.reliability.rows)
            .chain(&self.concurrency.rows)
        {
            result.include(row.status);
        }
        result
    }
    pub fn render(self, report: &mut Value) -> Result<()> {
        report["provider_semantics"] = serde_json::to_value(self.provider)?;
        report["help_stages"] = match self.help_invalid {
            Some(invalid) => serde_json::to_value(vec![invalid])?,
            None => serde_json::to_value(self.help)?,
        };
        report["reliability"] = serde_json::to_value(self.reliability.rows)?;
        report["rotation"] = serde_json::to_value(self.rotation.rows)?;
        report["concurrency"] = serde_json::to_value(self.concurrency.rows)?;
        Ok(())
    }
}

pub(super) enum Application {
    Unavailable,
    Invalid,
    Verified(usize),
}

#[cfg(test)]
impl Scenarios {
    pub fn fixture(input: &Value) -> Result<Self> {
        let mut result = Self::default();
        for (name, checks) in [
            ("provider_semantics", &mut result.provider),
            ("help_stages", &mut result.help),
        ] {
            let mut seen = std::collections::BTreeSet::new();
            for row in input[name].as_array().context("fixture checks missing")? {
                let case = row["case"].as_str().context("fixture case missing")?;
                ensure!(seen.insert(case), "duplicate check");
                let status =
                    serde_json::from_value(row["status"].clone()).unwrap_or(Status::Unobserved);
                checks.push(Check {
                    case: case.to_owned(),
                    required: row["required"]
                        .as_bool()
                        .context("fixture missing required flag")?,
                    assessment: Assessment::new(status, json!({})),
                });
            }
        }
        for row in input["concurrency"].as_array().into_iter().flatten() {
            let status = serde_json::from_value(row["status"].clone())?;
            result.concurrency.record(
                row["phase"].as_str().context("fixture phase missing")?,
                status,
            );
            result
                .concurrency
                .rows
                .push(Assessment::new(status, json!({})));
        }
        Ok(result)
    }
    pub fn qualification(&self, ids: Option<&[String]>) -> (bool, bool) {
        let result = self.assertions(ids);
        (result != Outcome::Incomplete, result == Outcome::Passed)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dependency_samples_are_local_and_incomplete_evidence_precedes_failure() {
        let mut phase = crate::tests::manifest().phases.remove(0);
        phase.scenario = Scenario::Reliability {
            min_spacing_seconds: 1,
            later_utc_day: false,
        };
        let mut decisions = Scenarios::default();
        decisions.reliability.record(&phase.id, Status::Passed);
        decisions
            .reliability
            .rows
            .push(Assessment::new(Status::Incomplete, json!({})));
        decisions
            .concurrency
            .rows
            .push(Assessment::new(Status::Failed, json!({})));
        assert!(decisions.readiness(&phase) == Readiness::Passed);
        assert_eq!(decisions.outcome(), Outcome::Incomplete);
        decisions.reliability.rows[0].status = Status::Passed;
        assert_eq!(decisions.outcome(), Outcome::Failed);
        phase.scenario = Scenario::Concurrency {
            batches: vec![phase.cases.clone()],
        };
        assert!(decisions.readiness(&phase) == Readiness::Failed);
        decisions.concurrency.record(&phase.id, Status::Incomplete);
        assert!(decisions.readiness(&phase) == Readiness::Incomplete);
        decisions.concurrency.phases.get_mut(&phase.id).unwrap()[0] = Status::Failed;
        assert!(decisions.readiness(&phase) == Readiness::Failed);
    }
}
