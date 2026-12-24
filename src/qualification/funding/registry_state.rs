//! Reconcile immutable registry lineage with the exclusive treasury owner's view.
use super::*;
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
pub(super) fn validate(guard: &RegistryPermits, current: &Value) -> Result<()> {
    let status = &current["treasury_status"];
    let mut db = guard.session.database()?;
    let mut tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let manifest = guard.authority(&tx, name(status, "treasury_id")?)?;
    let (run_limits, _) = guard.limits(&tx, &manifest)?;
    let existing_funds_only = manifest["start"]["mode"] == "funded_pools" && run_limits.jobs == 0;
    let baseline = verified_baseline(&tx, status)?;
    let raw: String = tx.query_row(
        &format!(
            "SELECT {} FROM pins WHERE run=?1 ORDER BY revision DESC LIMIT 1",
            crate::qualification::document_column("payload")
        ),
        [&guard.session.binding.run],
        |r| crate::qualification::row_document(r, 0),
    )?;
    let pins = qualification::bounded(raw)?;
    let profiles = pins["resolved_config"]["resolved_wallets"]
        .as_object()
        .context("pinned wallet profiles missing")?;
    let pools = index(array(status, "pools")?, "id")?;
    let old_wallets = validate_pool_continuity(&pools, &baseline)?;
    let jobs = index(array(status, "funding_jobs")?, "id")?;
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
        guard.reserve_batch(&mut tx, name(status, "treasury_id")?, &manifest, &bootstrap)?;
    }
    tx.commit()?;
    Ok(())
}

fn verified_baseline(db: &Connection, status: &Value) -> Result<Value> {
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
        status["snapshot_revision"]
            .as_i64()
            .zip(baseline["treasury_status"]["snapshot_revision"].as_i64())
            .is_some_and(|(now, old)| now >= old),
        "treasury snapshot regressed below registry baseline"
    );
    ensure!(
        baseline["treasury_status"]["treasury_id"] == status["treasury_id"],
        "qualification baseline treasury mismatch"
    );
    Ok(baseline)
}
fn validate_pool_continuity<'a>(
    pools: &BTreeMap<&str, &Value>,
    baseline: &'a Value,
) -> Result<BTreeMap<&'a str, &'a Value>> {
    let old_pools = index(array(&baseline["treasury_status"], "pools")?, "id")?;
    let mut old_wallets = BTreeMap::new();
    for (id, old) in &old_pools {
        let pool = pools.get(id).context("baseline pool disappeared")?;
        ensure!(
            pool["name"] == old["name"],
            "baseline pool identity changed"
        );
        let wallets = index(array(pool, "addresses")?, "id")?;
        for wallet in array(old, "addresses")? {
            let id = name(wallet, "id")?;
            let now = wallets.get(id).context("baseline wallet disappeared")?;
            ensure!(
                now["address"] == wallet["address"],
                "baseline wallet address changed"
            );
            old_wallets.insert(id, wallet);
        }
    }
    Ok(old_wallets)
}
fn validate_job_continuity(jobs: &BTreeMap<&str, &Value>, baseline: &Value) -> Result<()> {
    let old_jobs = index(array(&baseline["treasury_status"], "funding_jobs")?, "id")?;
    for (id, old) in &old_jobs {
        let job = jobs.get(id).context("baseline funding job disappeared")?;
        for field in ["wallet_id", "recipient", "pool_id", "pool_name"] {
            ensure!(
                job[field] == old[field],
                "baseline job binding changed: {field}"
            );
        }
    }
    Ok(())
}
fn validate_allocations(
    db: &Connection,
    pools: &BTreeMap<&str, &Value>,
    profiles: &serde_json::Map<String, Value>,
    old_wallets: &BTreeMap<&str, &Value>,
    jobs: &BTreeMap<&str, &Value>,
) -> Result<()> {
    for pool in pools.values() {
        let pool_name = name(pool, "name")?;
        ensure!(
            profiles
                .get(pool_name)
                .is_some_and(|p| p["mode"] == "zcash_rotation"),
            "managed configuration would omit or disable existing pool {pool_name}"
        );
        for wallet in array(pool, "addresses")? {
            if old_wallets.contains_key(name(wallet, "id")?) {
                continue;
            }
            let job = jobs
                .values()
                .find(|j| j["wallet_id"] == wallet["id"])
                .context("wallet has no funding job")?;
            ensure!(
                job["recipient"] == wallet["address"] && job["pool_id"] == pool["id"],
                "wallet/job binding differs"
            );
            let known: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM funding_permits WHERE job=?1 AND pool=?2)",
                params![name(job, "id")?, pool_name],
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
    jobs: &BTreeMap<&str, &Value>,
    current: &Value,
    existing_funds_only: bool,
) -> Result<()> {
    // A fresh run cannot adopt another run's funding authority. A known, wholly
    // unprepared refill can remain paused in a zero-funding run, or outside the
    // selected pool scope. Its permit stays owned and charged to the old run.
    for (id, job) in jobs {
        if job["complete"]
            .as_bool()
            .context("funding completion missing")?
        {
            continue;
        }
        let owned: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM funding_permits WHERE run=?1 AND job=?2 AND pool=?3)",
            params![guard.session.binding.run, id, name(job, "pool_name")?],
            |r| r.get(0),
        )?;
        let outside_scope = !array(&manifest["start"], "pools")?
            .iter()
            .any(|pool| pool == &job["pool_name"]);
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
fn validate_pending_sources(db: &Connection, run: &str, current: &Value) -> Result<()> {
    for operation in array(current, "pending_source_operations")? {
        let owned: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM funding_source_attempts s JOIN funding_permits p ON p.job=s.job WHERE p.run=?1 AND s.operation=?2 AND s.released=0)", params![run,operation.as_str().context("invalid pending operation")?], |r| r.get(0))?;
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
    pools: &BTreeMap<&str, &Value>,
    jobs: &BTreeMap<&str, &Value>,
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
        let pool = pools.values().find(|p| p["name"] == *selected);
        if treasury_only {
            ensure!(
                resumed || pool.is_none(),
                "treasury-only start already has selected allocations"
            );
        } else {
            let pool = pool.context("selected funded pool missing; bootstrap must be explicit")?;
            ensure!(
                pool["serving_ready"] == true
                    && (existing_funds_only
                        || pool["inventory_ready"] == true
                        || pending_refills(pool, jobs)?),
                "selected pool lacks required funded capacity"
            );
            ensure!(
                array(pool, "addresses")?
                    .iter()
                    .any(|w| matches!(w["role"].as_str(), Some("ACTIVE" | "RETAINED" | "READY"))),
                "funded start needs an eligible payer; repair must be explicit"
            );
        }
    }
    Ok(())
}

