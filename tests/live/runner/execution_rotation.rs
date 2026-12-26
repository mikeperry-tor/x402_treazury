//! Natural single-rotation dispatch. No forced promotion or paid replay.
use super::*;
use crate::events::ApplicationPoolObservation;
use crate::lifecycle::depletion_estimate;
use crate::manifest::{Phase, RotationRound};
use std::path::PathBuf;

pub(super) struct Controller {
    phase: Phase,
    round: RotationRound,
    round_index: usize,
    before: Value,
    pool: String,
    generation: u64,
    job: Option<String>,
    consumed: bool,
    state: PathBuf,
    treasury_id: String,
}
pub(super) async fn snapshot(state: &Path, treasury: &str) -> Result<Value> {
    let state = state.to_owned();
    let treasury = treasury.to_owned();
    let snapshot = tokio::task::spawn_blocking(move || {
        x402_treazury::rotation::store::qualification_state(
            &state,
            x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&treasury),
        )
    })
    .await??;
    Ok(serde_json::to_value(snapshot.lifecycle)?)
}
fn pool<'a>(state: &'a Value, id: &str) -> Result<&'a Value> {
    state["pools"]
        .as_array()
        .context("lifecycle pools missing")?
        .iter()
        .find(|p| p["id"] == id)
        .context("selected lifecycle pool missing")
}
pub(super) async fn tick(
    child: &mut Process,
    deadline: Instant,
    stop: &CancellationToken,
) -> Result<()> {
    check_observation(child, deadline, stop)?;
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(incomplete("rotation cancelled; accepted work remains durable")),
        _ = child.fault.cancelled() => anyhow::bail!("rotation application evidence failed"),
        _ = tokio::time::sleep_until(deadline) => Err(incomplete("rotation observation deadline reached")),
        _ = tokio::time::sleep(Duration::from_millis(500)) => Ok(()),
    }
}
fn untouched(registry: &Registry, m: &Manifest, round: &RotationRound) -> Result<bool> {
    let mut pending = 0;
    for id in round.depletion_cases.iter().chain(&round.service_cases) {
        if registry.execution_state(&m.run_id, id)? == "UNATTEMPTED" {
            pending += 1;
        }
    }
    ensure!(
        pending == 0 || pending == round.depletion_cases.len() + round.service_cases.len(),
        "partially dispatched rotation is observation-only; no automatic paid resumption"
    );
    Ok(pending != 0)
}

