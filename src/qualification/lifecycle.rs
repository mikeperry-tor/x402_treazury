//! Structural current-job status parsing shared by Store snapshots and the runner.
use super::state::LifecycleJob;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;

/// Factual fields emitted by current Store lifecycle and status projections.
/// Every field is required on the wire; nullable fields must appear explicitly as `null`.
#[derive(Clone, Debug, Deserialize)]
pub struct CurrentJob {
    pub complete: bool,
    pub timed_out: bool,
    pub quoted: bool,
    pub credit_recorded: bool,
    #[serde(deserialize_with = "super::state::required_nullable")]
    pub source_status: Option<String>,
    #[serde(deserialize_with = "super::state::required_nullable")]
    pub provider_outcome: Option<String>,
}

impl CurrentJob {
    pub fn is_pending(&self) -> bool {
        !self.complete
            && !self.timed_out
            && !matches!(
                self.provider_outcome.as_deref(),
                Some("FAILED" | "REFUNDED" | "INCOMPLETE_DEPOSIT")
            )
            && self.source_status.as_deref() != Some("EXPIRED")
    }

    pub fn is_pre_preparation(&self) -> bool {
        !self.complete
            && !self.timed_out
            && !self.credit_recorded
            && self.source_status.is_none()
            && self.provider_outcome.is_none()
    }

    pub fn is_ready_for_refill(&self) -> bool {
        self.complete
            && self.credit_recorded
            && self.source_status.as_deref() == Some("CONFIRMED")
            && !self.timed_out
    }

    pub fn stage(&self) -> &str {
        self.source_status
            .as_deref()
            .unwrap_or(if self.quoted { "QUOTED" } else { "ALLOCATED" })
    }
}

/// Parse required current-schema funding-job fields without defaulting omitted keys.
pub fn parse_job(job: &Value) -> Result<CurrentJob> {
    let status = crate::config_io::decode_json(job)
        .context("lifecycle job evidence missing or malformed")?;
    validate_status(status)
}

pub(crate) fn job_status(job: &crate::rotation::store::funding::FundingJob) -> Result<CurrentJob> {
    validate_status(CurrentJob {
        complete: job.complete,
        quoted: job.quoted,
        timed_out: job.timed_out,
        credit_recorded: job.credit_recorded,
        provider_outcome: job.provider_outcome.clone(),
        source_status: job.source_status.clone(),
    })
}

pub fn lifecycle_job_status(job: &LifecycleJob) -> Result<CurrentJob> {
    validate_status(CurrentJob {
        complete: job.complete,
        quoted: job.quoted,
        timed_out: job.timed_out,
        credit_recorded: job.credit_recorded,
        provider_outcome: job.provider_outcome.clone(),
        source_status: job.source_status.clone(),
    })
}

fn validate_status(status: CurrentJob) -> Result<CurrentJob> {
    ensure!(
        matches!(
            status.source_status.as_deref(),
            None | Some(
                "PREPARING"
                    | "PREPARED"
                    | "BROADCAST_REQUESTED"
                    | "BROADCAST"
                    | "UNKNOWN"
                    | "CONFIRMED"
                    | "EXPIRED"
            )
        ),
        "unrecognized lifecycle source status"
    );
    ensure!(
        matches!(
            status.provider_outcome.as_deref(),
            None | Some("SUCCESS" | "FAILED" | "REFUNDED" | "INCOMPLETE_DEPOSIT")
        ),
        "unrecognized lifecycle provider outcome"
    );
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_job_rejects_positional_arrays_and_unrecognized_statuses() {
        assert!(parse_job(&json!([false, false, true, false, "BROADCAST", null])).is_err());
        let valid = json!({
            "complete": false,
            "timed_out": false,
            "quoted": false,
            "credit_recorded": false,
            "source_status": null,
            "provider_outcome": null
        });
        assert!(parse_job(&valid).unwrap().is_pre_preparation());
        for (field, value) in [
            ("source_status", json!("UNRECOGNIZED")),
            ("provider_outcome", json!("UNRECOGNIZED")),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = value;
            assert!(parse_job(&invalid).is_err(), "{field}");
        }
    }
}