// For a selected pool with funding authority, validate_incomplete_jobs
// already requires this run's permit for each incomplete job.
fn pending_refills(pool: &Value, jobs: &BTreeMap<&str, &Value>) -> Result<bool> {
    if pool["enabled"] != true || pool["inventory_ready"] != false {
        return Ok(false);
    }
    let mut pending = false;
    for claim in array(pool, "reserve_claims")? {
        match (
            claim["enabled"].as_bool(),
            claim["destination_ready"].as_bool(),
        ) {
            (Some(false), _) | (Some(true), Some(true)) => continue,
            (Some(true), Some(false)) => {}
            _ => return Ok(false),
        }
        let wallet_id = name(claim, "wallet_id")?;
        let Some(wallet) = array(pool, "addresses")?
            .iter()
            .find(|w| w["id"] == wallet_id && w["role"] == "ALLOCATED")
        else {
            return Ok(false);
        };
        let Some(job) = jobs.values().find(|j| {
            j["pool_id"] == pool["id"]
                && j["pool_name"] == pool["name"]
                && j["wallet_id"] == wallet_id
                && j["recipient"] == wallet["address"]
        }) else {
            return Ok(false);
        };
        if !qualification::lifecycle::parse_job(job)?.is_pending() {
            return Ok(false);
        }
        pending = true;
    }
    Ok(pending)
}

