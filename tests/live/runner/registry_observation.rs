//! Explicit fresh snapshots answered by the managed application's normal reconciliation.
use super::*;
impl Registry {
    pub fn request_pool_observation(
        &mut self,
        run: &str,
        pool: &str,
        pool_name: &str,
        now: i64,
    ) -> Result<String> {
        let m = self.manifest(run)?;
        ensure!(
            m.start.pools.iter().any(|p| p == pool_name),
            "observation pool is not selected"
        );
        let session: String = self.db.query_row(&format!("SELECT {} FROM events WHERE run=?1 AND kind='application_session' ORDER BY seq DESC LIMIT 1", document_column("detail")),[run],|r|row_document(r, 0))?;
        let binding: x402_treazury::qualification::Binding = events::object(&session)?;
        ensure!(
            binding.run == run && identifier(&binding.session) && identifier(pool),
            "invalid pool observation session or pool binding"
        );
        ensure!(
            now >= 0 && now < binding.expires_at,
            "observation request outside application window"
        );
        ensure!(
            events::pending_pool(&self.db, run, &binding.session, pool)?.is_none(),
            "pool observation already pending; await its response, do not issue another request"
        );
        let count: i64 = self.db.query_row(
            "SELECT COUNT(*) FROM events WHERE run=?1 AND kind='pool_observation_requested'",
            [run],
            |r| r.get(0),
        )?;
        ensure!(
            count < 10000,
            "pool observation exceeds 10000-request run limit"
        );
        let request = uuid::Uuid::new_v4().to_string();
        self.event(
            run,
            "pool_observation_requested",
            &json!({"request":request,"session":binding.session,"pool":pool,"pool_name":pool_name}),
            now,
        )?;
        Ok(request)
    }
    pub fn pool_observation(
        &self,
        run: &str,
        request: &str,
    ) -> Result<Option<events::ApplicationPoolObservation>> {
        let asked = events::unique(
            &self.db,
            run,
            "pool_observation_requested",
            |r: &events::PoolObservationRequested| r.request == request,
        )?
        .context("unknown pool observation request")?;
        let Some(observed) = events::unique(
            &self.db,
            run,
            "application_pool_observation",
            |r: &events::ApplicationPoolObservation| r.request == request,
        )?
        else {
            return Ok(None);
        };
        ensure!(
            asked.session == observed.session
                && asked.pool == observed.pool
                && asked.pool_name == observed.pool_name,
            "pool observation correlation mismatch"
        );
        ensure!(
            observed.state["treasury_id"] == self.observed_manifest(run)?.treasury_id,
            "pool observation treasury mismatch"
        );
        ensure!(
            observed.query_started_micros <= observed.observed_micros,
            "pool observation timing invalid"
        );
        ensure!(
            events::unique(&self.db, run, "application_session", |b: &Binding| b
                .session
                == observed.session
                && b.run == run)?
            .is_some(),
            "pool observation lacks application session"
        );
        Ok(Some(observed))
    }
}
