use super::*;
use std::collections::BTreeSet;
pub(crate) enum Reservation {
    Reserved,
    Refused(String),
}
#[cfg(test)]
#[derive(Clone, Copy)]
pub enum Outcome {
    ResponseSaved,
    TransportUncertain,
}
impl Registry {
    pub fn dependencies_ready(&self, run: &str, phase: &str) -> Result<bool> {
        let tx = self.db.unchecked_transaction()?;
        let m = self.manifest(run)?;
        let phase = m
            .phases
            .iter()
            .find(|p| p.id == phase)
            .context("unknown phase")?;
        let projection = self.projection(&m, !phase.depends_on.is_empty())?;
        let ready = projection.dependencies(&phase.depends_on);
        tx.commit()?;
        Ok(ready)
    }

    // Kept private to the supervisor modules; no CLI exposes synthetic reservations.
    #[cfg(test)]
    pub fn reserve_batch(
        &mut self,
        run: &str,
        batch: &str,
        ids: &[String],
        now: i64,
    ) -> Result<()> {
        match self.reserve_at(run, batch, ids, || Ok(Some(now)))? {
            Reservation::Reserved => Ok(()),
            Reservation::Refused(reason) => anyhow::bail!(reason),
        }
    }
    pub(crate) fn reserve_at(
        &mut self,
        run: &str,
        batch: &str,
        ids: &[String],
        clock: impl FnOnce() -> Result<Option<i64>>,
    ) -> Result<Reservation> {
        ensure!(
            identifier(batch) && !ids.is_empty(),
            "invalid/empty reservation batch"
        );
        // Registry proof readers must see the same snapshot as the reservation.
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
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
        let projection = self.projection(&m, !p.depends_on.is_empty())?;
        if !projection.dependencies(&p.depends_on) {
            return Ok(Reservation::Refused(
                "prerequisite cases lack completion, scenario or settlement evidence".into(),
            ));
        }
        let authority: String = tx.query_row(
            "SELECT id FROM authorizations ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        if authority != m.registry_authorization {
            return Ok(Reservation::Refused(
                "run authority has changed; no new dispatch allowed".into(),
            ));
        }
        // Waiting for another writer or validating a response can cross a window boundary.
        let Some(now) = clock()? else {
            return Ok(Reservation::Refused(
                "phase closed before reservation".into(),
            ));
        };
        let mut sum = 0i64;
        let mut unique = BTreeSet::new();
        for id in ids {
            ensure!(unique.insert(id), "duplicate case in reservation batch");
            let (cost,start,end,state):(i64,i64,i64,String)=tx.query_row("SELECT reservation,window_start,window_end,execution FROM cases WHERE run=?1 AND id=?2",params![run,id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            if state != "UNATTEMPTED" {
                return Ok(Reservation::Refused(format!(
                    "case {id} already reserved: observe only, never replay"
                )));
            }
            if !(now >= start && now < end) {
                return Ok(Reservation::Refused(format!(
                    "case {id} outside absolute execution window"
                )));
            }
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
        Ok(Reservation::Reserved)
    }
    pub fn dispatching(&mut self, run: &str, id: &str) -> Result<()> {
        ensure!(self.db.execute("UPDATE cases SET execution='DISPATCHING' WHERE run=?1 AND id=?2 AND execution='RESERVED'",params![run,id])?==1,"case must be durably reserved before dispatch");
        Ok(())
    }
    #[cfg(test)]
    pub fn finish(
        &mut self,
        run: &str,
        id: &str,
        outcome: Outcome,
        body: Option<&[u8]>,
    ) -> Result<()> {
        ensure!(
            matches!(outcome, Outcome::ResponseSaved) == body.is_some(),
            "result evidence does not match outcome"
        );
        self.record_result(run, id, body, None, false)
    }

    pub(crate) fn record_result(
        &mut self,
        run: &str,
        id: &str,
        body: Option<&[u8]>,
        passed: Option<bool>,
        unsigned: bool,
    ) -> Result<()> {
        let m = self.manifest(run)?;
        ensure!(
            m.cases.iter().any(|c| c.id == id && c.unsigned == unsigned),
            "case payment mode mismatch"
        );
        let (execution, semantic) = match (body, passed) {
            (None, _) => ("TRANSPORT_UNCERTAIN", "UNOBSERVED"),
            (Some(_), Some(true)) => ("COMPLETED", "PASSED"),
            (Some(_), Some(false)) => ("COMPLETED", "FAILED"),
            (Some(_), None) => ("RESPONSE_SAVED", "UNOBSERVED"),
        };
        let settlement = if unsigned { "NOT_SIGNED" } else { "PENDING" };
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
        // Publish durable bytes first. One transition records their hash and
        // semantic outcome without implying anything about a managed debit.
        ensure!(self.db.execute("UPDATE cases SET execution=?3,result_hash=?4,semantic=?5,settlement=?6 WHERE run=?1 AND id=?2 AND execution='DISPATCHING'",
            params![run,id,execution,body.map(files::hash),semantic,settlement])? == 1,
            "only dispatched cases can finish; result is immutable");
        Ok(())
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
        Ok(parse_json(&bytes)?)
    }
    #[cfg(test)]
    pub fn finish_unsigned(
        &mut self,
        run: &str,
        id: &str,
        body: &[u8],
        passed: bool,
    ) -> Result<()> {
        self.record_result(run, id, Some(body), Some(passed), true)
    }
    #[cfg(test)]
    pub fn finish_managed(
        &mut self,
        run: &str,
        id: &str,
        body: Option<&[u8]>,
        passed: bool,
    ) -> Result<()> {
        self.record_result(run, id, body, Some(passed), false)
    }
}