fn bootstrap_claims<'a>(
    profiles: &'a serde_json::Map<String, Value>,
    pools: &BTreeMap<&str, &Value>,
) -> Result<Vec<(&'a str, i64)>> {
    let mut bootstrap = Vec::new();
    for (pool_name, profile) in profiles {
        if profile["mode"] == "zcash_rotation"
            && !pools.values().any(|pool| pool["name"] == *pool_name)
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

fn retained_unprepared_job(db: &Connection, job: &Value, current: &Value) -> Result<bool> {
    let Ok(status) = crate::qualification::lifecycle::parse_job(job) else {
        return Ok(false);
    };
    if !status.is_pre_preparation() {
        return Ok(false);
    }
    let known: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM funding_permits p JOIN runs r ON r.id=p.run WHERE p.job=?1 AND p.pool=?2)",
        params![name(job, "id")?, name(job, "pool_name")?],
        |r| r.get(0),
    )?;
    let archived = array(current, "unprepared_archives")?;
    let unprepared = !array(current, "source_preparations")?
        .iter()
        .any(|source| source["job_id"] == job["id"] && !archived.contains(&source["operation_id"]));
    let bound = array(&current["treasury_status"], "pools")?
        .iter()
        .any(|pool| {
            pool["id"] == job["pool_id"]
                && pool["name"] == job["pool_name"]
                && pool["addresses"].as_array().is_some_and(|wallets| {
                    wallets.iter().any(|wallet| {
                        wallet["id"] == job["wallet_id"]
                            && wallet["address"] == job["recipient"]
                            && wallet["role"] == "ALLOCATED"
                    })
                })
        });
    Ok(known && bound && unprepared)
}
fn validate_source(db: &Connection, old: &Value, current: &Value) -> Result<()> {
    array(old, "unprepared_archives")?;
    array(current, "unprepared_archives")?;
    let before = index(array(old, "source_preparations")?, "operation_id")?;
    let after = index(array(current, "source_preparations")?, "operation_id")?;
    let old_ops = index(
        array(&old["lifecycle"], "source_operations")?,
        "operation_id",
    )?;
    let operations = index(
        array(&current["lifecycle"], "source_operations")?,
        "operation_id",
    )?;
    for (id, prior) in &before {
        ensure!(
            after.get(id).is_some_and(|now| now["preparation_sha256"]
                == prior["preparation_sha256"]
                && now["job_id"] == prior["job_id"]
                && now["pool_name"] == prior["pool_name"]
                && (prior["prepared_record_sha256"].is_null()
                    || now["prepared_record_sha256"] == prior["prepared_record_sha256"])),
            "accepted source preparation changed or disappeared"
        );
    }
    for (id, prior) in old_ops {
        let now = operations
            .get(id)
            .context("prepared source operation disappeared")?;
        ensure!(
            now["facts"] == prior["facts"]
                && now["prepared_record_sha256"] == prior["prepared_record_sha256"],
            "prepared source facts or bytes changed"
        );
    }
    for (id, operation) in operations {
        let entry = after
            .get(id)
            .context("prepared source lacks accepted ownership")?;
        let raw = name(operation, "prepared_record_sha256")?;
        ensure!(
            raw.len() == 64
                && raw.bytes().all(|b| b.is_ascii_hexdigit())
                && entry["prepared_record_sha256"] == raw,
            "prepared record digest mismatch"
        );
    }
    for (id, entry) in after {
        let digest = name(entry, "preparation_sha256")?;
        ensure!(
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid preparation digest"
        );
        if before.contains_key(id) {
            continue;
        }
        let (job, pool): (String,String) = db.query_row("SELECT s.job,p.pool FROM funding_source_attempts s JOIN funding_permits p ON p.job=s.job WHERE s.operation=?1 AND s.released=0", [id], |r| Ok((r.get(0)?,r.get(1)?))).context("source preparation outside registry baseline/permits")?;
        ensure!(
            array(&current["treasury_status"], "funding_jobs")?
                .iter()
                .any(|j| j["id"] == job
                    && j["pool_name"] == pool
                    && entry["job_id"] == job
                    && entry["pool_name"] == pool),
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

fn payment_history(
    db: &Connection,
    run: &str,
    needed: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, (Option<String>, Value)>> {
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
            if owner.as_deref() == Some(run) {
                let payment: qualification::events::ApplicationPayment =
                    qualification::events::decode_object(&event)?;
                ensure!(
                    payment.stage == "signed_admission_pending"
                        && payment.admission_evidence_version == 2,
                    "invalid current payment admission"
                );
                payment.validate_admission_balance()?;
            }
            let id = id.to_owned();
            let mut event = event;
            let fields = event.as_object_mut().context("expected a payment object")?;
            fields.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "case"
                        | "wallet"
                        | "pool"
                        | "generation"
                        | "amount"
                        | "address"
                        | "requirements_hash"
                )
            });
            ensure!(
                admissions.insert(id, (owner, event)).is_none(),
                "duplicate payment attempt correlation"
            );
        }
    }
    Ok(admissions)
}

