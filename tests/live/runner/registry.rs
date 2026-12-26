//! No network or signing. Reservations survive errors, cancellations and restarts.
use super::{
    events, files,
    manifest::{Manifest, identifier, usdc as atomic_usdc},
    planner::Plan,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::File,
    path::{Path, PathBuf},
};
use x402_treazury::config_io::parse_json;
use x402_treazury::private_fs::sqlite::{self, ParentPolicy::*};
use x402_treazury::qualification::{Binding, document_column, row_document};
#[path = "registry_accounting.rs"]
mod accounting;
#[path = "registry_application.rs"]
mod application;
#[path = "registry_baseline.rs"]
mod baseline;
/// Dispatch has ended. Only COMPLETED carries a semantic verdict.
pub(crate) fn dispatch_finished(state: &str) -> bool {
    matches!(state, "COMPLETED" | "TRANSPORT_UNCERTAIN" | "RESPONSE_SAVED")
}

#[path = "registry_cases.rs"]
mod cases;
#[path = "registry_debits.rs"]
mod debits;
#[path = "registry_lifecycle.rs"]
mod lifecycle;
#[path = "registry_observation.rs"]
mod observation;
#[path = "registry_decisions.rs"]
pub(crate) mod decisions;
#[path = "registry_projection.rs"]
pub(crate) mod projection;
#[path = "registry_settlement.rs"]
mod settlement;
#[cfg(test)]
pub use cases::Outcome;
pub(crate) use cases::Reservation;
#[cfg(test)]
pub(crate) use settlement::outcomes;
pub(crate) use debits::VerifiedPayments;
pub(crate) use debits::by_attempt;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Authorization {
    pub version: u32,
    pub id: String,
    pub treasury_id: String,
    pub cumulative_test_budget_usdc: String,
    pub cumulative_new_jobs: u32,
}
impl Authorization {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1 && identifier(&self.id),
            "invalid authorization version/id"
        );
        ensure!(
            !x402_treazury::config_io::treasury_id(&self.treasury_id)?.is_nil(),
            "nil treasury UUID"
        );
        usdc(&self.cumulative_test_budget_usdc)?;
        ensure!(
            self.cumulative_new_jobs <= 10000,
            "registry funding-job limit exceeds 10000"
        );
        Ok(())
    }
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pins {
    pub binary_sha256: String,
    pub cargo_lock_sha256: String,
    pub source_revision: String,
    pub source_dirty: bool,
    pub resolved_config: Value,
    /// M2 records configuration only. Catalog/schema qualification is required before execution.
    pub qualification: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalogs: Option<super::preparation::CatalogPins>,
}
impl Pins {
    fn validate(&self) -> Result<()> {
        for digest in [&self.binary_sha256, &self.cargo_lock_sha256] {
            ensure!(
                digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_hexdigit()),
                "invalid SHA256 pin"
            );
        }
        ensure!(
            !self.source_revision.is_empty() && self.source_revision.len() <= 128,
            "invalid source revision pin"
        );
        Ok(())
    }
}
pub struct Registry {
    db: Connection,
    // Close SQLite before removing any disposable snapshot, and keep ownership
    // until both have dropped.
    _snapshot: Option<x402_treazury::private_fs::TempDir>,
    _inspection: Option<files::Ownership>,
    _lock: files::Ownership,
    root: PathBuf,
}
const SCHEMA:&str = "
PRAGMA user_version=2;
CREATE TABLE identity(singleton INTEGER PRIMARY KEY CHECK(singleton=1),treasury TEXT NOT NULL,baseline TEXT NOT NULL,baseline_hash TEXT NOT NULL);
CREATE TABLE authorizations(seq INTEGER PRIMARY KEY,id TEXT UNIQUE NOT NULL,budget INTEGER NOT NULL CHECK(budget>=0),jobs INTEGER NOT NULL CHECK(jobs>=0),at INTEGER NOT NULL);
CREATE TABLE runs(id TEXT PRIMARY KEY,manifest TEXT NOT NULL,plan TEXT NOT NULL,authorization TEXT NOT NULL REFERENCES authorizations(id),at INTEGER NOT NULL);
CREATE TABLE pins(run TEXT NOT NULL REFERENCES runs(id),revision INTEGER NOT NULL,payload TEXT NOT NULL,digest TEXT NOT NULL,at INTEGER NOT NULL,PRIMARY KEY(run,revision));
CREATE TABLE cases(run TEXT NOT NULL REFERENCES runs(id),id TEXT NOT NULL,reservation INTEGER NOT NULL CHECK(reservation>=0),window_start INTEGER NOT NULL,window_end INTEGER NOT NULL,phase TEXT NOT NULL,execution TEXT NOT NULL DEFAULT 'UNATTEMPTED',semantic TEXT NOT NULL DEFAULT 'UNOBSERVED',settlement TEXT NOT NULL DEFAULT 'UNOBSERVED',result_hash TEXT,PRIMARY KEY(run,id));
CREATE TABLE batches(run TEXT NOT NULL REFERENCES runs(id),id TEXT NOT NULL,members TEXT NOT NULL,at INTEGER NOT NULL,PRIMARY KEY(run,id));
CREATE TABLE events(seq INTEGER PRIMARY KEY,run TEXT,kind TEXT NOT NULL,detail TEXT NOT NULL,at INTEGER NOT NULL);
";
impl Registry {
    pub fn authorize(state: &Path, auth: &Authorization, now: i64) -> Result<Self> {
        ensure!(now >= 0, "invalid registry timestamp");
        auth.validate()?;
        files::directory(state)?;
        let root = state.join("live-integration");
        if root.try_exists()? || root.is_symlink() {
            let mut registry = Self::open(state, false)?;
            let treasury_lock = files::lock(&state.join("owner.lock"))?;
            x402_treazury::rotation::store::status_owned(state,&treasury_lock,x402_treazury::rotation::store::ExpectedIdentity::MustMatch(&auth.treasury_id))?;
            registry.add_authorization(auth, now)?;
            return Ok(registry);
        }
        let (_treasury_lock, baseline) = baseline::capture(state, &auth.treasury_id)?;
        // Creation failure leaves evidence, never silently recreates/reset a registry.
        files::create_dir(&root)?;
        let root = root.canonicalize()?;
        files::create_file(&root.join("owner.lock"))?.sync_all()?;
        files::create_file(&root.join("registry.sqlite"))?.sync_all()?;
        let lock = files::lock(&root.join("owner.lock"))?;
        let mut db = sqlite::open_exclusive(&root.join("registry.sqlite"), StrictPrivateDir, &lock)?;
        db.busy_timeout(x402_treazury::qualification::REGISTRY_BUSY_TIMEOUT)?;
        db.execute_batch(
            "PRAGMA synchronous=FULL; PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=ON;",
        )?;
        let tx = db.transaction()?;
        tx.execute_batch(SCHEMA)?;
        tx.execute_batch(x402_treazury::qualification::funding::SCHEMA)?;
        let raw = bounded_json(&baseline)?;
        tx.execute(
            "INSERT INTO identity VALUES(1,?1,?2,?3)",
            params![auth.treasury_id, raw, files::hash(raw.as_bytes())],
        )?;
        tx.commit()?;
        let mut registry = Self {
            db,
            _snapshot: None,
            _inspection: None,
            _lock: lock,
            root,
        };
        registry.add_authorization(auth, now)?;
        File::open(&registry.root)?.sync_all()?;
        Ok(registry)
    }
    pub fn open(state: &Path, read_only: bool) -> Result<Self> {
        files::directory(state)?;
        let root = state.join("live-integration");
        files::directory(&root)?;
        // Bindings cross the child working-directory boundary; retain an absolute
        // registry location on both creation and reopen.
        let root = root.canonicalize()?;
        let lock = files::lock(&root.join("owner.lock"))?;
        // A child draining after supervisor loss no longer has an owner.lock
        // holder. Exclude it while relying on stopped database files.
        let inspection = files::Ownership::acquire(
            x402_treazury::private_fs::directory(&root)?,
            "qualification",
        )
        .context("a supervised application still has the registry open")?;
        let readonly = x402_treazury::qualification::open_readonly_registry(&root)?;
        let (db, snapshot) = if read_only {
            readonly
        } else {
            drop(readonly);
            let db = sqlite::open_exclusive(&root.join("registry.sqlite"), StrictPrivateDir, &lock)?;
            db.busy_timeout(x402_treazury::qualification::REGISTRY_BUSY_TIMEOUT)?;
            (db, None)
        };
        // Establish the drop order before any fallible checks, keeping the
        // exclusive directory lock through writable recovery and integrity checks.
        let mut registry = Self {
            db,
            _snapshot: snapshot,
            _inspection: Some(inspection),
            _lock: lock,
            root,
        };
        registry.db.execute_batch("PRAGMA foreign_keys=ON;")?;
        if !read_only {
            registry.db.execute_batch("PRAGMA synchronous=FULL; PRAGMA journal_mode=DELETE;")?;
            registry.db.execute_batch(x402_treazury::qualification::funding::SCHEMA)?;
        }
        let check: String = registry.db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(check == "ok", "integration registry integrity failure");
        if !read_only {
            registry._inspection = None;
        }
        Ok(registry)
    }
    fn add_authorization(&mut self, a: &Authorization, now: i64) -> Result<()> {
        ensure!(now >= 0, "invalid registry timestamp");
        a.validate()?;
        let tx = self.db.transaction()?;
        let treasury: String = tx.query_row("SELECT treasury FROM identity", [], |r| r.get(0))?;
        ensure!(treasury == a.treasury_id, "registry treasury mismatch");
        let consumed = x402_treazury::qualification::budget::used(&tx, None)?;
        ensure!(
            u64::try_from(usdc(&a.cumulative_test_budget_usdc)?)? >= consumed,
            "authorization cannot erase accepted test-budget charges"
        );
        let funding_jobs = funding_usage(&tx)?;
        ensure!(
            i64::from(a.cumulative_new_jobs) >= funding_jobs,
            "authorization cannot erase funding permits or orphan reservations"
        );
        tx.execute(
            "INSERT INTO authorizations(id,budget,jobs,at) VALUES(?1,?2,?3,?4)",
            params![
                a.id,
                usdc(&a.cumulative_test_budget_usdc)?,
                a.cumulative_new_jobs,
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO events(kind,detail,at) VALUES('authorization',?1,?2)",
            params![bounded_json(a)?, now],
        )?;
        tx.commit()?;
        Ok(())
    }
    #[cfg(test)]
    pub fn prepare(&mut self, plan: &Plan, pins: &Pins, now: i64) -> Result<()> {
        self.prepare_at(plan, pins, &tokio_util::sync::CancellationToken::new(), || Ok(now))
    }

    pub fn prepare_with_stop(
        &mut self, plan: &Plan, pins: &Pins,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        self.prepare_at(plan, pins, stop, crate::execution::now)
    }

    pub(crate) fn prepare_at(
        &mut self, plan: &Plan, pins: &Pins,
        stop: &tokio_util::sync::CancellationToken,
        clock: impl FnOnce() -> Result<i64>,
    ) -> Result<()> {
        pins.validate()?;
        let m = &plan.manifest;
        m.validate()?;
        let verified = super::planner::build(m, &pins.resolved_config)?;
        ensure!(
            bounded_json(&verified)? == bounded_json(plan)?,
            "plan and pinned configuration disagree"
        );
        ensure!(
            (pins.qualification == "configuration_only" && pins.catalogs.is_none())
                || (pins.qualification == "catalogs_prepared" && pins.catalogs.is_some()),
            "invalid catalog qualification state"
        );
        if let Some(catalogs) = &pins.catalogs {
            catalogs.verify(m, pins)?;
        }
        let tx = self.db.transaction()?;
        let treasury: String = tx.query_row("SELECT treasury FROM identity", [], |r| r.get(0))?;
        ensure!(treasury == m.treasury_id, "prepared run treasury mismatch");
        let (id, budget, jobs): (String, i64, u32) = tx.query_row(
            "SELECT id,budget,jobs FROM authorizations ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        ensure!(
            id == m.registry_authorization,
            "run must reference current explicit authorization"
        );
        ensure!(
            usdc(&m.limits.total_test_budget_usdc)? <= budget
                && m.limits.new_funding_jobs <= jobs,
            "run limits exceed cumulative authority"
        );
        let now = clock()?;
        ensure!(now >= 0, "invalid registry timestamp");
        ensure!(
            m.windows.iter().any(|w| w.not_after > now as u64),
            "all prepared execution windows have expired"
        );
        tx.execute(
            "INSERT INTO runs VALUES(?1,?2,?3,?4,?5)",
            params![
                m.run_id,
                bounded_json(m)?,
                bounded_json(plan)?,
                m.registry_authorization,
                now
            ],
        )?;
        insert_pins(&tx, &m.run_id, 1, pins, now)?;
        for p in &m.phases {
            let w = m
                .windows
                .iter()
                .find(|w| w.id == p.window)
                .context("unknown phase window")?;
            for id in &p.cases {
                let c = m
                    .cases
                    .iter()
                    .find(|c| &c.id == id)
                    .context("unknown case")?;
                tx.execute("INSERT INTO cases(run,id,reservation,window_start,window_end,phase) VALUES(?1,?2,?3,?4,?5,?6)",params![m.run_id,c.id,usdc(&c.reserve_usdc)?,i64::try_from(w.not_before)?,i64::try_from(w.not_after)?,p.id])?;
            }
        }
        tx.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES(?1,'prepared',?2,?3)",
            params![
                m.run_id,
                bounded_json(&events::Prepared {
                    qualification: pins.qualification.clone()
                })?,
                now
            ],
        )?;
        ensure!(!stop.is_cancelled(), "catalog preparation cancelled before commit");
        tx.commit()?;
        Ok(())
    }
    pub fn application_binding(
        &self,
        run: &str,
        session: &str,
        config_sha256: String,
        expires_at: i64,
    ) -> Result<x402_treazury::qualification::Binding> {
        ensure!(identifier(session), "invalid application session ID");
        let (pins, pin_digest) = self.pins_with_digest(run)?;
        let catalogs = pins.catalogs.context("catalog pins missing")?;
        ensure!(
            catalogs.files.get("deployment.toml") == Some(&config_sha256),
            "application configuration differs from preparation"
        );
        Ok(x402_treazury::qualification::Binding {
            version: 1,
            run: run.into(),
            session: session.into(),
            registry: self.root.join("registry.sqlite"),
            pin_digest,
            config_sha256,
            expires_at,
        })
    }
    pub fn require_unstarted(&self, run: &str) -> Result<()> {
        let started: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE run=?1 AND kind IN ('execution_started','application_session','application_claim')) OR EXISTS(SELECT 1 FROM cases WHERE run=?1 AND execution!='UNATTEMPTED')",
            [run], |r| r.get(0))?;
        ensure!(
            !started,
            "run already started or reserved; observation only; review untouched work under a new run within the same cumulative registry"
        );
        Ok(())
    }
    #[cfg(test)]
    pub fn begin_execution(&mut self,run:&str,now:i64)->Result<i64>{
        self.admit_execution(run,&tokio_util::sync::CancellationToken::new(),||Ok(now))
    }
    pub fn admit_execution(&mut self,run:&str,stop:&tokio_util::sync::CancellationToken,clock:impl FnOnce()->Result<i64>)->Result<i64>{
        let m = self.manifest(run)?;
        self.db.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS application_claim_once ON events(run,json_extract(detail,'$.case')) WHERE kind='application_claim';
        DROP INDEX IF EXISTS application_payment_case_once;
        CREATE UNIQUE INDEX IF NOT EXISTS application_payment_attempt_once ON events(run,json_extract(detail,'$.attempt_id')) WHERE kind='application_payment';")?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (auth, budget): (String, i64) = tx.query_row(
            "SELECT id,budget FROM authorizations ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(
            auth == m.registry_authorization,
            "run authority changed; execution refused"
        );
        let latest: i64 = tx.query_row(
            "SELECT COALESCE(MAX(at),0) FROM events WHERE run=?1",
            [run],
            |r| r.get(0),
        )?;
        let now=clock()?;
        ensure!(
            now >= latest,
            "wall clock moved backwards; execution refused"
        );
        let start: Option<i64> = tx.query_row(
            "SELECT MIN(at) FROM events WHERE run=?1 AND kind='execution_started'",
            [run],
            |r| r.get(0),
        )?;
        ensure!(start.is_none(), "run already started; observation only");
        // A previous run may have exhausted this authority since preparation.
        // Do not consume the single start or launch funding for an impossible run.
        if m.cases.iter().any(|case| !case.unsigned) {
            ensure!(
                x402_treazury::qualification::budget::used(&tx, None)? < budget.try_into()?,
                "paid run cannot start with an exhausted cumulative API budget"
            );
        }
        let start = now;
        let end = start
            .checked_add(i64::try_from(m.limits.run_seconds)?)
            .context("execution deadline overflow")?;
        ensure!(now < end, "run execution deadline expired");
        ensure!(!stop.is_cancelled(),"execution cancelled before admission");
        tx.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES(?1,?2,'{}',?3)",
            params![run, "execution_started", now],
        )?;
        tx.commit()?;
        Ok(end)
    }
    pub fn pins(&self, run: &str) -> Result<Pins> {
        Ok(self.pins_with_digest(run)?.0)
    }
    pub(crate) fn pins_with_digest(&self, run: &str) -> Result<(Pins, String)> {
        let (raw, digest): (String, String) = self.db.query_row(
            &format!("SELECT {},digest FROM pins WHERE run=?1 ORDER BY revision DESC LIMIT 1", document_column("payload")),
            [run],
            |r| Ok((row_document(r, 0)?, r.get(1)?)),
        )?;
        ensure!(files::hash(&raw) == digest, "registry pin digest mismatch");
        Ok((events::object(&raw)?, digest))
    }
    pub fn record_launch(&self, run: &str, binding: &Binding, funding: &Value, at: i64,
        (stop,deadline): (&tokio_util::sync::CancellationToken,tokio::time::Instant)) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        self.event(run, "application_session", &serde_json::to_value(binding)?, at)?;
        self.event(run, "funding_execution", funding, at)?;
        if stop.is_cancelled() || tokio::time::Instant::now() >= deadline {
            return Err(crate::execution::incomplete(
                "launch window closed before commit",
            ));
        }
        tx.commit()?;
        Ok(())
    }
    pub fn event(&self, run: &str, kind: &str, detail: &Value, now: i64) -> Result<()> {
        let raw=bounded_json(detail)?;
        let event=events::QualificationEvent::decode(kind,&raw)?;
        self.append(run,event.kind(),raw,now)
    }
    #[cfg(test)]
    pub fn seed_observation(&self,run:&str,kind:&str,detail:&Value,now:i64)->Result<()>{
        self.append(run,kind,bounded_json(detail)?,now)
    }
    fn append(&self,run:&str,kind:&str,raw:String,now:i64)->Result<()> {
        ensure!(now >= 0 && identifier(kind), "invalid registry event");
        self.db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES(?1,?2,?3,?4)",
            params![run, kind, raw, now],
        )?;
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn when_busy(&mut self, handler: fn(i32) -> bool) {
        self.db.busy_handler(Some(handler)).unwrap();
    }
    pub fn execution_state(&self, run: &str, id: &str) -> Result<String> {
        Ok(self.db.query_row(
            "SELECT execution FROM cases WHERE run=?1 AND id=?2",
            params![run, id],
            |r| r.get(0),
        )?)
    }
    pub fn manifest(&self, run: &str) -> Result<Manifest> {
        let raw = self.db.query_row::<String, _, _>(
            &format!("SELECT {} FROM runs WHERE id=?1", document_column("manifest")),
            [run],
            |r| row_document(r, 0),
        )?;
        Ok(x402_treazury::config_io::parse_json(raw.as_bytes())?)
    }
    /// Decode only retained observations. The stored bytes and pins stay intact;
    /// execution continues to use the strict current manifest reader above.
    pub(super) fn observed_manifest(&self, run: &str) -> Result<Manifest> {
        let raw: String =
            self.db
                .query_row(&format!("SELECT {} FROM runs WHERE id=?1", document_column("manifest")), [run], |r| row_document(r, 0))?;
        events::archive_manifest(&raw)
    }
    pub fn report(&self, run: Option<&str>, now: i64) -> Result<Value> {
        self.check_report_bounds(run)?;
        let rows = self.report_case_rows(run, now)?;
        let consumed: i64 = self.db.query_row(
            "SELECT COALESCE(SUM(reservation),0) FROM cases WHERE execution NOT IN ('UNATTEMPTED','SKIPPED_TARGET_REACHED')",
            [], |r| r.get(0))?;
        let used = x402_treazury::qualification::budget::used(&self.db, None)?;
        let (auth, ceiling, job_ceiling): (String, i64, i64) = self.db.query_row(
            "SELECT id,budget,jobs FROM authorizations ORDER BY seq DESC LIMIT 1",
            [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        let revisions = self.report_pin_revisions(run)?;
        let runtime_events = self.report_runtime_events(run)?;
        let execution_available = match run {
            Some(id) => self.pins(id)?.catalogs.is_some(),
            None => false,
        };
        let managed = run
            .map(|id| {
                self.observed_manifest(id)
                    .map(|m| !m.start.pools.is_empty())
            })
            .transpose()?
            .unwrap_or(false);
        let (qualification_scope, funding_permits_available, next_step) =
            match (execution_available, managed) {
                (true, true) => (
                    "managed_mcp_with_authorization_evidence",
                    true,
                    "positive funding requires --allow-funding and registry authority; unresolved authorizations or missing debit proofs remain incomplete",
                ),
                (true, false) => (
                    "unsigned_mcp_only",
                    false,
                    "run dispatches only unattempted unsigned cases; no payment or Tor isolation qualification",
                ),
                (false, _) => (
                    "offline_configuration",
                    false,
                    "prepare is required before execution",
                ),
            };
        let funding_jobs_reserved = funding_usage(&self.db)?;
        let mut report = json!({"funding_jobs_reserved":funding_jobs_reserved,"version":2,"authorization":auth,"api_reserved_atomic":consumed,"total_test_budget_atomic":ceiling,"test_budget_used_atomic":used,"new_job_ceiling":job_ceiling,"test_budget_remaining_atomic":u64::try_from(ceiling)?.checked_sub(used).context("registry test-budget integrity failure")?,"cases":rows,"pin_revisions":revisions,"execution_available":execution_available,"runtime_events":runtime_events,"application_evidence":Value::Null,"qualification_scope":qualification_scope,"tor_isolation":"not_qualified","funding_permits_available":funding_permits_available,"baseline":"immutable private evidence; live reconciliation required","next_step":next_step});
        if let Some(run) = run {
            self.append_run_report_sections(run, &mut report, execution_available)?;
            report["summary"] = serde_json::to_value(crate::report_model::build(
                &self.observed_manifest(run)?,
                &self.pins(run)?.resolved_config,
                &report,
            )?)?;
        }
        bounded_json(&report)?;
        Ok(report)
    }

    fn check_report_bounds(&self, run: Option<&str>) -> Result<()> {
        let count: i64 = self.db.query_row(
            "SELECT COUNT(*) FROM cases WHERE (?1 IS NULL OR run=?1)",
            [run],
            |r| r.get(0),
        )?;
        ensure!(
            count <= 10000,
            "report exceeds 10000 cases; select a single run instead"
        );
        let pin_count: i64 = self.db.query_row(
            "SELECT COUNT(*) FROM pins WHERE (?1 IS NULL OR run=?1)",
            [run],
            |r| r.get(0),
        )?;
        ensure!(
            pin_count <= 10000,
            "report exceeds 10000 pin revisions; select a single run instead"
        );
        Ok(())
    }

    fn report_case_rows(&self, run: Option<&str>, now: i64) -> Result<Vec<Value>> {
        let mut stmt=self.db.prepare("SELECT run,id,reservation,window_start,window_end,execution,semantic,settlement,result_hash FROM cases WHERE (?1 IS NULL OR run=?1) ORDER BY run,id")?;
        let rows=stmt.query_map([run],|r|{
            let state:String=r.get(5)?;let start:i64=r.get(3)?;let end:i64=r.get(4)?;
            Ok(json!({"run":r.get::<_,String>(0)?,"case":r.get::<_,String>(1)?,"reservation_atomic":r.get::<_,i64>(2)?,"charged_reservation_atomic":if matches!(state.as_str(),"UNATTEMPTED"|"SKIPPED_TARGET_REACHED"){0}else{r.get::<_,i64>(2)?},"execution":state,"semantic":r.get::<_,String>(6)?,"settlement":r.get::<_,String>(7)?,"result_hash":r.get::<_,Option<String>>(8)?,"eligibility":if state!="UNATTEMPTED"{"observe_only"}else if now<start{"waiting_window"}else if now>=end{"expired_window"}else{"requires_execution_qualification"}}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        // A promotion can survive loss of every case row in its run.
        if let Some(id) = run {
            self.check_report_skips(id)?;
        } else {
            let mut runs = self.db.prepare(
                "SELECT run FROM cases UNION SELECT run FROM events WHERE kind='rotation_promotion'"
            )?;
            for id in runs.query_map([], |row| row.get::<_, String>(0))? {
                self.check_report_skips(&id?)?;
            }
        }
        Ok(rows)
    }

    fn report_pin_revisions(&self, run: Option<&str>) -> Result<Vec<Value>> {
        let mut pins=self.db.prepare("SELECT run,revision,digest FROM pins WHERE (?1 IS NULL OR run=?1) ORDER BY run,revision")?;
        let revisions=pins.query_map([run],|r|Ok(json!({"run":r.get::<_,String>(0)?,"revision":r.get::<_,i64>(1)?,"digest":r.get::<_,String>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(revisions)
    }

    fn report_runtime_events(&self, run: Option<&str>) -> Result<Vec<Value>> {
        let mut events = self.db.prepare(&format!("SELECT run,kind,{},at FROM events WHERE (?1 IS NULL OR run=?1) AND kind IN ('execution_started','execution_resumed','cover_observed','funding_execution','bootstrap_wait_started','bootstrap_wait_progress','bootstrap_ready','mcp_dispatch_intent','mcp_finished','mcp_failure','child_finished','application_pricing','application_network_scope','application_claim','application_help','application_challenge','application_payment','application_receipt','application_debit_check','application_debit_verified','application_finished','payment_observed','tor_outage_started','tor_outage_qualified','rotation_promotion','pool_observation_requested','application_pool_observation','rotation_started','rotation_refill_ready','application_session','restart_requested','restart_drained','restart_completed','restart_checkpoint_unobserved','outage_backup_completed') ORDER BY seq LIMIT 50001", document_column("detail")))?;
        let mut rows=events.query([run])?;
        let mut retained=Vec::new();
        while let Some(row)=rows.next()? {
            ensure!(retained.len()<50000,"report exceeds 50000 runtime events; select a single run");
            retained.push((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row_document(row, 2)?,row.get::<_,i64>(3)?));
        }
        retained.into_iter().map(|(run,kind,raw,at)| {
            events::archive_observation(run,kind,&raw,at)
        }).collect()
    }

    fn append_run_report_sections(&self, run: &str, report: &mut Value, execution_available: bool) -> Result<()> {
        report["treasury_accounting"] = self.accounting_report(run)?;
        report["catalog_stages"] =
            crate::catalog_stages::report(&self.pins(run)?, &self.observed_manifest(run)?)?;
        let manifest=self.observed_manifest(run)?;
        use decisions::Application;
        let mut records = Vec::new();
        let verified = self.current_events(run, projection::Scope::Payments).and_then(|rows| {
            records = rows;
            debits::verified(&records)
        });
        let application = if execution_available {
            let observation = verified.as_ref().map_err(|error| anyhow::anyhow!("{error}"))
                .and_then(|payments| self.read_application(run, records, &payments.proofs));
            match observation {
                Ok((value, count, _)) => {
                    report["application_evidence"] = value;
                    Application::Verified(count)
                }
                Err(error) => {
                    report["application_evidence"] = json!({"status":"invalid_or_incomplete","reason":error.to_string()});
                    Application::Invalid
                }
            }
        } else {
            Application::Unavailable
        };
        let cases: Vec<projection::CaseRow> =
            x402_treazury::config_io::decode_json(&report["cases"])?;
        let raw_events = report["runtime_events"]
            .as_array()
            .context("missing runtime evidence")?;
        let decisions = self.evaluate_report_scenarios(
            &manifest,
            &cases,
            raw_events,
            application,
            verified.as_ref(),
        )?;
        report["canonical_api_debits"] = match &verified {
            Ok(payments) => json!({"status":"validated","cases":payments.proofs.iter().map(|(id,p)|(id,p["verified_total_atomic"].clone())).collect::<std::collections::BTreeMap<_,_>>()}),
            Err(_) => json!({"status":"invalid_or_incomplete","cases":{}}),
        };
        decisions.render(report)?;
        report["fee_observations"] = crate::fees::report(report)?;
        Ok(())
    }

    fn evaluate_report_scenarios(
        &self,
        m: &Manifest,
        cases: &[projection::CaseRow],
        raw_events: &[Value],
        application: decisions::Application,
        payments: Result<&VerifiedPayments, &anyhow::Error>,
    ) -> Result<decisions::Scenarios> {
        let help_events = projection::CurrentEvent::decode_matching(
            raw_events,
            projection::HELP_EVENT_KINDS,
        );
        let scenario_events = projection::CurrentEvent::decode_matching(
            raw_events,
            projection::SCENARIO_EVENT_KINDS,
        );
        self.evaluate_scenarios_typed(
            m,
            cases,
            ScenarioEvents {
                help: help_events.as_deref().map_err(|e| anyhow::anyhow!("{e}")),
                scenarios: scenario_events.as_deref().map_err(|e| anyhow::anyhow!("{e}")),
                degrade_help: true,
            },
            application,
            payments,
        )
    }

    fn evaluate_scenarios_typed(
        &self,
        m: &Manifest,
        cases: &[projection::CaseRow],
        events: ScenarioEvents<'_>,
        application: decisions::Application,
        payments: Result<&VerifiedPayments, &anyhow::Error>,
    ) -> Result<decisions::Scenarios> {
        use crate::manifest::Scenario;
        use decisions::{Assessment, Scenarios, Section, Status};
        let ScenarioEvents {
            help: help_events,
            scenarios: scenario_events,
            degrade_help,
        } = events;
        let provider = crate::semantics::assess(self, m, cases)?;
        let claims = match application {
            decisions::Application::Verified(n) => Some(n),
            _ => None,
        };
        let (help, help_invalid) =
            match help_events.and_then(|events| crate::help::assess(m, events, claims)) {
                Ok(rows) => (rows, None),
                Err(error) if degrade_help => (
                    Vec::new(),
                    Some(Assessment::new(
                        Status::Invalid,
                        json!({"reason": error.to_string()}),
                    )),
                ),
                Err(error) => return Err(error),
            };
        let has_reliability = m
            .phases
            .iter()
            .any(|p| matches!(p.scenario, Scenario::Reliability { .. }));
        let has_rotation = m.phases.iter().any(|p| {
            matches!(
                p.scenario,
                Scenario::Rotation { .. }
                    | Scenario::RefillService { .. }
                    | Scenario::Lifecycle { .. }
            )
        });
        let has_concurrency = m
            .phases
            .iter()
            .any(|p| matches!(p.scenario, Scenario::Concurrency { .. }));
        let reliability = if has_reliability {
            scenario_events
                .as_ref()
                .map_err(|e| anyhow::anyhow!("{e}"))
                .and_then(|events| {
                    crate::reliability::assess(
                        m,
                        cases,
                        events,
                        &provider,
                        payments.ok().map(|p| &p.proofs),
                    )
                })
                .unwrap_or_else(Section::invalid)
        } else {
            Section::default()
        };
        let admissions = payments
            .ok()
            .filter(|_| !matches!(application, decisions::Application::Invalid));
        let (rotation, generations) = if has_rotation {
            payments
                .map_err(|e| anyhow::anyhow!("{e}"))
                .and_then(|_| {
                    let events = scenario_events
                        .as_ref()
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    crate::rotation_report::assess(self, m, events, cases, admissions)
                })
                .unwrap_or_else(|error| (Section::invalid(error), Default::default()))
        } else {
            (Section::default(), Default::default())
        };
        let concurrency = if has_concurrency {
            scenario_events
                .as_ref()
                .map_err(|e| anyhow::anyhow!("{e}"))
                .and_then(|events| {
                    crate::concurrency::assess(
                        m,
                        &self.pins(&m.run_id)?.resolved_config,
                        events,
                        admissions.map(|p| &p.outcomes),
                    )
                })
                .unwrap_or_else(Section::invalid)
        } else {
            Section::default()
        };
        Ok(Scenarios {
            provider,
            help,
            help_invalid,
            reliability,
            rotation,
            generations,
            concurrency,
        })
    }
}
fn bounded_json(value: &impl Serialize) -> Result<String> {
    let s = serde_json::to_string(value)?;
    ensure!(
        s.len() <= files::DOCUMENT_BYTES,
        "registry document exceeds {} byte limit",
        files::DOCUMENT_BYTES
    );
    Ok(s)
}

struct ScenarioEvents<'a> {
    help: Result<&'a [projection::CurrentEvent]>,
    scenarios: Result<&'a [projection::CurrentEvent]>,
    degrade_help: bool,
}
fn insert_pins(db: &Connection, run: &str, revision: i64, pins: &Pins, now: i64) -> Result<()> {
    let raw = bounded_json(pins)?;
    db.execute(
        "INSERT INTO pins VALUES(?1,?2,?3,?4,?5)",
        params![run, revision, raw, files::hash(raw.as_bytes()), now],
    )?;
    Ok(())
}

fn usdc(s: &str) -> Result<i64> {
    Ok(atomic_usdc(s)?.try_into()?)
}

fn funding_usage(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT COUNT(*) FROM funding_permits", [], |r| r.get(0))?)
}
