//! Reconcile immutable registry lineage with the exclusive treasury owner's view.
use super::*;
use crate::qualification::state::{PaymentAttempt, PaymentResolution, QualificationState};
use crate::rotation::store::{PoolStatus, Status, funding::FundingJob};
use std::collections::BTreeMap;

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    value[key]
        .as_array()
        .with_context(|| format!("qualification state missing {key}"))
}
fn name<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("qualification state missing {key}"))
}
fn index<'a>(rows: &'a [Value], key: &str) -> Result<BTreeMap<&'a str, &'a Value>> {
    let mut map = BTreeMap::new();
    for row in rows {
        ensure!(
            map.insert(name(row, key)?, row).is_none(),
            "duplicate qualification state identity"
        );
    }
    Ok(map)
}
fn index_by<'a, T>(
    rows: &'a [T],
    key: impl Fn(&'a T) -> &'a str,
) -> Result<BTreeMap<&'a str, &'a T>> {
    let mut map = BTreeMap::new();
    for row in rows {
        ensure!(
            map.insert(key(row), row).is_none(),
            "duplicate qualification state identity"
        );
    }
    Ok(map)
}
pub(super) fn validate(guard: &RegistryPermits, current: &QualificationState) -> Result<()> {
    let status = &current.treasury_status;
    let mut db = guard.session.database()?;
    let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (manifest, pins) = guard.authority(&tx, &status.treasury_id)?;
    let (run_limits, _) = guard.limits(&tx, &manifest)?;
    let existing_funds_only = manifest["start"]["mode"] == "funded_pools" && run_limits.jobs == 0;
    let baseline = verified_baseline(&tx, status)?;
    let profiles = pins["resolved_config"]["resolved_wallets"]
        .as_object()
        .context("pinned wallet profiles missing")?;
    let pools = index_by(&status.pools, |pool| pool.id.as_str())?;
    let old_wallets = validate_pool_continuity(&pools, &baseline)?;
    let jobs = index_by(&status.funding_jobs, |job| job.id.as_str())?;
    validate_job_continuity(&jobs, &baseline)?;
    validate_allocations(&tx, &pools, profiles, &old_wallets, &jobs)?;
    validate_incomplete_jobs(&tx, guard, &manifest, &jobs, current, existing_funds_only)?;
    validate_pending_sources(&tx, &guard.session.binding.run, current)?;
    validate_source(&tx, &baseline, current)?;
    validate_payments(&tx, &guard.session.binding.run, &baseline, current)?;
    validate_start_readiness(
        &tx,
        &guard.session.binding.run,
        &manifest,
        &pools,
        &jobs,
        existing_funds_only,
    )?;
    let bootstrap = bootstrap_claims(profiles, &pools)?;
    if !bootstrap.is_empty() {
        guard.reserve_batch(&mut tx, &status.treasury_id, &manifest, &pins, &bootstrap)?;
    }
    tx.commit()?;
    Ok(())
}

fn verified_baseline(db: &Connection, status: &Status) -> Result<Value> {
    let (raw, hash): (String, String) = db.query_row(
        &format!(
            "SELECT {},baseline_hash FROM identity WHERE singleton=1",
            crate::qualification::document_column("baseline")
        ),
        [],
        |r| Ok((crate::qualification::row_document(r, 0)?, r.get(1)?)),
    )?;
    ensure!(
        alloy_primitives::hex::encode(Sha256::digest(raw.as_bytes())) == hash,
        "qualification baseline hash mismatch"
    );
    let baseline = qualification::bounded(raw)?;
    ensure!(
        baseline["treasury_status"]["snapshot_revision"]
            .as_i64()
            .is_some_and(|old| status.snapshot_revision >= old),
        "treasury snapshot regressed below registry baseline"
    );
    ensure!(
        baseline["treasury_status"]["treasury_id"].as_str() == Some(status.treasury_id.as_str()),
        "qualification baseline treasury mismatch"
    );
    Ok(baseline)
}
fn validate_pool_continuity<'a>(
    pools: &BTreeMap<&str, &PoolStatus>,
    baseline: &'a Value,
) -> Result<BTreeMap<&'a str, &'a Value>> {
    let old_pools = index(array(&baseline["treasury_status"], "pools")?, "id")?;
    let mut old_wallets = BTreeMap::new();
    for (id, old) in &old_pools {
        let pool = pools.get(id).context("baseline pool disappeared")?;
        ensure!(
            old["name"].as_str() == Some(pool.name.as_str()),
            "baseline pool identity changed"
        );
        let wallets = index_by(&pool.addresses, |wallet| wallet.id.as_str())?;
        for wallet in array(old, "addresses")? {
            let id = name(wallet, "id")?;
            let now = wallets.get(id).context("baseline wallet disappeared")?;
            ensure!(
                wallet["address"].as_str() == Some(now.address.as_str()),
                "baseline wallet address changed"
            );
            old_wallets.insert(id, wallet);
        }
    }
    Ok(old_wallets)
}
fn validate_job_continuity(jobs: &BTreeMap<&str, &FundingJob>, baseline: &Value) -> Result<()> {
    let old_jobs = index(array(&baseline["treasury_status"], "funding_jobs")?, "id")?;
    for (id, old) in &old_jobs {
        let job = jobs.get(id).context("baseline funding job disappeared")?;
        for (field, actual) in [
            ("wallet_id", job.wallet_id.as_str()),
            ("recipient", job.recipient.as_str()),
            ("pool_id", job.pool_id.as_str()),
            ("pool_name", job.pool_name.as_str()),
        ] {
            ensure!(
                old[field].as_str() == Some(actual),
                "baseline job binding changed: {field}"
            );
        }
    }
    Ok(())
}
fn validate_allocations(
    db: &Connection,
    pools: &BTreeMap<&str, &PoolStatus>,
    profiles: &serde_json::Map<String, Value>,
    old_wallets: &BTreeMap<&str, &Value>,
    jobs: &BTreeMap<&str, &FundingJob>,
) -> Result<()> {
    for pool in pools.values() {
        let pool_name = pool.name.as_str();
        ensure!(
            profiles
                .get(pool_name)
                .is_some_and(|p| p["mode"] == "zcash_rotation"),
            "managed configuration would omit or disable existing pool {pool_name}"
        );
        for wallet in &pool.addresses {
            if old_wallets.contains_key(wallet.id.as_str()) {
                continue;
            }
            let job = jobs
                .values()
                .find(|j| j.wallet_id == wallet.id)
                .context("wallet has no funding job")?;
            ensure!(
                job.recipient == wallet.address && job.pool_id == pool.id,
                "wallet/job binding differs"
            );
            let known: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM funding_permits WHERE job=?1 AND pool=?2)",
                params![job.id, pool_name],
                |r| r.get(0),
            )?;
            ensure!(
                known,
                "unexplained wallet allocation outside registry baseline"
            );
        }
    }
    Ok(())
}
fn validate_incomplete_jobs(
    db: &Connection,
    guard: &RegistryPermits,
    manifest: &Value,
    jobs: &BTreeMap<&str, &FundingJob>,
    current: &QualificationState,
    existing_funds_only: bool,
) -> Result<()> {
    // A fresh run cannot adopt another run's funding authority. A known, wholly
    // unprepared refill can remain paused in a zero-funding run, or outside the
    // selected pool scope. Its permit stays owned and charged to the old run.
    for (id, job) in jobs {
        if job.complete {
            continue;
        }
        let owned: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_permits WHERE run=?1 AND job=?2 AND pool=?3)",
            params![guard.session.binding.run, id, job.pool_name],
            |r| r.get(0),
        )?;
        let outside_scope = !array(&manifest["start"], "pools")?
            .iter()
            .any(|pool| pool.as_str() == Some(job.pool_name.as_str()));
        let retained = !owned
            && (existing_funds_only || outside_scope)
            && retained_unprepared_job(db, job, current)?;
        ensure!(
            owned || retained,
            "incomplete funding job requires its original run or explicit reconciliation before a fresh run"
        );
    }
    Ok(())
}
fn validate_pending_sources(
    db: &Connection,
    run: &str,
    current: &QualificationState,
) -> Result<()> {
    for operation in &current.pending_source_operations {
        let owned: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_source_attempts s JOIN funding_permits p ON p.job=s.job WHERE p.run=?1 AND s.operation=?2 AND s.released=0)",
            params![run, operation],
            |r| r.get(0),
        )?;
        ensure!(
            owned,
            "pending source operation requires its original run before fresh qualification"
        );
    }
    Ok(())
}
fn validate_start_readiness(
    db: &Connection,
    run: &str,
    manifest: &Value,
    pools: &BTreeMap<&str, &PoolStatus>,
    jobs: &BTreeMap<&str, &FundingJob>,
    existing_funds_only: bool,
) -> Result<()> {
    let treasury_only = manifest["start"]["mode"] == "treasury_only";
    let resumed = treasury_only
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_permits WHERE run=?1)
                 OR EXISTS(SELECT 1 FROM events WHERE run=?1 AND kind='application_claim')",
            [run],
            |r| r.get::<_, bool>(0),
        )?;
    for selected in array(&manifest["start"], "pools")? {
        let selected_name = selected
            .as_str()
            .context("qualification selected pool missing")?;
        let pool = pools.values().find(|p| p.name == selected_name);
        if treasury_only {
            ensure!(
                resumed || pool.is_none(),
                "treasury-only start already has selected allocations"
            );
        } else {
            let pool = pool.context("selected funded pool missing; bootstrap must be explicit")?;
            ensure!(
                pool.serving_ready
                    && (existing_funds_only
                        || pool.inventory_ready
                        || pending_refills(pool, jobs)?),
                "selected pool lacks required funded capacity"
            );
            ensure!(
                pool.addresses
                    .iter()
                    .any(|w| matches!(w.role.as_str(), "ACTIVE" | "RETAINED" | "READY")),
                "funded start needs an eligible payer; repair must be explicit"
            );
        }
    }
    Ok(())
}