fn validate_payments(db: &Connection, run: &str, old: &Value, current: &Value) -> Result<()> {
    let before = index(array(old, "payment_attempts")?, "id")?;
    let after = index(array(current, "payment_attempts")?, "id")?;
    for (id, prior) in &before {
        let now = after
            .get(id)
            .context("baseline signed payment attempt disappeared")?;
        for field in ["pool", "wallet", "generation", "amount"] {
            ensure!(
                now[field] == prior[field],
                "baseline payment attempt changed"
            );
        }
    }
    let mut after = after;
    after.retain(|id, attempt| !before.contains_key(id) || attempt["state"] != "RESOLVED");
    if after.is_empty() {
        return Ok(());
    }
    let mut admissions = payment_history(db, run, |id| after.contains_key(id))?;
    let resolutions = if admissions
        .values()
        .any(|(owner, _)| owner.as_deref() != Some(run))
    {
        index(array(current, "payment_resolutions")?, "attempt_id")?
    } else {
        BTreeMap::new()
    };
    let mut observations = BTreeMap::new();
    for (&id, &attempt) in &after {
        let (owner,event)=admissions.remove(id).context("payment liability requires correlated application evidence or reconciliation before a fresh run")?;
        let owner = owner.context("missing payment run")?;
        if owner != run {
            ensure!(
                attempt["state"] == "RESOLVED",
                "pending payment belongs to another run"
            );
            let settlements = observations
                .entry(owner.clone())
                .or_insert_with(BTreeMap::new);
            if settlements.is_empty() {
                qualification::events::visit(
                    db,
                    &owner,
                    "payment_observed",
                    |_, _, observation: qualification::archive::Settlement| {
                        for row in observation
                            .attempts
                            .into_iter()
                            .filter(|row| after.contains_key(row.attempt_id.as_str()))
                        {
                            ensure!(
                                settlements
                                    .insert(
                                        row.attempt_id,
                                        (observation.case.clone(), row.resolution)
                                    )
                                    .is_none(),
                                "duplicate canonical attempt observation"
                            );
                        }
                        Ok(())
                    },
                )?;
            }
            validate_prior_payment(db, &owner, id, attempt, &resolutions, &event, settlements)?;
            continue;
        }
        for field in ["pool", "wallet", "generation", "amount"] {
            ensure!(
                event[field] == attempt[field],
                "payment correlation differs from treasury attempt"
            );
        }
        let dispatched: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM cases WHERE run=?1 AND id=?2 AND execution NOT IN ('UNATTEMPTED','SKIPPED_TARGET_REACHED'))", params![run,name(&event,"case")?], |r| r.get(0))?;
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
    attempt: &Value,
    resolutions: &BTreeMap<&str, &Value>,
    event: &Value,
    observations: &BTreeMap<String, (String, Value)>,
) -> Result<()> {
    let resolution = resolutions
        .get(id)
        .context("earlier payment lacks canonical resolution")?;
    let outcome = name(resolution, "outcome")?;
    ensure!(
        matches!(outcome, "USED" | "EXPIRED_UNUSED")
            && resolution["height"].as_u64().is_some()
            && resolution["block_time"].as_u64().is_some(),
        "earlier payment resolution is unclassified or malformed"
    );
    let _: alloy_primitives::B256 = name(resolution, "hash")?.parse()?;
    for field in [
        "pool",
        "wallet",
        "generation",
        "amount",
        "requirements_hash",
    ] {
        ensure!(
            !attempt[field].is_null() && event[field] == attempt[field],
            "earlier payment correlation differs from journal: {field}"
        );
    }
    let payer: alloy_primitives::Address = name(attempt, "payer")?.parse()?;
    ensure!(
        name(event, "address")?.parse::<alloy_primitives::Address>()? == payer,
        "earlier payment payer differs from journal"
    );
    let case = name(event, "case")?;
    let reserved: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM cases WHERE run=?1 AND id=?2 AND execution NOT IN ('UNATTEMPTED','SKIPPED_TARGET_REACHED') AND reservation>0 AND settlement IN ('USED','EXPIRED_UNUSED'))", params![prior_run,case],|r| r.get(0))?;
    ensure!(
        reserved,
        "earlier payment needs its original charged case and matching observed settlement; reconcile that run first"
    );
    ensure!(
        observations
            .get(id)
            .is_some_and(|(owner, value)| owner == case && value == *resolution),
        "earlier attempt needs exactly one original canonical observation"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn fixture() -> (tempfile::TempDir, RegistryPermits, Connection, Value) {
        let (dir, guard, db) = super::super::tests::fixture();
        let state = json!({
            "treasury_status": {"treasury_id":"treasury","snapshot_revision":1,
                "pools":[{"id":"p","name":"pool","serving_ready":true,"inventory_ready":true,"addresses":[
                    {"id":"a","address":"0xa","role":"ACTIVE"},
                    {"id":"b","address":"0xb","role":"READY"}]}],
                "funding_jobs":[
                    {"id":"ja","pool_id":"p","pool_name":"pool","wallet_id":"a","recipient":"0xa","complete":true},
                    {"id":"jb","pool_id":"p","pool_name":"pool","wallet_id":"b","recipient":"0xb","complete":true}]
            },
            "payment_attempts":[],"source_preparations":[], "lifecycle":{"source_operations":[]},
            "pending_source_operations":[],"unprepared_archives":[]
        });
        db.execute_batch("ALTER TABLE identity ADD COLUMN baseline TEXT; ALTER TABLE identity ADD COLUMN baseline_hash TEXT;").unwrap();
        baseline(&db, &state);
        db.execute(
            "UPDATE runs SET manifest=json_set(manifest,'$.start.mode','funded_pools')",
            [],
        )
        .unwrap();
        (dir, guard, db, state)
    }
    fn baseline(db: &Connection, state: &Value) {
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
        current["treasury_status"]["funding_jobs"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":job,"pool_name":"pool","operation_id":"replacement"}));
        current["source_preparations"] = json!([{"operation_id":"expired","prepared_record_sha256":"c".repeat(64),"job_id":job,"pool_name":"pool","preparation_sha256":"a".repeat(64)}, {"operation_id":"replacement","job_id":job,"pool_name":"pool","preparation_sha256":"b".repeat(64)}]);
        current["lifecycle"]["source_operations"] = json!([{"operation_id":"expired","submission":"EXPIRED","facts":{"amount_zatoshis":20,"fee_zatoshis":11},"prepared_record_sha256":"c".repeat(64)}]);
        // Actual accepted costs come from Store facts, independently of the
        // first proposal (30) recorded before a failed acceptance/retry.
        validate_source(&db, &before, &current).unwrap();
        let accepted = current.clone();
        validate_source(&db, &accepted, &current).unwrap();
        current["source_preparations"][0]["preparation_sha256"] = json!("d".repeat(64));
        assert!(validate_source(&db, &accepted, &current).is_err());
        current = accepted.clone();
        current["source_preparations"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        assert!(validate_source(&db, &accepted, &current).is_err());
        current = accepted.clone();
        current["source_preparations"][0]["job_id"] = json!("other");
        assert!(validate_source(&db, &before, &current).is_err());
        current = accepted.clone();
        current["lifecycle"]["source_operations"][0]["facts"]["amount_zatoshis"] = json!(21);
        assert!(validate_source(&db, &accepted, &current).is_err());
        current = accepted;
        current["source_preparations"][1]["operation_id"] = json!("unknown");
        assert!(validate_source(&db, &before, &current).is_err());
    }
    #[test]
    fn funded_start_accepts_ready_only_bootstrap_but_not_unfunded_roles() {
        let (_dir, guard, db, mut state) = fixture();
        state["treasury_status"]["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        state["treasury_status"]["funding_jobs"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        baseline(&db, &state);
        guard.validate_state(&state).unwrap();
        for role in ["ALLOCATED", "RETIRED"] {
            state["treasury_status"]["pools"][0]["addresses"][0]["role"] = json!(role);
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
        db.execute("INSERT INTO funding_permits(intent,run,pool,job,at) VALUES('prior_intent','previous','pool','jc',0)", []).unwrap();
        state["treasury_status"]["pools"][0]["addresses"][1]["role"] = json!("RETIRED");
        state["treasury_status"]["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"c","address":"0xc","role":"ALLOCATED"}));
        state["treasury_status"]["funding_jobs"].as_array_mut().unwrap().push(
            json!({"id":"jc","pool_id":"p","pool_name":"pool","wallet_id":"c","recipient":"0xc","complete":false,"quoted":true,"source_status":null,"credit_recorded":false,"provider_outcome":null,"timed_out":false}));
        assert!(
            guard.validate_state(&state).is_err(),
            "positive funding cannot adopt another run's job"
        );
        db.execute("UPDATE runs SET manifest=json_set(manifest,'$.limits.new_funding_jobs',0,'$.limits.total_test_budget_usdc','0') WHERE id!='previous'", []).unwrap();
        guard.validate_state(&state).unwrap();
        let mut factual = state.clone();
        factual["treasury_status"]["funding_jobs"][2] = json!({
            "id": "jc", "pool_id": "p", "pool_name": "pool", "wallet_id": "c",
            "recipient": "0xc", "quoted": true, "source_status": null,
            "credit_recorded": false, "complete": false, "provider_outcome": null,
            "timed_out": false, "last_error": "qualification_funding_denied; paused"
        });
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
        for (field, value) in [
            ("source_status", json!("PREPARING")),
            ("source_status", json!("PREPARED")),
            ("source_status", json!("BROADCAST")),
            ("timed_out", json!(true)),
            ("provider_outcome", json!("FAILED")),
            ("credit_recorded", json!(true)),
            ("quoted", Value::Null),
        ] {
            let mut changed = state.clone();
            changed["treasury_status"]["funding_jobs"][2][field] = value;
            assert!(guard.validate_state(&changed).is_err(), "{field}");
        }
        for (field, value) in [
            ("recipient", "different"),
            ("pool_id", "other"),
            ("pool_name", "other"),
            ("wallet_id", "a"),
        ] {
            let mut changed = state.clone();
            changed["treasury_status"]["funding_jobs"][2][field] = json!(value);
            assert!(guard.validate_state(&changed).is_err(), "{field}");
        }
        let mut changed = state.clone();
        changed["pending_source_operations"] = json!(["unexplained"]);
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
        state["source_preparations"] = json!([{"operation_id":"op","job_id":"jc","pool_name":"pool","preparation_sha256":"a".repeat(64)}]);
        assert!(guard.validate_state(&state).is_err());
        // The same boundary covers an archived signed/resolved predecessor.
        state["treasury_status"]["funding_jobs"][2]["operation_id"] = json!("replacement");
        state["lifecycle"]["source_operations"] = json!([{"operation_id":"op","submission":"RESOLVED","facts":{"amount_zatoshis":90,"fee_zatoshis":11},"prepared_record_sha256":"b".repeat(64)}]);
        assert!(guard.validate_state(&state).is_err());
        // Exclusive reconstruction can positively close an unpublished intent;
        // the surviving digest then supplies history, not a source liability.
        state["lifecycle"]["source_operations"] = json!([]);
        state["unprepared_archives"] = json!(["op"]);
        guard.validate_state(&state).unwrap();
        assert_eq!(permit_rows(&db), original_permits);
        assert!(guard.check_preparation("treasury", "jc").is_err());
        state["source_preparations"] = json!([]);
        state["unprepared_archives"] = json!([]);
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
        state["source_preparations"] = json!([]);
        state["lifecycle"] = json!({"source_operations":[]});
        state["treasury_status"]["pools"]
            .as_array_mut()
            .unwrap()
            .push(json!({
            "id":"q","name":"other","serving_ready":true,"inventory_ready":true,"addresses":[
                {"id":"x","address":"0xx","role":"ACTIVE"},
                {"id":"y","address":"0xy","role":"READY"}]}));
        baseline(&db, &state);
        db.execute(
            "INSERT INTO runs(id,manifest) SELECT 'previous',manifest FROM runs LIMIT 1",
            [],
        )
        .unwrap();
        db.execute("UPDATE runs SET manifest=json_set(manifest,'$.start.pools',json('[\"other\"]')) WHERE id!='previous'", []).unwrap();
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
        db.execute("INSERT INTO funding_permits(intent,run,pool,job,at) VALUES('prior_intent','previous','pool','jc',0)", []).unwrap();
        state["treasury_status"]["pools"][0]["addresses"][1]["role"] = json!("RETIRED");
        state["treasury_status"]["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"c","address":"0xc","role":"ALLOCATED"}));
        state["treasury_status"]["funding_jobs"].as_array_mut().unwrap().push(json!({"id":"jc","pool_id":"p","pool_name":"pool","wallet_id":"c","recipient":"0xc","complete":false,"quoted":true,"source_status":null,"credit_recorded":false,"provider_outcome":null,"timed_out":false}));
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
        state["treasury_status"]["funding_jobs"][2]["source_status"] = json!("PREPARED");
        assert!(guard.validate_state(&state).is_err());
        state["treasury_status"]["funding_jobs"][2]["source_status"] = Value::Null;
        db.execute("INSERT INTO funding_source_attempts(operation,job,input_zatoshis) VALUES('old_operation','jc',100)", []).unwrap();
        guard.validate_state(&state).unwrap();
        assert!(guard.check_preparation("treasury", "jc").is_err());
        state["source_preparations"] = json!([{"operation_id":"old_operation","job_id":"jc","pool_name":"pool","preparation_sha256":"a".repeat(64)}]);
        assert!(guard.validate_state(&state).is_err());
    }

    #[test]
    fn all_missing_pools_reserve_atomically_before_first_allocation_and_reuse_after_restart() {
        let (_dir, mut guard, db, mut state) = fixture();
        state["treasury_status"]["pools"] = json!([]);
        state["treasury_status"]["funding_jobs"] = json!([]);
        baseline(&db, &state);
        db.execute(r#"UPDATE runs SET manifest=json_set(manifest,'$.start.mode','treasury_only','$.start.pools',json('["pool","second"]'))"#, []).unwrap();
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
                0 => {
                    changed["treasury_status"]["pools"][0]["addresses"][0]["address"] =
                        json!("different")
                }
                1 => changed["treasury_status"]["pools"] = json!([]),
                2 => changed["treasury_status"]["funding_jobs"][0]["complete"] = Value::Null,
                3 => changed["pending_source_operations"] = json!(["unknown"]),
                4 => {
                    changed["source_preparations"] =
                        json!([{"operation_id":"unknown","preparation_sha256":"a".repeat(64)}])
                }
                5 => {
                    changed["payment_attempts"] =
                        json!([{"id":"unknown","state":"POSSIBLY_SUBMITTED"}])
                }
                6 => changed["treasury_status"]["snapshot_revision"] = json!(0),
                _ => changed["treasury_status"]["pools"][0]["inventory_ready"] = json!(false),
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
        for field in ["source_preparations", "unprepared_archives"] {
            let mut missing = state.clone();
            missing.as_object_mut().unwrap().remove(field);
            for (old, current) in [(&state, &missing), (&missing, &state), (&missing, &missing)] {
                baseline(&db, old);
                assert!(guard.validate_state(current).is_err());
                assert_eq!(permit_rows(&db), original);
            }
        }
    }
    #[test]
    fn funded_restart_requires_this_runs_pending_reserve_and_an_eligible_payer() {
        let (_dir, first, db, mut state) = fixture();
        first.validate_state(&state).unwrap();
        let pool = &mut state["treasury_status"]["pools"][0];
        pool["enabled"] = json!(true);
        pool["inventory_ready"] = json!(false);
        pool["addresses"][0]["role"] = json!("RETAINED");
        pool["addresses"][1]["role"] = json!("ACTIVE");
        pool["reserve_claims"] = json!([{
            "slot":"small","enabled":true,"generation":1,"wallet_id":null,"destination_ready":false
        }]);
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

        let pool = &mut state["treasury_status"]["pools"][0];
        pool["addresses"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"c","address":"0xc","role":"ALLOCATED"}));
        pool["reserve_claims"][0]["wallet_id"] = json!("c");
        state["treasury_status"]["funding_jobs"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id":job,"pool_id":"p","pool_name":"pool","wallet_id":"c","recipient":"0xc",
                "complete":false,"quoted":true,"source_status":null,"credit_recorded":false,
                "provider_outcome":null,"timed_out":false
            }));
        second.validate_state(&state).unwrap();
        second.check_preparation("treasury", &job).unwrap();
        for change in 0..7 {
            let mut changed = state.clone();
            let pool = &mut changed["treasury_status"]["pools"][0];
            match change {
                0 => pool["serving_ready"] = json!(false),
                1 => {
                    pool["addresses"][0]["role"] = json!("RETIRED");
                    pool["addresses"][1]["role"] = json!("RETIRED");
                }
                2 => pool["reserve_claims"][0]["wallet_id"] = json!("a"),
                3 => changed["treasury_status"]["funding_jobs"][2]["complete"] = json!(true),
                4 => changed["treasury_status"]["funding_jobs"][2]["timed_out"] = json!(true),
                5 => pool["reserve_claims"].as_array_mut().unwrap().push(json!({
                    "slot":"large","enabled":true,"generation":0,"wallet_id":null,"destination_ready":false
                })),
                _ => {
                    changed["payment_attempts"] =
                        json!([{"id":"unowned","state":"POSSIBLY_SUBMITTED"}])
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
        state["treasury_status"]["pools"][0]["addresses"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"c","address":"0xc","role":"ALLOCATED"}));
        state["treasury_status"]["funding_jobs"].as_array_mut().unwrap().push(json!({"id":job,"pool_id":"p","pool_name":"pool","wallet_id":"c","recipient":"0xc","complete":false,"quoted":false,"source_status":null,"credit_recorded":false,"provider_outcome":null,"timed_out":false}));
        guard.validate_state(&state).unwrap();
        state["treasury_status"]["pools"][0]["name"] = json!("other");
        assert!(guard.validate_state(&state).is_err());
        // A signed source attempt remains attributed to this run on restart.
        state["treasury_status"]["pools"][0]["name"] = json!("pool");
        guard
            .reserve_preparation("treasury", &job, "operation", 100)
            .unwrap();
        state["source_preparations"] = json!([{"operation_id":"operation","job_id":job,"pool_name":"pool","preparation_sha256":"a".repeat(64)}]);
        state["pending_source_operations"] = json!(["operation"]);
        guard.validate_state(&state).unwrap();
        state["source_preparations"][0]["operation_id"] = json!("unowned");
        assert!(guard.validate_state(&state).is_err());
        state["source_preparations"][0]["operation_id"] = json!("operation");
        db.execute(
            "UPDATE funding_source_attempts SET released=1 WHERE operation='operation'",
            [],
        )
        .unwrap();
        state["pending_source_operations"] = json!([]);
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
        let attempt = json!({"id":"attempt","pool":"p","wallet":"a","generation":0,"amount":"1","state":"POSSIBLY_SUBMITTED"});
        state["payment_attempts"] = json!([attempt]);
        assert!(guard.validate_state(&state).is_err());
        let event = current_payment();
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('run','application_payment',?1,0)",
            [event.to_string()],
        )
        .unwrap();
        guard.validate_state(&state).unwrap();
        db.execute("UPDATE events SET detail=json_set(detail,'$.unknown',1) WHERE kind='application_payment'",[]).unwrap();
        assert!(guard.validate_state(&state).is_err());
        db.execute(
            "UPDATE events SET detail=?1 WHERE kind='application_payment'",
            [event.to_string()],
        )
        .unwrap();
        state["payment_attempts"][0]["amount"] = json!("2");
        assert!(guard.validate_state(&state).is_err());
        state["payment_attempts"][0]["amount"] = json!("1");
        db.execute("UPDATE cases SET execution='UNATTEMPTED'", [])
            .unwrap();
        assert!(guard.validate_state(&state).is_err());
    }
    #[test]
    fn resolved_previous_run_payments_keep_original_charges_and_allow_fresh_runs() {
        let (_dir, guard, db, mut state) = fixture();
        db.execute_batch("ALTER TABLE cases ADD COLUMN reservation INTEGER; ALTER TABLE cases ADD COLUMN settlement TEXT; INSERT INTO cases(run,id,execution,reservation,settlement) VALUES('previous','paid','COMPLETED',20000,'USED');").unwrap();
        let payer = format!("0x{:040x}", 1);
        let attempt = json!({"id":"attempt","pool":"p","wallet":"a","generation":0,"amount":"7","requirements_hash":"hash","payer":payer,"state":"RESOLVED"});
        let event = json!({"attempt_id":"attempt","case":"paid","pool":"p","wallet":"a","generation":0,"amount":"7","requirements_hash":"hash","address":payer});
        state["payment_attempts"] = json!([attempt]);
        state["payment_resolutions"] = json!([{"attempt_id":"attempt","outcome":"USED","height":100,"block_time":1000,"hash":format!("0x{:064x}",1)}]);
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('previous','application_payment',?1,0)",
            [event.to_string()],
        )
        .unwrap();
        assert!(
            guard.validate_state(&state).is_err(),
            "aggregate settlement is not an original canonical observation"
        );
        let observation = |state: &Value| json!({"case":"paid","attempts":state["payment_resolutions"].as_array().unwrap().iter().map(|r|json!({"attempt_id":r["attempt_id"],"resolution":r})).collect::<Vec<_>>()});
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
        db.execute("DELETE FROM events WHERE rowid=(SELECT MAX(rowid) FROM events WHERE kind='payment_observed')", []).unwrap();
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
        for (field, value) in [
            ("state", json!("POSSIBLY_SUBMITTED")),
            ("amount", json!("8")),
            ("requirements_hash", json!("changed")),
            ("payer", json!(format!("0x{:040x}", 2))),
        ] {
            let mut wrong = state.clone();
            wrong["payment_attempts"][0][field] = value;
            assert!(guard.validate_state(&wrong).is_err(), "{field}");
        }
        let mut unknown = state.clone();
        unknown["payment_resolutions"] = json!([]);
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
        state["payment_resolutions"][0]["outcome"] = json!("EXPIRED_UNUSED");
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
        let mut b = state["payment_attempts"][0].clone();
        b["id"] = json!("attempt-b");
        state["payment_attempts"].as_array_mut().unwrap().push(b);
        let mut b_event = event.clone();
        b_event["attempt_id"] = json!("attempt-b");
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('previous','application_payment',?1,0)",
            [b_event.to_string()],
        )
        .unwrap();
        let mut b_resolution = state["payment_resolutions"][0].clone();
        b_resolution["attempt_id"] = json!("attempt-b");
        b_resolution["outcome"] = json!("USED");
        state["payment_resolutions"]
            .as_array_mut()
            .unwrap()
            .push(b_resolution);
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
        state["payment_attempts"] = json!([{"id":"attempt","pool":"p","wallet":"a","generation":0,"amount":"1","state":"POSSIBLY_SUBMITTED"}]);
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
                0 | 1 => {
                    let key = if change == 0 { "pools" } else { "funding_jobs" };
                    let duplicate = current["treasury_status"][key][0].clone();
                    current["treasury_status"][key]
                        .as_array_mut()
                        .unwrap()
                        .push(duplicate);
                }
                2 | 3 => {
                    let mut old = state.clone();
                    let key = if change == 2 { "pools" } else { "funding_jobs" };
                    let duplicate = old["treasury_status"][key][0].clone();
                    old["treasury_status"][key]
                        .as_array_mut()
                        .unwrap()
                        .push(duplicate);
                    baseline(&db, &old);
                }
                4 => {
                    current["treasury_status"]["pools"][0]["addresses"]
                        .as_array_mut()
                        .unwrap()
                        .remove(0);
                }
                5 => {
                    current["treasury_status"]["funding_jobs"]
                        .as_array_mut()
                        .unwrap()
                        .remove(0);
                }
                n => {
                    let field = ["wallet_id", "recipient", "pool_id", "pool_name"][n - 6];
                    current["treasury_status"]["funding_jobs"][0][field] = json!("changed");
                }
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
    ) -> (tempfile::TempDir, RegistryPermits, Connection, Value) {
        let (dir, mut guard, db, mut state) = fixture();
        state["treasury_status"]["pools"] = json!([]);
        state["treasury_status"]["funding_jobs"] = json!([]);
        baseline(&db, &state);
        db.execute(r#"UPDATE runs SET manifest=json_set(manifest,'$.start.mode','treasury_only','$.start.pools',json('["pool","second"]'))"#, []).unwrap();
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
