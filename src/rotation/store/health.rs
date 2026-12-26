//! Funding health follows the current operation. Job replacement resets it,
//! while reserve inspection can recover stall age from archived attempts.
use super::*;

pub(super) fn reset_job(tx: &rusqlite::Transaction<'_>, job: &str) -> Result<()> {
    tx.execute("DELETE FROM funding_health WHERE job_id=?1", [job])?;
    Ok(())
}

const STALL_CONFLICT: &str = "ON CONFLICT(job_id) DO UPDATE SET started_at=CASE
             WHEN typeof(funding_health.started_at)='integer' AND funding_health.started_at>=0
             THEN funding_health.started_at
             ELSE excluded.started_at
         END";

pub(super) fn persist_stall_start(
    tx: &rusqlite::Transaction<'_>,
    job: &str,
    started: u64,
) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO funding_health(job_id,started_at) VALUES (?1,?2)
         {STALL_CONFLICT}"
        ),
        params![job, i64::try_from(started)?],
    )?;
    Ok(())
}

pub(super) fn broadcast_started(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    now: u64,
) -> Result<bool> {
    Ok(tx.execute(
        &format!(
            "INSERT INTO funding_health(job_id,started_at)
                  SELECT job_id,?2 FROM funding_progress WHERE operation_id=?1
                  {STALL_CONFLICT}"
        ),
        params![id, i64::try_from(now)?],
    )? != 0)
}

impl Store {
    pub fn mark_funding_operation_timeout(&mut self, id: &str, operation: &str) -> Result<()> {
        self.db.execute("INSERT INTO funding_health(job_id,timed_out) SELECT ?1,1 WHERE EXISTS(SELECT 1 FROM funding_progress j JOIN funding_jobs f ON f.id=j.job_id WHERE j.job_id=?1 AND j.operation_id=?2 AND f.completion_outcome IS NULL) ON CONFLICT(job_id) DO UPDATE SET timed_out=1",params![id,operation])?;
        Ok(())
    }

    /// Report the owner's combined outcomes without granting phase/financial
    /// authority. Exact operation binding discards late archived callbacks.
    pub fn record_funding_observation_health(
        &mut self,
        job: &str,
        operation: &str,
        next: u64,
        streak: u32,
        error: Option<&str>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        let completed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_jobs WHERE id=?1 AND completion_outcome IS NOT NULL AND readiness_requirement IS NOT NULL)",
            [job], |row| row.get(0),
        )?;
        let next = if completed { 0 } else { next };
        let error = if completed { None } else { error };
        let changed = tx.execute("UPDATE funding_progress SET next_poll=?3,last_error=?4 WHERE job_id=?1 AND operation_id=?2",params![job,operation,i64::try_from(next)?,error])?;
        if changed == 1 {
            let streak = if completed { 0 } else { streak };
            tx.execute("INSERT INTO funding_health(job_id,error_streak) VALUES(?1,?2) ON CONFLICT(job_id) DO UPDATE SET error_streak=excluded.error_streak",params![job,streak])?;
            if completed {
                tx.execute(
                    "UPDATE funding_health SET timed_out=0 WHERE job_id=?1",
                    [job],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