// For a selected pool with funding authority, validate_incomplete_jobs
// already requires this run's permit for each incomplete job.
fn pending_refills(pool: &PoolStatus, jobs: &BTreeMap<&str, &FundingJob>) -> Result<bool> {
    if !pool.enabled || pool.inventory_ready {
        return Ok(false);
    }
    let mut pending = false;
    for claim in &pool.reserve_claims {
        if !claim.enabled || claim.destination_ready {
            continue;
        }
        let Some(wallet_id) = claim.wallet_id.as_deref() else {
            return Ok(false);
        };
        let Some(wallet) = pool
            .addresses
            .iter()
            .find(|w| w.id == wallet_id && w.role == "ALLOCATED")
        else {
            return Ok(false);
        };
        let Some(job) = jobs.values().find(|j| {
            j.pool_id == pool.id
                && j.pool_name == pool.name
                && j.wallet_id == wallet_id
                && j.recipient == wallet.address
        }) else {
            return Ok(false);
        };
        if !qualification::lifecycle::job_status(job)?.is_pending() {
            return Ok(false);
        }
        pending = true;
    }
    Ok(pending)
}

fn bootstrap_claims<'a>(
    profiles: &'a serde_json::Map<String, Value>,
    pools: &BTreeMap<&str, &PoolStatus>,
) -> Result<Vec<(&'a str, i64)>> {
    let mut bootstrap = Vec::new();
    for (pool_name, profile) in profiles {
        if profile["mode"] == "zcash_rotation"
            && !pools.values().any(|pool| pool.name == *pool_name)
        {
            // Sequence-bound qualification permits remain independent of ordinary
            // capital policy. Reserve every configured initial inventory claim.
            ensure!(
                profile["reserves"]["small"].is_object(),
                "pinned small reserve missing"
            );
            bootstrap.push((pool_name.as_str(), 0));
            if profile["reserves"]["large"].is_object() {
                bootstrap.push((pool_name.as_str(), 1));
            }
        }
    }
    Ok(bootstrap)
}

