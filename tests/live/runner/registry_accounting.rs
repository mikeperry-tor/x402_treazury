use super::*;
impl Registry {
    pub fn capture_accounting(&self, run: &str, session: &str, now: i64) -> Result<()> {
        self.validate_accounting_session(run, session, now)?;
        let exists = events::unique(
            &self.db,
            run,
            "accounting_observed",
            |e: &events::AccountingObserved| e.session == session,
        )?
        .is_some();
        ensure!(!exists, "duplicate accounting session");
        let state = self
            .root
            .parent()
            .context("registry state directory missing")?;
        let owner = files::lock(&state.join("owner.lock"))?;
        let snapshot = serde_json::to_value(x402_treazury::rotation::store::qualification_state_owned(state, &owner, x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&self.manifest(run)?.treasury_id))?)?;

        let data = crate::accounting::capture(&snapshot)?;
        let attempts = self.source_attribution_rows(run)?;
        crate::accounting_attribution::source(&data, &attempts)?;
        self.event(
            run,
            "accounting_observed",
            &json!({"session":session,"data":data,"source_attempts":attempts}),
            now,
        )
    }
    fn source_attribution_rows(&self, run: &str) -> Result<Vec<Value>> {
        let mut statement=self.db.prepare("SELECT s.operation,s.input_zatoshis,s.released FROM funding_source_attempts s JOIN funding_permits p ON p.job=s.job WHERE p.run=?1 ORDER BY s.operation LIMIT 10001")?;
        let rows=statement.query_map([run],|r| Ok(json!({"operation":r.get::<_,String>(0)?,"input_zatoshis":r.get::<_,i64>(1)?,"released":r.get::<_,bool>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.len() > 10000 {
            diagnostic!(
                "source attribution exceeds 10000 operations; export/review support required"
            );
            anyhow::bail!(
                "source attribution exceeds 10000 operations; export/review support required"
            );
        }
        Ok(rows)
    }
    fn validate_accounting_session(&self, run: &str, session: &str, at: i64) -> Result<()> {
        ensure!(
            !session.is_empty() && at >= 0,
            "invalid accounting session/time"
        );
        let count = events::count(&self.db, run, "application_session", |time, b: &Binding| {
            b.session == session && b.run == run && time <= at
        })?;
        ensure!(count == 1, "accounting lacks registered session");
        let closed = events::count(
            &self.db,
            run,
            "child_finished",
            |time, e: &events::ChildFinished| {
                e.session == session && e.success && !e.forced_kill && e.valid_output && time <= at
            },
        )?;
        ensure!(closed == 1, "accounting lacks clean owned child exit");
        Ok(())
    }
    pub(super) fn accounting_report(&self, run: &str) -> Result<Value> {
        let manifest = self.observed_manifest(run)?;
        let (raw_baseline, expected_hash): (String, String) = self.db.query_row(
            &format!("SELECT {},baseline_hash FROM identity WHERE singleton=1", document_column("baseline")),
            [],
            |r| Ok((row_document(r, 0)?, r.get(1)?)),
        )?;
        ensure!(
            files::hash(raw_baseline.as_bytes()) == expected_hash,
            "accounting baseline hash mismatch"
        );
        let baseline: Value = parse_json(raw_baseline.as_bytes())?;
        let mut q = self.db.prepare(
            &format!("SELECT {},at FROM events WHERE run=?1 AND kind='accounting_observed' ORDER BY seq LIMIT 10001", document_column("detail")),
        )?;
        let observations = q
            .query_map([run], |r| Ok((row_document(r, 0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if observations.len() > 10000 {
            diagnostic!("accounting report exceeds 10000 snapshots; export/review support required");
            anyhow::bail!(
                "accounting report exceeds 10000 snapshots; export/review support required"
            );
        }
        let mut sessions = std::collections::BTreeSet::new();
        let mut result = Vec::new();
        for (raw, at) in observations {
            let observation: Value = parse_json(raw.as_bytes())?;
            let session = observation["session"]
                .as_str()
                .context("accounting session missing")?;
            ensure!(
                sessions.insert(session.to_owned()),
                "duplicate accounting session"
            );
            self.validate_accounting_session(run, session, at)?;
            ensure!(
                observation["data"]["treasury_id"] == manifest.treasury_id,
                "accounting treasury mismatch"
            );
            let attributed = crate::accounting_attribution::source(
                &observation["data"],
                observation["source_attempts"]
                    .as_array()
                    .context("invalid attributed attempts")?,
            )?;
            result.push(json!({"session":session,"observed_at":at,"summary":crate::accounting::summarize(&observation["data"])?,"run_source_accounting":attributed,"baseline_comparison":crate::accounting_baseline::compare(&baseline,&observation["data"])?}));
        }
        Ok(
            json!({"status":if result.is_empty(){"unobserved"}else{"recorded"},"observations":result}),
        )
    }
}
