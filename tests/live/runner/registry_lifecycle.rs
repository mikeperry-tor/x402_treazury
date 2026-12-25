//! Durable stop boundaries. A skipped call is neither a payment nor a refunded reservation.
use super::*;
use crate::manifest::{Phase, RotationRound, Scenario};
use std::collections::BTreeSet;

const SKIPPED: &str = "SKIPPED_TARGET_REACHED";
fn round(phase: &Phase, index: usize) -> Result<&RotationRound> {
    let rounds = match &phase.scenario {
        Scenario::Rotation { rounds, .. }
        | Scenario::RefillService { rounds, .. }
        | Scenario::Lifecycle { rounds, .. } => rounds,
        _ => anyhow::bail!("promotion boundary requires a rotation scenario"),
    };
    rounds.get(index).context("unknown rotation round")
}
fn binding(
    m: &Manifest,
    phase: &Phase,
    index: usize,
    before: &Value,
    after: &Value,
) -> Result<Option<String>> {
    let round = round(phase, index)?;
    ensure!(
        before["treasury_id"] == m.treasury_id,
        "promotion treasury differs from manifest"
    );
    let mut pools = before["pools"]
        .as_array()
        .context("promotion pools missing")?
        .iter()
        .filter(|p| p["name"] == round.pool);
    let pool = pools.next().context("selected rotation pool missing")?;
    ensure!(pools.next().is_none(), "ambiguous rotation pool name");
    x402_treazury::qualification::lifecycle::consumed_reserve(
        before,
        after,
        pool["id"].as_str().context("rotation pool ID missing")?,
    )
}
impl Registry {
    /// Called by the supervisor after observing a promotion. No CLI can manufacture skips.
    pub fn stop_depletion(
        &mut self,
        run: &str,
        phase_id: &str,
        index: usize,
        before: &Value,
        after: &Value,
        now: i64,
    ) -> Result<Vec<String>> {
        ensure!(now >= 0, "invalid promotion timestamp");
        self.validated_skips(run)?;
        let m = self.manifest(run)?;
        let phase = m
            .phases
            .iter()
            .find(|p| p.id == phase_id)
            .context("unknown rotation phase")?;
        let round = round(phase, index)?;
        let job = binding(&m, phase, index, before, after)?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let exists = events::unique(
            &tx,
            run,
            "rotation_promotion",
            |p: &events::RotationPromotion| p.phase == phase_id && p.round == index,
        )?
        .is_some();
        ensure!(!exists, "rotation boundary already recorded; observe only");
        let mut skipped = Vec::new();
        let mut attempted = 0;
        for id in &round.depletion_cases {
            let state: String = tx.query_row(
                "SELECT execution FROM cases WHERE run=?1 AND id=?2",
                params![run, id],
                |r| r.get(0),
            )?;
            if state == "UNATTEMPTED" {
                skipped.push(id.clone());
            } else {
                ensure!(
                    skipped.is_empty()
                        && matches!(state.as_str(), "COMPLETED" | "TRANSPORT_UNCERTAIN"),
                    "rotation boundary requires a finished depletion prefix without in-flight calls"
                );
                attempted += 1;
            }
        }
        ensure!(
            attempted > 0,
            "rotation boundary requires an attempted depletion call"
        );
        for id in &round.service_cases {
            let state: String = tx.query_row(
                "SELECT execution FROM cases WHERE run=?1 AND id=?2",
                params![run, id],
                |r| r.get(0),
            )?;
            ensure!(
                state == "UNATTEMPTED",
                "service dispatched before durable promotion boundary"
            );
        }
        for id in &skipped {
            ensure!(tx.execute("UPDATE cases SET execution='SKIPPED_TARGET_REACHED',semantic='NOT_EXECUTED',settlement='NOT_SIGNED' WHERE run=?1 AND id=?2 AND execution='UNATTEMPTED' AND result_hash IS NULL",params![run,id])? == 1,
                "only untouched depletion cases can be skipped");
        }
        let detail = bounded_json(
            &json!({"phase":phase_id,"round":index,"before":before,"after":after,"replacement_job":job,"skipped":skipped}),
        )?;
        tx.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES(?1,'rotation_promotion',?2,?3)",
            params![run, detail, now],
        )?;
        validate(&tx, &m, run, false)?;
        tx.commit()?;
        diagnostic!(
            "qualification phase {phase_id} round {index}: promotion recorded; {} unused depletion calls skipped, attempted reservations retained",
            skipped.len()
        );
        Ok(skipped)
    }
    /// Recompute skipped-case legitimacy from the immutable manifest and retained snapshots.
    pub fn validated_skips(&self, run: &str) -> Result<BTreeSet<String>> {
        let m = self.observed_manifest(run)?;
        validate(&self.db, &m, run, false)
    }
    pub(super) fn check_report_skips(&self, run: &str) -> Result<()> {
        validate(&self.db, &self.observed_manifest(run)?, run, true)?;
        Ok(())
    }
}
fn validate(db: &Connection, m: &Manifest, run: &str, historical: bool) -> Result<BTreeSet<String>> {
    let mut query = db.prepare(&format!("SELECT {} FROM events WHERE run=?1 AND kind='rotation_promotion' ORDER BY seq LIMIT 10001", document_column("detail")))?;
    let rows = query
        .query_map([run], |r| row_document(r, 0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        rows.len() <= 10000,
        "rotation evidence exceeds 10000-boundary run limit"
    );
    let mut boundaries = BTreeSet::new();
    let mut skipped = BTreeSet::new();
    let mut jobs = BTreeSet::new();
    let mut consumed = BTreeSet::new();
    let mut generations = std::collections::BTreeMap::new();
    for raw in rows {
        let event: events::RotationPromotion = events::object(&raw)?;
        let phase_id = event.phase.as_str();
        let index = event.round;
        ensure!(
            boundaries.insert((phase_id.to_owned(), index)),
            "duplicate rotation boundary"
        );
        let phase = m
            .phases
            .iter()
            .find(|p| p.id == phase_id)
            .context("promotion phase not reviewed")?;
        ensure!(
            index == 0 || boundaries.contains(&(phase_id.to_owned(), index - 1)),
            "rotation boundaries out of order"
        );
        let round = round(phase, index)?;
        let job = binding(m, phase, index, &event.before, &event.after)?;
        let pool = event.before["pools"]
            .as_array()
            .context("promotion pools missing")?
            .iter()
            .find(|p| p["name"] == round.pool)
            .context("rotation pool missing")?;
        let generation = pool["generation"]
            .as_u64()
            .context("rotation generation missing")?;
        if let Some((id, expected)) = generations.get(&round.pool) {
            ensure!(
                id == &pool["id"] && *expected == generation,
                "rotation boundaries reused or skipped a generation"
            );
        }
        generations.insert(round.pool.clone(), (pool["id"].clone(), generation));
        if let Some(job) = &job {
            ensure!(
                jobs.insert(job.clone()),
                "replacement job reused across rotation boundaries"
            );
        }
        let after_pool = event.after["pools"]
            .as_array()
            .context("consumption pools missing")?
            .iter()
            .find(|p| p["id"] == pool["id"])
            .context("consumption pool missing")?;
        let payer = after_pool["addresses"]
            .as_array()
            .context("consumption inventory missing")?
            .iter()
            .find(|w| w["role"] == "ACTIVE")
            .context("consumed payer missing")?["id"]
            .as_str()
            .context("consumed identity missing")?;
        ensure!(
            consumed.insert((round.pool.clone(), payer.to_owned())),
            "reserve consumption reused across boundaries"
        );
        ensure!(
            event.replacement_job == job,
            "promotion replacement evidence changed"
        );
        let ids = event.skipped;
        ensure!(
            ids.len() < round.depletion_cases.len() && round.depletion_cases.ends_with(&ids),
            "skipped calls must be the unused suffix after at least one depletion call"
        );
        for id in &round.depletion_cases[..round.depletion_cases.len() - ids.len()] {
            let state: String = db.query_row(
                "SELECT execution FROM cases WHERE run=?1 AND id=?2",
                params![run, id],
                |r| r.get(0),
            )?;
            ensure!(
                matches!(state.as_str(), "COMPLETED" | "TRANSPORT_UNCERTAIN"),
                "promotion evidence lacks finished depletion prefix"
            );
        }
        for id in ids {
            ensure!(skipped.insert(id), "case skipped by multiple boundaries");
        }
    }
    validate_skips(db,run,&skipped,historical)?;
    Ok(skipped)
}
fn validate_skips(db:&Connection,run:&str,skipped:&BTreeSet<String>,historical:bool)->Result<()>{
    let mut accepted_cases = std::collections::BTreeSet::new();
    if historical && !skipped.is_empty() {
        // Historical charges can predate complete admission records.
        #[derive(Deserialize)]
        struct Attribution { case: String }
        for kind in ["application_claim", "application_payment", "mcp_dispatch_intent"] {
            events::visit(db, run, kind, |_, _, row: Attribution| {
                ensure!(identifier(&row.case), "invalid historical case identifier");
                accepted_cases.insert(row.case);
                Ok(())
            })?;
        }
    } else if !skipped.is_empty() {
        events::visit(
            db,
            run,
            "application_claim",
            |_, _, c: events::ApplicationClaim| {
                accepted_cases.insert(c.case);
                Ok(())
            },
        )?;
        events::visit(
            db,
            run,
            "application_payment",
            |_, _, p: events::ApplicationPayment| {
                accepted_cases.insert(p.case);
                Ok(())
            },
        )?;
        events::visit(
            db,
            run,
            "mcp_dispatch_intent",
            |_, _, m: events::McpDispatchIntent| {
                accepted_cases.insert(m.case);
                Ok(())
            },
        )?;
    }
    ensure!(accepted_cases.is_disjoint(skipped), "skipped case was accepted or dispatched");
    let mut found = 0;
    let mut cases =
        db.prepare("SELECT id,execution,semantic,settlement,result_hash FROM cases WHERE run=?1")?;
    for row in cases.query_map([run], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    })? {
        let (id, state, semantic, settlement, result) = row?;
        ensure!(
            (state == SKIPPED) == skipped.contains(&id),
            "skipped case lacks matching promotion evidence"
        );
        if state == SKIPPED {
            ensure!(
                semantic == "NOT_EXECUTED" && settlement == "NOT_SIGNED" && result.is_none(),
                "skipped case has execution evidence"
            );
            found += 1;
            let reserved: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM batches, json_each(batches.members) member WHERE batches.run=?1 AND member.value=?2)",params![run,id],|r|r.get(0))?;
            ensure!(
                !reserved,
                "skipped case was reserved"
            );
        }
    }
    ensure!(found == skipped.len(), "missing skipped case");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rotation_promotion_rejects_positional_and_unknown_field_rows() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let store = x402_treazury::rotation::store::Store::create(
            &state,
            &dir.path().join("key"),
            1,
            b"rotation promotion fixture",
        )
        .unwrap();
        let mut m = crate::tests::manifest();
        m.treasury_id = store.id().to_owned();
        drop(store);
        m.start.pools.clear();
        m.phases[0].pools.clear();
        m.phases[0].scenario = crate::manifest::Scenario::Unsigned {};
        m.cases[0].unsigned = true;
        m.cases[0].reserve_usdc = "0".into();
        m.limits.new_funding_jobs = 0;
        m.limits.total_test_budget_usdc = "0".into();
        let auth = crate::registry::Authorization {
            version: 1,
            id: m.registry_authorization.clone(),
            treasury_id: m.treasury_id.clone(),
            cumulative_test_budget_usdc: "0".into(),
            cumulative_new_jobs: 0,
        };
        let now = x402_treazury::rotation::base::now().unwrap() as i64;
        m.windows[0].not_after = now as u64 + 120;
        let mut registry = crate::registry::Registry::authorize(&state, &auth, now).unwrap();
        let resolved = json!({
            "servers": {"main": {"listen": "127.0.0.1:8765", "provider_management_local": false, "provider_management_remote": false, "raw_url_calls": false}},
            "sources": {},
            "resolved_wallets": {"test": {"mode": "static"}},
            "wallet_bindings": {"main": {"api": {"wallet": "test"}}},
            "treasury": {"id": m.treasury_id, "state_dir": "state"},
            "network": {"mode": "direct"}
        });
        let pins = crate::registry::Pins {
            binary_sha256: "b".repeat(64),
            cargo_lock_sha256: "c".repeat(64),
            source_revision: "rev".into(),
            source_dirty: false,
            resolved_config: resolved,
            qualification: "configuration_only".into(),
            catalogs: None,
        };
        let plan = crate::planner::build(&m, &pins.resolved_config).unwrap();
        registry.prepare(&plan, &pins, now).unwrap();
        for (detail, expect_parse_error) in [
            (json!(["smoke", 0, {}, {}, null, []]), false),
            (
                json!({
                    "phase": "smoke",
                    "round": 0,
                    "before": {},
                    "after": {},
                    "replacement_job": null,
                    "skipped": [],
                    "unexpected": true
                }),
                true,
            ),
        ] {
            let db = &registry.db;
            db.execute("DELETE FROM events WHERE kind='rotation_promotion'", [])
                .unwrap();
            db.execute(
                "INSERT INTO events(run,kind,detail,at) VALUES(?1,'rotation_promotion',?2,?3)",
                params![m.run_id, detail.to_string(), now],
            )
            .unwrap();
            let err = validate(db, &m, &m.run_id, false).unwrap_err();
            if expect_parse_error {
                assert!(
                    err.downcast_ref::<x402_treazury::config_io::ParseError>()
                        .is_some(),
                    "expected strict record parse error, got: {err:#}"
                );
            } else {
                assert!(
                    err.to_string().contains("expected a qualification event object"),
                    "expected named-record object rejection, got: {err:#}"
                );
            }
        }
    }
}