fn retained_unprepared_job(
    db: &Connection,
    job: &FundingJob,
    current: &QualificationState,
) -> Result<bool> {
    let Ok(status) = qualification::lifecycle::job_status(job) else {
        return Ok(false);
    };
    if !status.is_pre_preparation() {
        return Ok(false);
    }
    let known: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM funding_permits p JOIN runs r ON r.id=p.run WHERE p.job=?1 AND p.pool=?2)",
        params![job.id, job.pool_name],
        |r| r.get(0),
    )?;
    let unprepared = !current.source_preparations.iter().any(|source| {
        source.job_id.as_deref() == Some(job.id.as_str())
            && !current
                .unprepared_archives
                .iter()
                .any(|archived| archived == &source.operation_id)
    });
    let bound = current.treasury_status.pools.iter().any(|pool| {
        pool.id == job.pool_id
            && pool.name == job.pool_name
            && pool.addresses.iter().any(|wallet| {
                wallet.id == job.wallet_id
                    && wallet.address == job.recipient
                    && wallet.role == "ALLOCATED"
            })
    });
    Ok(known && bound && unprepared)
}
fn opt_str_eq(value: &Value, expected: Option<&str>) -> bool {
    match expected {
        Some(text) => value.as_str() == Some(text),
        None => value.is_null(),
    }
}
fn validate_source(db: &Connection, old: &Value, current: &QualificationState) -> Result<()> {
    array(old, "unprepared_archives")?;
    let before = index(array(old, "source_preparations")?, "operation_id")?;
    let after = index_by(&current.source_preparations, |entry| {
        entry.operation_id.as_str()
    })?;
    let old_ops = index(
        array(&old["lifecycle"], "source_operations")?,
        "operation_id",
    )?;
    let operations = index_by(&current.lifecycle.source_operations, |op| {
        op.operation_id.as_str()
    })?;
    for (id, prior) in &before {
        ensure!(
            after.get(id).is_some_and(|now| {
                prior["preparation_sha256"].as_str() == Some(now.preparation_sha256.as_str())
                    && opt_str_eq(&prior["job_id"], now.job_id.as_deref())
                    && opt_str_eq(&prior["pool_name"], now.pool_name.as_deref())
                    && (prior["prepared_record_sha256"].is_null()
                        || opt_str_eq(
                            &prior["prepared_record_sha256"],
                            now.prepared_record_sha256.as_deref(),
                        ))
            }),
            "accepted source preparation changed or disappeared"
        );
    }
    for (id, prior) in old_ops {
        let now = operations
            .get(id)
            .context("prepared source operation disappeared")?;
        ensure!(
            serde_json::to_value(&now.facts)? == prior["facts"]
                && prior["prepared_record_sha256"].as_str()
                    == Some(now.prepared_record_sha256.as_str()),
            "prepared source facts or bytes changed"
        );
    }
    for (id, operation) in operations {
        let entry = after
            .get(id)
            .context("prepared source lacks accepted ownership")?;
        let raw = operation.prepared_record_sha256.as_str();
        ensure!(
            raw.len() == 64
                && raw.bytes().all(|b| b.is_ascii_hexdigit())
                && entry.prepared_record_sha256.as_deref() == Some(raw),
            "prepared record digest mismatch"
        );
    }
    for (id, entry) in after {
        let digest = entry.preparation_sha256.as_str();
        ensure!(
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid preparation digest"
        );
        if before.contains_key(id) {
            continue;
        }
        let (job, pool): (String, String) = db
            .query_row(
                "SELECT s.job,p.pool FROM funding_source_attempts s JOIN funding_permits p ON p.job=s.job WHERE s.operation=?1 AND s.released=0",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .context("source preparation outside registry baseline/permits")?;
        ensure!(
            current.treasury_status.funding_jobs.iter().any(|j| {
                j.id == job
                    && j.pool_name == pool
                    && entry.job_id.as_deref() == Some(job.as_str())
                    && entry.pool_name.as_deref() == Some(pool.as_str())
            }),
            "accepted source operation lacks its allocated funding job"
        );
    }
    Ok(())
}

/// A stopped supervisor may only project uniquely attributed attempts.
pub fn verify_attempt_ownership(
    db: &Connection,
    run: &str,
    ids: &std::collections::BTreeSet<&str>,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let rows = payment_history(db, run, |id| ids.contains(id))?;
    ensure!(
        rows.len() == ids.len()
            && rows
                .values()
                .all(|(owner, _)| owner.as_deref() == Some(run)),
        "payment attempt belongs to another run"
    );
    Ok(())
}

#[derive(serde::Deserialize)]
struct PaymentCorrelation {
    #[serde(default)]
    case: Option<String>,
    #[serde(default)]
    wallet: Option<String>,
    #[serde(default)]
    pool: Option<String>,
    #[serde(default)]
    generation: Option<i64>,
    #[serde(default)]
    amount: Option<String>,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    requirements_hash: Option<String>,
}

fn payment_history(
    db: &Connection,
    run: &str,
    needed: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, (Option<String>, PaymentCorrelation)>> {
    let mut admissions = BTreeMap::new();
    let mut rows = db.prepare(&format!(
        "SELECT run,{} FROM events WHERE kind='application_payment' ORDER BY seq",
        qualification::document_column("detail")
    ))?;
    let mut cursor = rows.query([])?;
    while let Some(row) = cursor.next()? {
        let owner: Option<String> = row.get(0)?;
        let raw = qualification::row_document(row, 1)?;
        let event: Value = qualification::events::object(&raw)?;
        if let Some(id) = event["attempt_id"].as_str().filter(|id| needed(id)) {
            let correlation = if owner.as_deref() == Some(run) {
                let payment: qualification::events::ApplicationPayment =
                    qualification::events::decode_object(&event)?;
                ensure!(
                    payment.stage == "signed_admission_pending"
                        && payment.admission_evidence_version == 2,
                    "invalid current payment admission"
                );
                payment.validate_admission_balance()?;
                PaymentCorrelation {
                    case: Some(payment.case),
                    wallet: Some(payment.wallet),
                    pool: Some(payment.pool),
                    generation: Some(i64::try_from(payment.generation)?),
                    amount: Some(payment.amount),
                    address: Some(payment.address),
                    requirements_hash: Some(payment.requirements_hash),
                }
            } else {
                qualification::events::decode_object(&event)?
            };
            ensure!(
                admissions
                    .insert(id.to_owned(), (owner, correlation))
                    .is_none(),
                "duplicate payment attempt correlation"
            );
        }
    }
    Ok(admissions)
}

fn load_prior_observations(
    db: &Connection,
    owner: &str,
    after: &BTreeMap<&str, &PaymentAttempt>,
) -> Result<BTreeMap<String, (String, Value)>> {
    let mut settlements = BTreeMap::new();
    qualification::events::visit(
        db,
        owner,
        "payment_observed",
        |_, _, observation: qualification::archive::Settlement| {
            for row in observation
                .attempts
                .into_iter()
                .filter(|row| after.contains_key(row.attempt_id.as_str()))
            {
                ensure!(
                    settlements
                        .insert(row.attempt_id, (observation.case.clone(), row.resolution))
                        .is_none(),
                    "duplicate canonical attempt observation"
                );
            }
            Ok(())
        },
    )?;
    Ok(settlements)
}

fn validate_baseline_payments(
    before: &BTreeMap<&str, &Value>,
    after: &BTreeMap<&str, &PaymentAttempt>,
) -> Result<()> {
    for (id, prior) in before {
        let now = after
            .get(id)
            .context("baseline signed payment attempt disappeared")?;
        ensure!(
            prior["pool"].as_str() == Some(now.pool.as_str())
                && prior["wallet"].as_str() == Some(now.wallet.as_str())
                && prior["generation"].as_i64() == Some(now.generation)
                && prior["amount"].as_str() == Some(now.amount.as_str()),
            "baseline payment attempt changed"
        );
    }
    Ok(())
}

fn validate_payments(
    db: &Connection,
    run: &str,
    old: &Value,
    current: &QualificationState,
) -> Result<()> {
    let before = index(array(old, "payment_attempts")?, "id")?;
    let mut after = index_by(&current.payment_attempts, |attempt| attempt.id.as_str())?;
    validate_baseline_payments(&before, &after)?;
    after.retain(|id, attempt| !before.contains_key(id) || attempt.state != "RESOLVED");
    if after.is_empty() {
        return Ok(());
    }
    let mut admissions = payment_history(db, run, |id| after.contains_key(id))?;
    let resolutions = if admissions
        .values()
        .any(|(owner, _)| owner.as_deref() != Some(run))
    {
        index_by(&current.payment_resolutions, |row| row.attempt_id.as_str())?
    } else {
        BTreeMap::new()
    };
    let mut observations: BTreeMap<String, BTreeMap<String, (String, Value)>> = BTreeMap::new();
    for (&id, &attempt) in &after {
        let (owner, event) = admissions.remove(id).context(
            "payment liability requires correlated application evidence or reconciliation before a fresh run",
        )?;
        let owner = owner.context("missing payment run")?;
        if owner != run {
            ensure!(
                attempt.state == "RESOLVED",
                "pending payment belongs to another run"
            );
            if !observations.contains_key(&owner) {
                observations.insert(owner.clone(), load_prior_observations(db, &owner, &after)?);
            }
            validate_prior_payment(
                db,
                &owner,
                id,
                attempt,
                &resolutions,
                &event,
                &observations[&owner],
            )?;
            continue;
        }
        ensure!(
            event.pool.as_deref() == Some(attempt.pool.as_str())
                && event.wallet.as_deref() == Some(attempt.wallet.as_str())
                && event.generation == Some(attempt.generation)
                && event.amount.as_deref() == Some(attempt.amount.as_str()),
            "payment correlation differs from treasury attempt"
        );
        let case = event
            .case
            .as_deref()
            .context("qualification state missing case")?;
        let dispatched: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM cases WHERE run=?1 AND id=?2 AND execution NOT IN ('UNATTEMPTED','SKIPPED_TARGET_REACHED'))",
            params![run, case],
            |r| r.get(0),
        )?;
        ensure!(dispatched, "payment correlation lacks a reserved case");
    }
    Ok(())
}