pub(super) async fn await_baseline(
    registry: &Registry,
    m: &Manifest,
    phase: &Phase,
    request: &str,
    child: &mut Process,
    deadline: Instant,
    stop: &CancellationToken,
) -> Result<ApplicationPoolObservation> {
    let mut progress = Instant::now() - Duration::from_secs(15);
    loop {
        if let Some(observation) = registry.pool_observation(&m.run_id, request)? {
            check_observation(child, deadline, stop)?;
            return Ok(observation);
        }
        if progress.elapsed() >= Duration::from_secs(15) {
            diagnostic!(
                "qualification phase {} awaiting fresh pool balance and unresolved authorization evidence; no depletion calls dispatched",
                phase.id
            );
            progress = Instant::now();
        }
        tick(child, deadline, stop).await?;
    }
}
fn estimate_baseline(
    observation: &ApplicationPoolObservation,
    pool: &str,
    phase: &Phase,
    round: &RotationRound,
    prior: Option<u64>,
) -> Result<(Value, u64)> {
    let selected = observation.state["pools"]
        .as_array()
        .context("observed pools missing")?
        .iter()
        .find(|p| p["id"] == pool)
        .context("observed pool missing")?;
    ensure!(
        selected["enabled"] == true && selected["inventory_ready"] == true,
        "rotation requires enabled ready reserve inventory"
    );
    let price = crate::manifest::usdc(&round.expected_price_usdc)?.to_string();
    let estimate = depletion_estimate(observation, &price, round.depletion_cases.len())?;
    diagnostic!(
        "qualification phase {}: estimated {} depletion calls including promotion trigger, {} atomic USDC at reviewed price; {} explicit calls available",
        phase.id,
        estimate["estimated_calls"],
        estimate["estimated_depletion_fees_atomic"],
        round.depletion_cases.len()
    );
    let generation = estimate["generation"]
        .as_u64()
        .context("rotation generation missing")?;
    ensure!(
        prior.is_none_or(|expected| expected == generation),
        "pool generation changed between rotation rounds"
    );
    Ok((estimate, generation))
}
impl Controller {
    pub(super) async fn start(
        registry: &mut Registry,
        m: &Manifest,
        (phase, round_index): (&Phase, usize),
        child: &mut Process,
        deadline: Instant,
        stop: &CancellationToken,
    ) -> Result<Option<Self>> {
        let rounds = match &phase.scenario {
            Scenario::Rotation { rounds, .. }
            | Scenario::RefillService { rounds, .. }
            | Scenario::Lifecycle { rounds, .. } => rounds,
            _ => return Ok(None),
        };
        let round = rounds
            .get(round_index)
            .context("rotation round missing")?
            .clone();
        if !untouched(registry, m, &round)? {
            return Ok(None);
        }
        // Service can settle during restart or refill. Refresh the previous
        // round before its report decides whether another round may start.
        if round_index > 0 {
            bootstrap::wait_evidence(
                registry,
                m,
                bootstrap::WaitScope::Round(&rounds[round_index - 1]),
                child,
                deadline,
                stop,
            )
            .await?;
        }
        let projection = registry.projection(m, round_index > 0)?;
        let readiness = projection
            .phases
            .get(&phase.id)
            .context("rotation phase missing")?;
        ensure!(
            !readiness
                .rounds
                .get(&round_index)
                .is_some_and(|r| r.started),
            "rotation already started; retain observations rather than create another baseline"
        );
        #[cfg(test)]
        if super::orchestration_tests::active() {
            super::orchestration_tests::start_round(round_index, deadline, child, stop)?;
            return Ok(Some(Self {
                phase: phase.clone(),
                treasury_id: m.treasury_id.clone(),
                round,
                round_index,
                before: json!({}),
                pool: "fixture".into(),
                generation: round_index as u64,
                job: None,
                consumed: false,
                state: PathBuf::new(),
            }));
        }
        let prior=round_index.checked_sub(1).map(|index|{
            let previous=readiness.rounds.get(&index).context("prior rotation missing")?;
            previous.generation.context("preceding rotation must have verified service and ready refill before next round")
        }).transpose()?;
        drop(projection);
        let state = config_state(&registry.pins(&m.run_id)?.resolved_config)?;
        let initial = snapshot(&state, &m.treasury_id).await?;
        let pool = initial["pools"]
            .as_array()
            .context("rotation pools missing")?
            .iter()
            .find(|p| p["name"] == round.pool)
            .context("rotation pool missing")?["id"]
            .as_str()
            .context("rotation pool ID missing")?
            .to_owned();
        check_observation(child, deadline, stop)?;
        let request = registry.request_pool_observation(&m.run_id, &pool, &round.pool, now()?)?;
        let observation =
            await_baseline(registry, m, phase, &request, child, deadline, stop).await?;
        let (estimate, generation) = estimate_baseline(&observation, &pool, phase, &round, prior)?;
        record_observation(registry,
            &m.run_id,
            "rotation_started",
            &json!({"phase":phase.id,"round":round_index,"request":request,"estimate":estimate}),
            child, deadline, stop,
        )?;
        Ok(Some(Self {
            phase: phase.clone(),
            treasury_id: m.treasury_id.clone(),
            round,
            round_index,
            before: observation.state.clone(),
            pool,
            generation,
            job: None,
            consumed: false,
            state,
        }))
    }
    pub(super) async fn restart_target(
        &self,
        child: &mut Process,
        deadline: Instant,
        stop: &CancellationToken,
    ) -> Result<(&Path, &str, String)> {
        ensure!(
            self.consumed,
            "restart requires observed reserve consumption"
        );
        loop {
            let state = snapshot(&self.state, &self.treasury_id).await?;
            if let Some(job) = crate::lifecycle::consumed_reserve(
                &self.before,
                &state,
                &self.pool,
            )? {
                check_observation(child, deadline, stop)?;
                return Ok((&self.state, &self.pool, job));
            }
            tick(child, deadline, stop).await?;
        }
    }
    fn payer_changed(&self, after: &Value) -> Result<bool> {
        let active = |value: &Value| -> Result<Option<Value>> {
            Ok(pool(value, &self.pool)?["addresses"]
                .as_array()
                .context("wallet inventory missing")?
                .iter()
                .find(|wallet| wallet["role"] == "ACTIVE")
                .map(|wallet| wallet["id"].clone()))
        };
        Ok(active(after)? != active(&self.before)?)
    }
    pub(super) fn before_case(&self, id: &str) -> Result<()> {
        if self.round.service_cases.iter().any(|c| c == id) {
            if !self.consumed {
                return Err(incomplete(
                    "reviewed depletion calls exhausted without promotion; no unplanned calls or service dispatch",
                ));
            }
        } else {
            ensure!(
                self.round.depletion_cases.iter().any(|c| c == id) && !self.consumed,
                "depletion cannot continue after its promotion boundary"
            );
        }
        Ok(())
    }
    pub(super) async fn after_case(
        &mut self,
        registry: &mut Registry,
        m: &Manifest,
        case: &str,
        child: &mut Process,
        deadline: Instant,
        stop: &CancellationToken,
    ) -> Result<()> {
        if registry.execution_state(&m.run_id, case)? != "COMPLETED" {
            return Err(incomplete(
                "uncertain depletion/service call stops further rotation dispatch; observe only",
            ));
        }
        #[cfg(test)]
        if super::orchestration_tests::active() {
            super::orchestration_tests::after_case(self.round_index, case, deadline)?;
            self.consumed = true;
            return Ok(());
        }
        let after = snapshot(&self.state, &self.treasury_id).await?;
        check_observation(child, deadline, stop)?;
        let changed = self.payer_changed(&after)?;
        if self.consumed {
            let observed = crate::lifecycle::consumed_reserve(
                &self.before,
                &after,
                &self.pool,
            )?;
            if let Some(job) = &self.job {
                ensure!(
                    observed.as_ref() == Some(job),
                    "unexpected additional reserve consumption during service"
                );
            }
            self.job = observed;
        } else if changed {
            let job = crate::lifecycle::consumed_reserve(
                &self.before,
                &after,
                &self.pool,
            )?;
            registry.stop_depletion(
                &m.run_id,
                &self.phase.id,
                self.round_index,
                &self.before,
                &after,
                now()?,
            )?;
            self.job = job;
            self.consumed = true;
        } else {
            // Resolve each depletion payment before requesting another challenge.
            // After promotion, service must proceed immediately rather than wait
            // for either the triggering receipt or the new funding job.
            bootstrap::wait_evidence(
                registry,
                m,
                bootstrap::WaitScope::Round(&self.round),
                child,
                deadline,
                stop,
            )
            .await?;
        }
        Ok(())
    }
    pub(super) async fn finish(
        &self,
        registry: &Registry,
        m: &Manifest,
        child: &mut Process,
        deadline: Instant,
        stop: &CancellationToken,
    ) -> Result<()> {
        if !self.consumed {
            return Err(incomplete(
                "rotation did not occur within reviewed depletion calls",
            ));
        }
        #[cfg(test)]
        if super::orchestration_tests::active() {
            return super::orchestration_tests::finish_round(self.round_index, child, deadline);
        }
        let mut progress = Instant::now() - Duration::from_secs(15);
        loop {
            let state = snapshot(&self.state, &self.treasury_id).await?;
            let Some(job) = crate::lifecycle::consumed_reserve(
                &self.before,
                &state,
                &self.pool,
            )?
            else {
                tick(child, deadline, stop).await?;
                continue;
            };
            let expected_generation = self.generation;
            if crate::rotation_report::refill_ready(&state, &self.pool, &job, expected_generation)?
            {
                record_observation(registry,
                    &m.run_id,
                    "rotation_refill_ready",
                    &json!({"phase":self.phase.id,"round":self.round_index,"job":job,"state":state}),
                    child, deadline, stop,
                )?;
                return Ok(());
            }
            if progress.elapsed() >= Duration::from_secs(15) {
                diagnostic!(
                    "qualification phase {} awaiting confirmed replacement credit; post-promotion service calls have completed; funding insufficiency/failures remain in application warnings",
                    self.phase.id
                );
                progress = Instant::now();
            }
            tick(child, deadline, stop).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dispatch_switches_from_depletion_to_separate_service_without_extra_calls() {
        let phase = crate::tests::manifest().phases.remove(0);
        let mut controller = Controller {
            treasury_id: crate::tests::manifest().treasury_id,
            phase,
            round: RotationRound {
                pool: "pool".into(),
                expected_price_usdc: "0.01".into(),
                depletion_cases: vec!["deplete".into()],
                service_cases: vec!["service".into()],
            },
            round_index: 0,
            before: json!({"schema_version":2,"pools":[{"id":"p","addresses":[{"id":"ready","role":"READY"}]}]}),
            pool: "p".into(),
            generation: 0,
            job: None,
            consumed: false,
            state: PathBuf::new(),
        };
        // Initial funded inventory need not have an ACTIVE predecessor.
        assert!(!controller.payer_changed(&controller.before).unwrap());
        let mut promoted = controller.before.clone();
        promoted["pools"][0]["addresses"][0]["role"] = json!("ACTIVE");
        assert!(controller.payer_changed(&promoted).unwrap());
        controller.before = promoted.clone();
        assert!(!controller.payer_changed(&promoted).unwrap());
        controller.before_case("deplete").unwrap();
        assert!(controller.before_case("service").is_err());
        assert!(controller.before_case("unreviewed").is_err());
        controller.consumed = true;
        controller.before_case("service").unwrap(); // vacancy alone ends depletion
        assert!(controller.job.is_none());
        controller.job = Some("replacement".into());
        controller.before_case("service").unwrap();
        assert!(controller.before_case("deplete").is_err());
    }
}