/// Registry baselines stay immutable across runs. A payment added by an earlier
/// run is no longer a liability only after its canonical outcome is journaled
/// and the original charged case has observed that same outcome.
fn validate_prior_payment(
    db: &Connection,
    prior_run: &str,
    id: &str,
    attempt: &PaymentAttempt,
    resolutions: &BTreeMap<&str, &PaymentResolution>,
    event: &PaymentCorrelation,
    observations: &BTreeMap<String, (String, Value)>,
) -> Result<()> {
    let resolution = resolutions
        .get(id)
        .context("earlier payment lacks canonical resolution")?;
    resolution.validate(id)?;
    ensure!(
        event.pool.as_deref() == Some(attempt.pool.as_str()),
        "earlier payment correlation differs from journal: pool"
    );
    ensure!(
        event.wallet.as_deref() == Some(attempt.wallet.as_str()),
        "earlier payment correlation differs from journal: wallet"
    );
    ensure!(
        event.generation == Some(attempt.generation),
        "earlier payment correlation differs from journal: generation"
    );
    ensure!(
        event.amount.as_deref() == Some(attempt.amount.as_str()),
        "earlier payment correlation differs from journal: amount"
    );
    ensure!(
        attempt.requirements_hash.as_deref().is_some()
            && event.requirements_hash.as_deref() == attempt.requirements_hash.as_deref(),
        "earlier payment correlation differs from journal: requirements_hash"
    );
    let payer: alloy_primitives::Address = attempt
        .payer
        .as_deref()
        .context("qualification state missing payer")?
        .parse()?;
    ensure!(
        event
            .address
            .as_deref()
            .context("qualification state missing address")?
            .parse::<alloy_primitives::Address>()?
            == payer,
        "earlier payment payer differs from journal"
    );
    let case = event
        .case
        .as_deref()
        .context("qualification state missing case")?;
    let reserved: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM cases WHERE run=?1 AND id=?2 AND execution NOT IN ('UNATTEMPTED','SKIPPED_TARGET_REACHED') AND reservation>0 AND settlement IN ('USED','EXPIRED_UNUSED'))",
        params![prior_run, case],
        |r| r.get(0),
    )?;
    ensure!(
        reserved,
        "earlier payment needs its original charged case and matching observed settlement; reconcile that run first"
    );
    let expected = serde_json::to_value(resolution)?;
    ensure!(
        observations
            .get(id)
            .is_some_and(|(owner, value)| owner == case && *value == expected),
        "earlier attempt needs exactly one original canonical observation"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qualification::state::{LifecycleSnapshot, Preparation, SourceOperation};
    use crate::rotation::store::{AddressStatus, ReserveClaimStatus, RetirementAccounting};
    use crate::rotation::transaction::TransactionFacts;
    use serde_json::json;

    fn mk_addr(id: &str, address: &str, role: &str) -> AddressStatus {
        AddressStatus {
            id: id.into(),
            address: address.into(),
            role: role.into(),
            target: "100".into(),
            confirmed_balance: "0".into(),
            low_balance: false,
            balance_refresh_error: None,
            confirmed_height: None,
            confirmed_hash: None,
            signed_exposure_atomic: None,
            financial_repair: None,
            destination_recorded: role != "ALLOCATED",
            destination_disputed: None,
            retirement: None,
            runtime_balance_evidence: None,
        }
    }
    fn mk_pool(id: &str, name: &str, addresses: Vec<AddressStatus>) -> PoolStatus {
        PoolStatus {
            id: id.into(),
            name: name.into(),
            generation: 0,
            enabled: true,
            payment_limit_atomic: None,
            retirement_tolerance_atomic: None,
            retirement_accounting: RetirementAccounting {
                automatic_recorded_confirmed_atomic: None,
                automatic_count: None,
                manual_recorded_confirmed_atomic: None,
                manual_count: None,
                historical_unknown_count: 0,
            },
            serving_ready: true,
            inventory_ready: true,
            reserve_claims: Vec::new(),
            retained_wallets: 0,
            retired_wallets: 0,
            funding_degraded: false,
            addresses,
        }
    }
    fn mk_job(
        id: &str,
        pool_id: &str,
        pool_name: &str,
        wallet_id: &str,
        recipient: &str,
        complete: bool,
    ) -> FundingJob {
        FundingJob {
            id: id.into(),
            pool_id: pool_id.into(),
            pool_name: pool_name.into(),
            wallet_id: wallet_id.into(),
            recipient: recipient.into(),
            target: "100".into(),
            selected_output: None,
            accepted_output: None,
            quoted: false,
            source_status: None,
            credit_recorded: false,
            complete,
            operation_id: String::new(),
            attempts: 0,
            started_at: None,
            error_streak: 0,
            timed_out: false,
            next_poll: 0,
            last_error: None,
            provider_observed_at: None,
            provider_outcome: None,
        }
    }
    fn mk_attempt(id: &str, state: &str) -> PaymentAttempt {
        PaymentAttempt {
            id: id.into(),
            pool: "p".into(),
            wallet: "a".into(),
            generation: 0,
            amount: "1".into(),
            state: state.into(),
            payer: None,
            payee: None,
            nonce: None,
            valid_after: None,
            valid_before: None,
            requirements_hash: None,
        }
    }
    fn mk_claim(slot: &str, wallet_id: Option<&str>, generation: i64) -> ReserveClaimStatus {
        ReserveClaimStatus {
            slot: slot.into(),
            enabled: true,
            generation,
            wallet_id: wallet_id.map(Into::into),
            target_atomic: "100".into(),
            maximum_output_atomic: "2000000".into(),
            destination_ready: false,
            blocked_funding_job_id: None,
        }
    }
    fn fixture() -> (
        tempfile::TempDir,
        RegistryPermits,
        Connection,
        QualificationState,
    ) {
        let (dir, guard, db) = super::super::tests::fixture();
        let state = QualificationState {
            wallet_observations: Vec::new(),
            lifecycle: LifecycleSnapshot {
                schema_version: 2,
                state_schema_version: 23,
                treasury_id: "treasury".into(),
                pools: Vec::new(),
                funding_jobs: Vec::new(),
                source_operations: Vec::new(),
                reserve_releases: Vec::new(),
            },
            treasury_status: Status {
                schema_version: 2,
                state_schema_version: 23,
                treasury_id: "treasury".into(),
                birthday: 0,
                snapshot_revision: 1,
                pools: vec![mk_pool(
                    "p",
                    "pool",
                    vec![mk_addr("a", "0xa", "ACTIVE"), mk_addr("b", "0xb", "READY")],
                )],
                sync: None,
                outgoing_pending: false,
                sync_complete: false,
                treasury_operations: Vec::new(),
                funding_jobs: vec![
                    mk_job("ja", "p", "pool", "a", "0xa", true),
                    mk_job("jb", "p", "pool", "b", "0xb", true),
                ],
                reserve_releases: Vec::new(),
            },
            payment_attempts: Vec::new(),
            payment_resolutions: Vec::new(),
            source_preparations: Vec::new(),
            pending_source_operations: Vec::new(),
            unprepared_archives: Vec::new(),
        };
        db.execute_batch("ALTER TABLE identity ADD COLUMN baseline TEXT; ALTER TABLE identity ADD COLUMN baseline_hash TEXT;").unwrap();
        baseline(&db, &state);
        db.execute(
            "UPDATE runs SET manifest=json_set(manifest,'$.start.mode','funded_pools')",
            [],
        )
        .unwrap();
        (dir, guard, db, state)
    }
    fn baseline(db: &Connection, state: &QualificationState) {
        baseline_json(db, &serde_json::to_value(state).unwrap());
    }
    fn baseline_json(db: &Connection, state: &Value) {
        let raw = state.to_string();
        db.execute(
            "UPDATE identity SET baseline=?1,baseline_hash=?2",
            params![
                raw,
                alloy_primitives::hex::encode(Sha256::digest(raw.as_bytes()))
            ],
        )
        .unwrap();
    }

    #[test]
    fn original_preparations_survive_replacement_and_reject_changed_or_unowned_work() {
        let (_dir, guard, db, before) = fixture();
        let before_json = serde_json::to_value(&before).unwrap();
        let job = guard
            .reserve_allocations("treasury", "pool", &[2])
            .unwrap()
            .remove(0);
        guard
            .reserve_preparation("treasury", &job, "expired", 30)
            .unwrap();
        guard
            .reserve_preparation("treasury", &job, "replacement", 30)
            .unwrap();
        let mut current = before.clone();
        let mut replacement_job = mk_job(&job, "p", "pool", "c", "0xc", false);
        replacement_job.operation_id = "replacement".into();
        current.treasury_status.funding_jobs.push(replacement_job);
        current.source_preparations = vec![
            Preparation {
                operation_id: "expired".into(),
                prepared_record_sha256: Some("c".repeat(64)),
                job_id: Some(job.clone()),
                pool_name: Some("pool".into()),
                preparation_sha256: "a".repeat(64),
            },
            Preparation {
                operation_id: "replacement".into(),
                prepared_record_sha256: None,
                job_id: Some(job.clone()),
                pool_name: Some("pool".into()),
                preparation_sha256: "b".repeat(64),
            },
        ];
        current.lifecycle.source_operations = vec![SourceOperation {
            operation_id: "expired".into(),
            submission: "EXPIRED".into(),
            attempts: 1,
            facts: TransactionFacts {
                txid: "tx".into(),
                expiry_height: 100,
                amount_zatoshis: 20,
                fee_zatoshis: 11,
                deadline: None,
            },
            prepared_record_sha256: "c".repeat(64),
        }];
        // Actual accepted costs come from Store facts, independently of the
        // first proposal (30) recorded before a failed acceptance/retry.
        validate_source(&db, &before_json, &current).unwrap();
        let accepted = current.clone();
        let accepted_json = serde_json::to_value(&accepted).unwrap();
        validate_source(&db, &accepted_json, &current).unwrap();
        current.source_preparations[0].preparation_sha256 = "d".repeat(64);
        assert!(validate_source(&db, &accepted_json, &current).is_err());
        current = accepted.clone();
        current.source_preparations.remove(0);
        assert!(validate_source(&db, &accepted_json, &current).is_err());
        current = accepted.clone();
        current.source_preparations[0].job_id = Some("other".into());
        assert!(validate_source(&db, &before_json, &current).is_err());
        current = accepted.clone();
        current.lifecycle.source_operations[0].facts.amount_zatoshis = 21;
        assert!(validate_source(&db, &accepted_json, &current).is_err());
        let mut corrupt_prior = accepted_json.clone();
        corrupt_prior["source_preparations"][1]["prepared_record_sha256"] = json!(123);
        assert!(validate_source(&db, &corrupt_prior, &accepted).is_err());
        current = accepted;
        current.source_preparations[1].operation_id = "unknown".into();
        assert!(validate_source(&db, &before_json, &current).is_err());
    }
    #[test]
    fn funded_start_accepts_ready_only_bootstrap_but_not_unfunded_roles() {
        let (_dir, guard, db, mut state) = fixture();
        state.treasury_status.pools[0].addresses.remove(0);
        state.treasury_status.funding_jobs.remove(0);
        baseline(&db, &state);
        guard.validate_state(&state).unwrap();
        for role in ["ALLOCATED", "RETIRED"] {
            state.treasury_status.pools[0].addresses[0].role = role.into();
            baseline(&db, &state);
            assert!(guard.validate_state(&state).is_err());
        }
    }

    #[test]
    fn zero_funding_run_can_use_active_wallet_while_prior_unprepared_refill_stays_owned() {
        let (_dir, guard, db, mut state) = fixture();
        db.execute(
            "INSERT INTO runs(id,manifest) SELECT 'previous',manifest FROM runs LIMIT 1",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO funding_permits(intent,run,pool,job,at) VALUES('prior_intent','previous','pool','jc',0)",
            [],
        )
        .unwrap();
        state.treasury_status.pools[0].addresses[1].role = "RETIRED".into();
        state.treasury_status.pools[0]
            .addresses
            .push(mk_addr("c", "0xc", "ALLOCATED"));
        let mut jc = mk_job("jc", "p", "pool", "c", "0xc", false);
        jc.quoted = true;
        state.treasury_status.funding_jobs.push(jc);
        assert!(
            guard.validate_state(&state).is_err(),
            "positive funding cannot adopt another run's job"
        );
        db.execute(
            "UPDATE runs SET manifest=json_set(manifest,'$.limits.new_funding_jobs',0,'$.limits.total_test_budget_usdc','0') WHERE id!='previous'",
            [],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        let mut factual = state.clone();
        factual.treasury_status.funding_jobs[2].last_error =
            Some("qualification_funding_denied; paused".into());
        guard.validate_state(&factual).unwrap();
        assert!(
            guard
                .check_preparation("treasury", "jc")
                .unwrap_err()
                .to_string()
                .contains("funding permit missing for preparation")
        );
        assert!(
            guard
                .reserve_preparation("treasury", "jc", "op", 1)
                .is_err()
        );
        assert!(
            guard
                .reserve_allocations("treasury", "pool", &[99])
                .is_err()
        );
        let permit: (String, String) = db
            .query_row(
                "SELECT run,pool FROM funding_permits WHERE job='jc'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(permit, ("previous".into(), "pool".into()));
        for case in 0..6 {
            let mut changed = state.clone();
            let job = &mut changed.treasury_status.funding_jobs[2];
            match case {
                0 => job.source_status = Some("PREPARING".into()),
                1 => job.source_status = Some("PREPARED".into()),
                2 => job.source_status = Some("BROADCAST".into()),
                3 => job.timed_out = true,
                4 => job.provider_outcome = Some("FAILED".into()),
                _ => job.credit_recorded = true,
            }
            assert!(guard.validate_state(&changed).is_err(), "case {case}");
        }
        for case in 0..4 {
            let mut changed = state.clone();
            let job = &mut changed.treasury_status.funding_jobs[2];
            match case {
                0 => job.recipient = "different".into(),
                1 => job.pool_id = "other".into(),
                2 => job.pool_name = "other".into(),
                _ => job.wallet_id = "a".into(),
            }
            assert!(guard.validate_state(&changed).is_err(), "binding {case}");
        }
        let mut changed = state.clone();
        changed.pending_source_operations = vec!["unexplained".into()];
        assert!(guard.validate_state(&changed).is_err());
        db.execute(
            "INSERT INTO funding_source_attempts(operation,job,input_zatoshis) VALUES('op','jc',100)",
            [],
        )
        .unwrap();
        let original_permits = permit_rows(&db);
        guard.validate_state(&state).unwrap();
        assert_eq!(permit_rows(&db), original_permits);
        assert!(
            guard
                .reserve_preparation("treasury", "jc", "op", 101)
                .is_err()
        );
        // A proposal-only observation does not own Store work. A real accepted
        // calculation does, even when the job only reports a quote.
        state.source_preparations = vec![Preparation {
            operation_id: "op".into(),
            job_id: Some("jc".into()),
            pool_name: Some("pool".into()),
            preparation_sha256: "a".repeat(64),
            prepared_record_sha256: None,
        }];
        assert!(guard.validate_state(&state).is_err());
        // The same boundary covers an archived signed/resolved predecessor.
        state.treasury_status.funding_jobs[2].operation_id = "replacement".into();
        state.lifecycle.source_operations = vec![SourceOperation {
            operation_id: "op".into(),
            submission: "RESOLVED".into(),
            attempts: 1,
            facts: TransactionFacts {
                txid: "tx".into(),
                expiry_height: 100,
                amount_zatoshis: 90,
                fee_zatoshis: 11,
                deadline: None,
            },
            prepared_record_sha256: "b".repeat(64),
        }];
        assert!(guard.validate_state(&state).is_err());
        // Exclusive reconstruction can positively close an unpublished intent;
        // the surviving digest then supplies history, not a source liability.
        state.lifecycle.source_operations.clear();
        state.unprepared_archives = vec!["op".into()];
        guard.validate_state(&state).unwrap();
        assert_eq!(permit_rows(&db), original_permits);
        assert!(guard.check_preparation("treasury", "jc").is_err());
        state.source_preparations.clear();
        state.unprepared_archives.clear();
        db.execute("DELETE FROM funding_source_attempts", [])
            .unwrap();
        db.execute("DELETE FROM funding_permits", []).unwrap();
        assert!(
            guard.validate_state(&state).is_err(),
            "unknown allocation cannot be retained"
        );
    }

    #[test]
    fn selected_pool_can_rotate_without_adopting_another_pools_unprepared_job() {
        let (_dir, mut guard, db, mut state) = fixture();
        state.treasury_status.pools.push(mk_pool(
            "q",
            "other",
            vec![mk_addr("x", "0xx", "ACTIVE"), mk_addr("y", "0xy", "READY")],
        ));
        baseline(&db, &state);
        db.execute(
            "INSERT INTO runs(id,manifest) SELECT 'previous',manifest FROM runs LIMIT 1",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE runs SET manifest=json_set(manifest,'$.start.pools',json('[\"other\"]')) WHERE id!='previous'",
            [],
        )
        .unwrap();
        let raw: String = db
            .query_row("SELECT payload FROM pins", [], |r| r.get(0))
            .unwrap();
        let mut pins: Value = serde_json::from_str(&raw).unwrap();
        pins["resolved_config"]["resolved_wallets"]["other"] =
            pins["resolved_config"]["resolved_wallets"]["pool"].clone();
        let raw = pins.to_string();
        std::sync::Arc::get_mut(&mut guard.session)
            .unwrap()
            .binding
            .pin_digest = alloy_primitives::hex::encode(Sha256::digest(raw.as_bytes()));
        db.execute(
            "UPDATE pins SET payload=?1,digest=?2",
            params![raw, guard.session.binding.pin_digest],
        )
        .unwrap();
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='application_session'",
            [serde_json::to_string(&guard.session.binding).unwrap()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO funding_permits(intent,run,pool,job,at) VALUES('prior_intent','previous','pool','jc',0)",
            [],
        )
        .unwrap();
        state.treasury_status.pools[0].addresses[1].role = "RETIRED".into();
        state.treasury_status.pools[0]
            .addresses
            .push(mk_addr("c", "0xc", "ALLOCATED"));
        let mut jc = mk_job("jc", "p", "pool", "c", "0xc", false);
        jc.quoted = true;
        state.treasury_status.funding_jobs.push(jc);
        guard.validate_state(&state).unwrap();
        assert!(guard.reserve_allocations("treasury", "pool", &[2]).is_err());
        assert!(
            guard
                .check_preparation("treasury", "jc")
                .unwrap_err()
                .to_string()
                .contains("funding permit missing for preparation")
        );
        assert!(
            guard
                .reserve_preparation("treasury", "jc", "old_operation", 1)
                .is_err()
        );
        let jobs = guard
            .reserve_allocations("treasury", "other", &[2])
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_ne!(jobs[0], "jc");
        let retained: (String, String) = db
            .query_row(
                "SELECT run,pool FROM funding_permits WHERE job='jc'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(retained, ("previous".into(), "pool".into()));
        state.treasury_status.funding_jobs[2].source_status = Some("PREPARED".into());
        assert!(guard.validate_state(&state).is_err());
        state.treasury_status.funding_jobs[2].source_status = None;
        db.execute(
            "INSERT INTO funding_source_attempts(operation,job,input_zatoshis) VALUES('old_operation','jc',100)",
            [],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        assert!(guard.check_preparation("treasury", "jc").is_err());
        state.source_preparations = vec![Preparation {
            operation_id: "old_operation".into(),
            job_id: Some("jc".into()),
            pool_name: Some("pool".into()),
            preparation_sha256: "a".repeat(64),
            prepared_record_sha256: None,
        }];
        assert!(guard.validate_state(&state).is_err());
    }

    #[test]
    fn all_missing_pools_reserve_atomically_before_first_allocation_and_reuse_after_restart() {
        let (_dir, mut guard, db, mut state) = fixture();
        state.treasury_status.pools.clear();
        state.treasury_status.funding_jobs.clear();
        baseline(&db, &state);
        db.execute(
            r#"UPDATE runs SET manifest=json_set(manifest,'$.start.mode','treasury_only','$.start.pools',json('["pool","second"]'))"#,
            [],
        )
        .unwrap();
        let raw: String = db
            .query_row("SELECT payload FROM pins", [], |r| r.get(0))
            .unwrap();
        let mut pins: Value = serde_json::from_str(&raw).unwrap();
        pins["resolved_config"]["resolved_wallets"]["second"] =
            pins["resolved_config"]["resolved_wallets"]["pool"].clone();
        pins["resolved_config"]["resolved_wallets"]["second"]["reserves"]["large"] =
            json!({"funding_amount_usdc":"10"});
        let raw = pins.to_string();
        std::sync::Arc::get_mut(&mut guard.session)
            .unwrap()
            .binding
            .pin_digest = alloy_primitives::hex::encode(Sha256::digest(raw.as_bytes()));
        db.execute(
            "UPDATE pins SET payload=?1,digest=?2",
            params![raw, guard.session.binding.pin_digest],
        )
        .unwrap();
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='application_session'",
            [serde_json::to_string(&guard.session.binding).unwrap()],
        )
        .unwrap();
        let count = || {
            db.query_row("SELECT COUNT(*) FROM funding_permits", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert!(guard.validate_state(&state).is_err());
        assert_eq!(
            count(),
            0,
            "first pool must not consume authority when the second cannot fit"
        );
        db.execute("UPDATE authorizations SET jobs=3", []).unwrap();
        // Allocation authority counts jobs; funding input amounts are facts,
        // not an additional test budget.
        db.execute(
            "UPDATE runs SET manifest=json_set(manifest,'$.limits.new_funding_jobs',3)",
            [],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        assert_eq!(count(), 3);
        let first = guard.reserve_allocations("treasury", "pool", &[0]).unwrap();
        let second = guard
            .reserve_allocations("treasury", "second", &[0, 1])
            .unwrap();
        assert_ne!(first, second);
        let restarted = RegistryPermits::new(guard.session.binding.clone());
        restarted.validate_state(&state).unwrap();
        assert_eq!(
            restarted
                .reserve_allocations("treasury", "second", &[0, 1])
                .unwrap(),
            second
        );
        assert_eq!(
            count(),
            3,
            "orphan reservations survive and are reused without a second charge"
        );
    }
    #[test]
    fn funded_baseline_preserves_wallets_and_rejects_unexplained_work() {
        let (_dir, guard, db, state) = fixture();
        guard.validate_state(&state).unwrap();
        for change in 0..8 {
            let mut changed = state.clone();
            match change {
                0 => changed.treasury_status.pools[0].addresses[0].address = "different".into(),
                1 => changed.treasury_status.pools.clear(),
                2 => changed.treasury_status.funding_jobs[0].complete = false,
                3 => changed.pending_source_operations = vec!["unknown".into()],
                4 => {
                    changed.source_preparations = vec![Preparation {
                        operation_id: "unknown".into(),
                        preparation_sha256: "a".repeat(64),
                        prepared_record_sha256: None,
                        job_id: None,
                        pool_name: None,
                    }]
                }
                5 => {
                    changed.payment_attempts = vec![mk_attempt("unknown", "POSSIBLY_SUBMITTED")];
                }
                6 => changed.treasury_status.snapshot_revision = 0,
                _ => changed.treasury_status.pools[0].inventory_ready = false,
            }
            assert!(
                guard.validate_state(&changed).is_err(),
                "change {change} accepted"
            );
        }
        db.execute("UPDATE identity SET baseline='{}'", []).unwrap();
        assert!(guard.validate_state(&state).is_err());
    }
    #[test]
    fn missing_source_evidence_never_reserves_new_authority() {
        let (_dir, guard, db, state) = fixture();
        let original = permit_rows(&db);
        let baseline_value = serde_json::to_value(&state).unwrap();
        for field in ["source_preparations", "unprepared_archives"] {
            let mut missing = baseline_value.clone();
            missing.as_object_mut().unwrap().remove(field);
            baseline_json(&db, &missing);
            assert!(guard.validate_state(&state).is_err());
            assert_eq!(permit_rows(&db), original);
        }
    }
    #[test]
    fn funded_restart_requires_this_runs_pending_reserve_and_an_eligible_payer() {
        let (_dir, first, db, mut state) = fixture();
        first.validate_state(&state).unwrap();
        let pool = &mut state.treasury_status.pools[0];
        pool.enabled = true;
        pool.inventory_ready = false;
        pool.addresses[0].role = "RETAINED".into();
        pool.addresses[1].role = "ACTIVE".into();
        pool.reserve_claims = vec![mk_claim("small", None, 1)];
        assert!(first.validate_state(&state).is_err());
        let job = first
            .reserve_allocations("treasury", "pool", &[2])
            .unwrap()
            .remove(0);
        let mut binding = first.session.binding.clone();
        binding.session = "second".into();
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('run','application_session',?1,1)",
            [serde_json::to_string(&binding).unwrap()],
        )
        .unwrap();
        let second = RegistryPermits::new(binding);
        let permits = permit_rows(&db);
        assert!(
            second.validate_state(&state).is_err(),
            "a permit alone cannot fill a vacancy"
        );

        let pool = &mut state.treasury_status.pools[0];
        pool.addresses.push(mk_addr("c", "0xc", "ALLOCATED"));
        pool.reserve_claims[0].wallet_id = Some("c".into());
        let mut pending_job = mk_job(&job, "p", "pool", "c", "0xc", false);
        pending_job.quoted = true;
        state.treasury_status.funding_jobs.push(pending_job);
        second.validate_state(&state).unwrap();
        second.check_preparation("treasury", &job).unwrap();
        for change in 0..7 {
            let mut changed = state.clone();
            let pool = &mut changed.treasury_status.pools[0];
            match change {
                0 => pool.serving_ready = false,
                1 => {
                    pool.addresses[0].role = "RETIRED".into();
                    pool.addresses[1].role = "RETIRED".into();
                }
                2 => pool.reserve_claims[0].wallet_id = Some("a".into()),
                3 => changed.treasury_status.funding_jobs[2].complete = true,
                4 => changed.treasury_status.funding_jobs[2].timed_out = true,
                5 => pool.reserve_claims.push(mk_claim("large", None, 0)),
                _ => {
                    changed.payment_attempts = vec![mk_attempt("unowned", "POSSIBLY_SUBMITTED")];
                }
            }
            assert!(second.validate_state(&changed).is_err(), "change {change}");
        }
        assert_eq!(permit_rows(&db), permits);
        db.execute(
            "INSERT INTO runs SELECT 'previous',manifest,authorization FROM runs",
            [],
        )
        .unwrap();
        db.execute("UPDATE funding_permits SET run='previous'", [])
            .unwrap();
        let foreign = permit_rows(&db);
        assert!(second.validate_state(&state).is_err());
        assert_eq!(permit_rows(&db), foreign);
    }

    #[test]
    fn known_registry_allocation_can_resume_but_cannot_disable_an_existing_pool() {
        let (_dir, guard, db, mut state) = fixture();
        // Current-run reservations may account for a replacement not in baseline.
        let job = guard
            .reserve_allocations("treasury", "pool", &[2])
            .unwrap()
            .remove(0);
        state.treasury_status.pools[0]
            .addresses
            .push(mk_addr("c", "0xc", "ALLOCATED"));
        state
            .treasury_status
            .funding_jobs
            .push(mk_job(&job, "p", "pool", "c", "0xc", false));
        guard.validate_state(&state).unwrap();
        state.treasury_status.pools[0].name = "other".into();
        assert!(guard.validate_state(&state).is_err());
        // A signed source attempt remains attributed to this run on restart.
        state.treasury_status.pools[0].name = "pool".into();
        guard
            .reserve_preparation("treasury", &job, "operation", 100)
            .unwrap();
        state.source_preparations = vec![Preparation {
            operation_id: "operation".into(),
            job_id: Some(job.clone()),
            pool_name: Some("pool".into()),
            preparation_sha256: "a".repeat(64),
            prepared_record_sha256: None,
        }];
        state.pending_source_operations = vec!["operation".into()];
        guard.validate_state(&state).unwrap();
        state.source_preparations[0].operation_id = "unowned".into();
        assert!(guard.validate_state(&state).is_err());
        state.source_preparations[0].operation_id = "operation".into();
        db.execute(
            "UPDATE funding_source_attempts SET released=1 WHERE operation='operation'",
            [],
        )
        .unwrap();
        state.pending_source_operations.clear();
        assert!(guard.validate_state(&state).is_err());
    }
    fn current_payment() -> Value {
        json!({"attempt_id":"attempt","case":"case","pool":"p","wallet":"a","generation":0,"amount":"1",
            "session":"session","stage":"signed_admission_pending","pool_name":"pool","address":"0x00",
            "requirements_hash":"hash","admitted_micros":1,"admission_evidence_version":2,"ownership_evidence_version":1,
            "payer_role":"ACTIVE","reserve_slot":null,"claim_generation":null,"balance_evidence":{"schema_version":3,"estimate_atomic":null},
            "lifecycle":{"available":false,"reason":"status_observation_unavailable"}})
    }
    #[test]
    fn payment_resume_requires_exact_correlation_with_a_dispatched_case() {
        let (_dir, guard, db, mut state) = fixture();
        state.payment_attempts = vec![mk_attempt("attempt", "POSSIBLY_SUBMITTED")];
        assert!(guard.validate_state(&state).is_err());
        let event = current_payment();
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('run','application_payment',?1,0)",
            [event.to_string()],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        db.execute(
            "UPDATE events SET detail=json_set(detail,'$.unknown',1) WHERE kind='application_payment'",
            [],
        )
        .unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='application_payment'",
            [event.to_string()],
        )
        .unwrap();
        state.payment_attempts[0].amount = "2".into();
        assert!(guard.validate_state(&state).is_err());
        state.payment_attempts[0].amount = "1".into();
        db.execute("UPDATE cases SET execution='UNATTEMPTED'", [])
            .unwrap();
        assert!(guard.validate_state(&state).is_err());
    }
    #[test]
    fn resolved_previous_run_payments_keep_original_charges_and_allow_fresh_runs() {
        let (_dir, guard, db, mut state) = fixture();
        db.execute_batch("ALTER TABLE cases ADD COLUMN reservation INTEGER; ALTER TABLE cases ADD COLUMN settlement TEXT; INSERT INTO cases(run,id,execution,reservation,settlement) VALUES('previous','paid','COMPLETED',20000,'USED');").unwrap();
        let payer = format!("0x{:040x}", 1);
        let mut attempt = mk_attempt("attempt", "RESOLVED");
        attempt.amount = "7".into();
        attempt.requirements_hash = Some("hash".into());
        attempt.payer = Some(payer.clone());
        let event = json!({"attempt_id":"attempt","case":"paid","pool":"p","wallet":"a","generation":0,"amount":"7","requirements_hash":"hash","address":payer});
        state.payment_attempts = vec![attempt];
        state.payment_resolutions = vec![PaymentResolution {
            attempt_id: "attempt".into(),
            outcome: "USED".into(),
            height: 100,
            block_time: 1000,
            hash: format!("0x{:064x}", 1),
        }];
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('previous','application_payment',?1,0)",
            [event.to_string()],
        )
        .unwrap();
        assert!(
            guard.validate_state(&state).is_err(),
            "aggregate settlement is not an original canonical observation"
        );
        let observation = |state: &QualificationState| {
            json!({
                "case": "paid",
                "attempts": state.payment_resolutions.iter().map(|r| {
                    json!({"attempt_id": r.attempt_id, "resolution": r})
                }).collect::<Vec<_>>()
            })
        };
        let observed = observation(&state);
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('previous','payment_observed',?1,0)",
            [observed.to_string()],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        let mut misplaced = observed.clone();
        misplaced["case"] = json!("other");
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('previous','payment_observed',?1,0)",
            [misplaced.to_string()],
        )
        .unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute("DELETE FROM events WHERE rowid=last_insert_rowid()", [])
            .unwrap();
        guard.validate_state(&state).unwrap();
        let mut changed = observed.clone();
        changed["attempts"][0]["resolution"]["hash"] = json!(format!("0x{:064x}", 2));
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='payment_observed'",
            [changed.to_string()],
        )
        .unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='payment_observed'",
            [observed.to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('previous','payment_observed',?1,0)",
            [observed.to_string()],
        )
        .unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute(
            "DELETE FROM events WHERE rowid=(SELECT MAX(rowid) FROM events WHERE kind='payment_observed')",
            [],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT reservation FROM cases WHERE run='previous'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            20000
        );
        for case in 0..4 {
            let mut wrong = state.clone();
            match case {
                0 => wrong.payment_attempts[0].state = "POSSIBLY_SUBMITTED".into(),
                1 => wrong.payment_attempts[0].amount = "8".into(),
                2 => wrong.payment_attempts[0].requirements_hash = Some("changed".into()),
                _ => wrong.payment_attempts[0].payer = Some(format!("0x{:040x}", 2)),
            }
            assert!(guard.validate_state(&wrong).is_err(), "case {case}");
        }
        let mut unknown = state.clone();
        unknown.payment_resolutions.clear();
        assert!(guard.validate_state(&unknown).is_err());
        db.execute(
            "UPDATE cases SET settlement='PENDING' WHERE run='previous'",
            [],
        )
        .unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute(
            "UPDATE cases SET settlement='USED' WHERE run='previous'",
            [],
        )
        .unwrap();
        state.payment_resolutions[0].outcome = "EXPIRED_UNUSED".into();
        assert!(
            guard.validate_state(&state).is_err(),
            "canonical observation must match this exact attempt"
        );
        db.execute(
            "UPDATE cases SET settlement='EXPIRED_UNUSED' WHERE run='previous'",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='payment_observed'",
            [observation(&state).to_string()],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        // A retry can use B while A proves unused; aggregate case USED must
        // preserve A's distinct canonical outcome when a later run is reviewed.
        let mut b = state.payment_attempts[0].clone();
        b.id = "attempt-b".into();
        state.payment_attempts.push(b);
        let mut b_event = event.clone();
        b_event["attempt_id"] = json!("attempt-b");
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('previous','application_payment',?1,0)",
            [b_event.to_string()],
        )
        .unwrap();
        let mut b_resolution = state.payment_resolutions[0].clone();
        b_resolution.attempt_id = "attempt-b".into();
        b_resolution.outcome = "USED".into();
        state.payment_resolutions.push(b_resolution);
        db.execute(
            "UPDATE cases SET settlement='USED' WHERE run='previous'",
            [],
        )
        .unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='payment_observed'",
            [observation(&state).to_string()],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        db.execute("UPDATE cases SET reservation=0 WHERE run='previous'", [])
            .unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute(
            "UPDATE cases SET reservation=20000 WHERE run='previous'",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE cases SET execution='UNATTEMPTED' WHERE run='previous'",
            [],
        )
        .unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute(
            "UPDATE cases SET execution='SKIPPED_TARGET_REACHED' WHERE run='previous'",
            [],
        )
        .unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute(
            "UPDATE cases SET execution='COMPLETED' WHERE run='previous'",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('another','application_payment',?1,0)",
            [event.to_string()],
        )
        .unwrap();
        assert!(guard.validate_state(&state).is_err());
    }
    #[test]
    fn signed_baseline_payment_cannot_disappear_or_lose_correlation() {
        let (_dir, guard, db, mut state) = fixture();
        db.execute_batch(
            "ALTER TABLE cases ADD COLUMN reservation INTEGER; UPDATE cases SET reservation=20000;",
        )
        .unwrap();
        let reservation = || {
            db.query_row(
                "SELECT reservation FROM cases WHERE run='run' AND id='case'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        let clean = state.clone();
        state.payment_attempts = vec![mk_attempt("attempt", "POSSIBLY_SUBMITTED")];
        baseline(&db, &state);
        assert!(
            guard
                .validate_state(&clean)
                .unwrap_err()
                .to_string()
                .contains("baseline signed payment attempt disappeared")
        );
        assert_eq!(reservation(), 20000);
        assert!(
            guard
                .validate_state(&state)
                .unwrap_err()
                .to_string()
                .contains("payment liability requires correlated application evidence")
        );
        assert_eq!(reservation(), 20000);
        let event = current_payment();
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('run','application_payment',?1,0)",
            [event.to_string()],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        assert_eq!(reservation(), 20000);
    }

    fn permit_rows(db: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
        [
            "SELECT * FROM funding_permits ORDER BY intent",
            "SELECT * FROM funding_source_attempts ORDER BY operation",
        ]
        .into_iter()
        .map(|sql| {
            let mut statement = db.prepare(sql).unwrap();
            let columns = statement.column_count();
            statement
                .query_map([], |row| {
                    (0..columns).map(|column| row.get(column)).collect()
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
        .collect()
    }

    #[test]
    fn malformed_identity_and_baseline_bindings_preserve_existing_permits() {
        for change in 0..10 {
            let (_dir, guard, db, state) = fixture();
            guard.reserve_allocations("treasury", "pool", &[5]).unwrap();
            guard.validate_state(&state).unwrap();
            let before = permit_rows(&db);
            assert_eq!(before[0].len(), 1);
            let mut current = state.clone();
            match change {
                0 => {
                    let duplicate = current.treasury_status.pools[0].clone();
                    current.treasury_status.pools.push(duplicate);
                }
                1 => {
                    let duplicate = current.treasury_status.funding_jobs[0].clone();
                    current.treasury_status.funding_jobs.push(duplicate);
                }
                2 | 3 => {
                    let mut old = state.clone();
                    if change == 2 {
                        let duplicate = old.treasury_status.pools[0].clone();
                        old.treasury_status.pools.push(duplicate);
                    } else {
                        let duplicate = old.treasury_status.funding_jobs[0].clone();
                        old.treasury_status.funding_jobs.push(duplicate);
                    }
                    baseline(&db, &old);
                }
                4 => {
                    current.treasury_status.pools[0].addresses.remove(0);
                }
                5 => {
                    current.treasury_status.funding_jobs.remove(0);
                }
                6 => current.treasury_status.funding_jobs[0].wallet_id = "changed".into(),
                7 => current.treasury_status.funding_jobs[0].recipient = "changed".into(),
                8 => current.treasury_status.funding_jobs[0].pool_id = "changed".into(),
                _ => current.treasury_status.funding_jobs[0].pool_name = "changed".into(),
            }
            assert!(
                guard.validate_state(&current).is_err(),
                "invalid identity/binding change {change} accepted"
            );
            assert_eq!(
                permit_rows(&db),
                before,
                "rejection must preserve original authority and charges"
            );
        }
    }

    fn missing_profiles_fixture(
        malformed_second: bool,
    ) -> (
        tempfile::TempDir,
        RegistryPermits,
        Connection,
        QualificationState,
    ) {
        let (dir, mut guard, db, mut state) = fixture();
        state.treasury_status.pools.clear();
        state.treasury_status.funding_jobs.clear();
        baseline(&db, &state);
        db.execute(
            r#"UPDATE runs SET manifest=json_set(manifest,'$.start.mode','treasury_only','$.start.pools',json('["pool","second"]'))"#,
            [],
        )
        .unwrap();
        let raw: String = db
            .query_row("SELECT payload FROM pins", [], |r| r.get(0))
            .unwrap();
        let mut pins: Value = serde_json::from_str(&raw).unwrap();
        pins["resolved_config"]["resolved_wallets"]["second"] =
            pins["resolved_config"]["resolved_wallets"]["pool"].clone();
        if malformed_second {
            pins["resolved_config"]["resolved_wallets"]["second"]["reserves"]["small"] =
                Value::Null;
        }
        let raw = pins.to_string();
        std::sync::Arc::get_mut(&mut guard.session)
            .unwrap()
            .binding
            .pin_digest = alloy_primitives::hex::encode(Sha256::digest(raw.as_bytes()));
        db.execute(
            "UPDATE pins SET payload=?1,digest=?2",
            params![raw, guard.session.binding.pin_digest],
        )
        .unwrap();
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='application_session'",
            [serde_json::to_string(&guard.session.binding).unwrap()],
        )
        .unwrap();
        (dir, guard, db, state)
    }

    #[test]
    fn malformed_later_profile_never_reserves_earlier_valid_pool() {
        let (_dir, guard, db, state) = missing_profiles_fixture(true);
        let before = permit_rows(&db);
        let error = guard.validate_state(&state).unwrap_err();
        assert!(format!("{error:#}").contains("pinned small reserve missing"));
        assert_eq!(permit_rows(&db), before);
    }

    #[test]
    fn second_permit_insert_failure_rolls_back_first_and_can_retry_without_charge() {
        let (_dir, guard, db, state) = missing_profiles_fixture(false);
        let before = permit_rows(&db);
        // The injected failure can fire only after the first insert is visible
        // inside this transaction. No production fault switch is introduced.
        db.execute_batch("CREATE TRIGGER fail_second_permit BEFORE INSERT ON funding_permits WHEN NEW.pool='second' AND (SELECT count(*) FROM funding_permits)=1 BEGIN SELECT RAISE(ABORT,'fixture second permit insertion'); END;").unwrap();
        let error = guard.validate_state(&state).unwrap_err();
        assert!(format!("{error:#}").contains("fixture second permit insertion"));
        assert_eq!(
            permit_rows(&db),
            before,
            "earlier tentative reservation must roll back"
        );
        db.execute_batch("DROP TRIGGER fail_second_permit;")
            .unwrap();
        guard.validate_state(&state).unwrap();
        let committed = permit_rows(&db);
        assert_eq!(committed[0].len(), 2);
        assert!(committed[1].is_empty());
        guard.validate_state(&state).unwrap();
        assert_eq!(
            permit_rows(&db),
            committed,
            "successful restart reuses exact permits without a second charge"
        );
    }
}
