//! Opt-in keyless qualification admission and private structured events.
//! The parent owns the registry lock. This child may only claim an already
//! dispatched case, once, and append its application observations.
pub use crate::strict_json::provider_json;
mod balance;
pub(crate) use balance::{conservative_balance, observed_balance};
mod observation;
pub(crate) use observation::pool_observation;
pub mod lifecycle;
mod lifecycle_estimate;
pub use balance::validate_admission_balance;
pub use lifecycle_estimate::depletion_estimate;
pub mod budget;
mod debit;
pub mod funding;
pub use debit::{receipt_expectation, reconcile_debit};
mod payment;
#[cfg(test)]
pub(crate) use payment::managed_claim_fixture;
pub(crate) use payment::{PaymentContext, RetryAuthorityDenied};
pub(crate) use payment::{capture_case, inherit_case};
mod receipt;
pub use payment::{
    HelpCache, check_retry_authority, payment_context, record_challenge, record_help, unsigned_case,
};

use crate::private_fs::sqlite::{self, ParentPolicy::*};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
pub const LIMIT: usize = 16 * 1024 * 1024;
static ACTIVE: OnceLock<Session> = OnceLock::new();

pub mod archive;
pub mod contract;

pub const REGISTRY_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub mod events;
pub mod records;
pub mod state;
pub(crate) fn inputs() -> Option<&'static contract::QualificationInputs> {
    ACTIVE.get().map(|session| &session.inputs)
}
struct Session {
    inputs: contract::QualificationInputs,
    guard: Arc<Guard>,
    directory: PathBuf,
    files: std::collections::BTreeMap<String, String>,
}

fn active_guard() -> Option<&'static Arc<Guard>> {
    ACTIVE.get().map(|session| &session.guard)
}

pub fn read_prepared(path: &Path, digest: &str, limit: usize) -> Result<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let bytes = read_document(crate::private_fs::open_file(path, false)?, path, limit)?;
    ensure!(
        alloy_primitives::hex::encode(Sha256::digest(&bytes)) == digest,
        "prepared artifact changed: {}",
        path.display()
    );
    Ok(bytes)
}

pub fn read_document(file: std::fs::File, path: &Path, limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "document exceeds {limit} byte limit: {}",
        path.display()
    );
    Ok(bytes)
}

pub(crate) async fn read_frozen(path: &Path, name: &str, limit: usize) -> Result<Vec<u8>> {
    let session = ACTIVE.get().context("qualification session missing")?;
    let expected = session.directory.join(name);
    ensure!(path == expected, "unexpected qualification artifact path");
    let digest = session
        .files
        .get(name)
        .context("qualification artifact missing")?;
    tokio::task::spawn_blocking(move || read_prepared(&expected, digest, limit)).await?
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailureCategory {
    HttpConnect,
    HttpTimeout,
    HttpStatus,
    Other,
}
impl FailureCategory {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::HttpConnect => "http_connect",
            Self::HttpTimeout => "http_timeout",
            Self::HttpStatus => "http_status",
            Self::Other => "other",
        }
    }
}
pub fn failure_category(error: &anyhow::Error) -> FailureCategory {
    for cause in error.chain() {
        if let Some(http) = cause.downcast_ref::<reqwest::Error>() {
            return if http.is_timeout() {
                FailureCategory::HttpTimeout
            } else if http.is_connect() {
                FailureCategory::HttpConnect
            } else if http.is_status() {
                FailureCategory::HttpStatus
            } else {
                FailureCategory::Other
            };
        }
    }
    FailureCategory::Other
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub version: u32,
    pub run: String,
    pub session: String,
    pub registry: PathBuf,
    pub pin_digest: String,
    pub config_sha256: String,
    pub expires_at: i64,
}
struct Guard {
    binding: Binding,
    db: std::sync::Mutex<Connection>,
    identity: crate::private_fs::FileIdentity,
    slots: Arc<tokio::sync::Semaphore>,
    origin: Instant,
    managed: bool,
    // The child can outlive the supervisor while draining accepted work.
    _registry: std::fs::File,
}
impl Guard {
    fn elapsed_micros(&self) -> Result<u64> {
        Ok(u64::try_from(self.origin.elapsed().as_micros())?)
    }
    fn database(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("qualification registry lock poisoned"))?;
        let path = sqlite::checked(&self.binding.registry, StrictPrivateDir)?;
        ensure!(
            self.identity == crate::private_fs::FileIdentity::at(&path)?,
            "qualification registry replaced"
        );
        check_registry_version(&db)?;
        Ok(db)
    }
    fn new(binding: Binding, managed: bool) -> Result<Arc<Self>> {
        let root = binding
            .registry
            .parent()
            .context("registry parent missing")?;
        let directory = crate::private_fs::directory(root)?;
        fs2::FileExt::try_lock_shared(&directory).context("registry inspection in progress")?;
        let identity = crate::private_fs::FileIdentity::at(&binding.registry)?;
        let db = std::sync::Mutex::new(connection(&binding)?);
        ensure!(
            identity == crate::private_fs::FileIdentity::at(&binding.registry)?,
            "registry changed during open"
        );
        Ok(Arc::new(Self {
            db,
            identity,
            binding,
            managed,
            origin: Instant::now(),
            slots: Arc::new(tokio::sync::Semaphore::new(64)),
            _registry: directory,
        }))
    }
}
fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
pub fn document_column(column: &'static str) -> String {
    sqlite::document_column(column, LIMIT)
}
pub fn row_document(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<String> {
    sqlite::read_document(
        row,
        index,
        LIMIT,
        "qualification registry document size limit",
        "qualification_document_bytes",
    )
}
fn bounded(text: String) -> Result<Value> {
    Ok(crate::config_io::parse_json(text.as_bytes())?)
}
fn connection(binding: &Binding) -> Result<Connection> {
    let readonly =
        sqlite::open_readonly(&binding.registry, StrictPrivateDir, REGISTRY_BUSY_TIMEOUT)?;
    check_registry_version(&readonly)?;
    drop(readonly);
    let db = sqlite::open_shared(&binding.registry, REGISTRY_BUSY_TIMEOUT, None)?;
    check_registry_version(&db)?;
    db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
    Ok(db)
}

/// The parent holds the registry owner lock and has no active child.
/// Keep the snapshot directory until the returned connection closes.
pub fn open_readonly_registry(
    root: &Path,
) -> Result<(Connection, Option<crate::private_fs::TempDir>)> {
    let snapshot = sqlite::snapshot(&root.join("registry.sqlite"), StrictPrivateDir)?;
    check_registry_version(&snapshot.db)?;
    Ok(snapshot.into_parts())
}

fn check_registry_version(db: &Connection) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        version == 2,
        "unsupported integration registry schema, preserve the original registry and use schema 2"
    );
    Ok(())
}
fn now() -> Result<i64> {
    Ok(i64::try_from(crate::rotation::base::now()?)?)
}
fn session_authority(db: &Connection, binding: &Binding, at: i64) -> Result<(Value, Value)> {
    ensure!(
        at < binding.expires_at,
        "qualification start authority expired"
    );
    let registered = events::unique::<Binding>(db, &binding.run, "application_session", |b| {
        b.session == binding.session
    })?;
    ensure!(
        registered.as_ref() == Some(binding),
        "qualification session binding differs from registry"
    );
    let (raw, digest): (String, String) = db.query_row(
        &format!(
            "SELECT {},digest FROM pins WHERE run=?1 ORDER BY revision DESC LIMIT 1",
            document_column("payload")
        ),
        [&binding.run],
        |r| Ok((row_document(r, 0)?, r.get(1)?)),
    )?;
    use sha2::{Digest, Sha256};
    ensure!(
        digest == binding.pin_digest
            && alloy_primitives::hex::encode(Sha256::digest(raw.as_bytes())) == digest,
        "qualification pin binding changed"
    );
    let pins = bounded(raw)?;
    let build: crate::build_identity::BuildIdentity =
        crate::config_io::decode_json(&pins["catalogs"]["build"])?;
    ensure!(
        build == crate::build_identity::current(),
        "qualification executable build binding differs"
    );
    let (raw, auth): (String, String) = db.query_row(
        &format!(
            "SELECT {},authorization FROM runs WHERE id=?1",
            document_column("manifest")
        ),
        [&binding.run],
        |r| Ok((row_document(r, 0)?, r.get(1)?)),
    )?;
    let current: String = db.query_row(
        "SELECT id FROM authorizations ORDER BY seq DESC LIMIT 1",
        [],
        |r| r.get(0),
    )?;
    ensure!(auth == current, "qualification registry authority changed");
    let manifest = bounded(raw)?;
    let treasury: String =
        db.query_row("SELECT treasury FROM identity WHERE singleton=1", [], |r| {
            r.get(0)
        })?;
    ensure!(
        manifest["treasury_id"] == treasury,
        "qualification treasury binding differs"
    );
    Ok((manifest, pins))
}
fn require_unsigned(unsigned: bool) -> Result<()> {
    ensure!(unsigned, "qualification child requires all cases unsigned");
    Ok(())
}
pub fn install(path: &Path, config: &Path) -> Result<()> {
    install_mode(path, config, false)
}
pub fn install_managed(path: &Path, config: &Path) -> Result<()> {
    install_mode(path, config, true)
}
pub fn managed_permits() -> Option<Arc<dyn crate::rotation::restriction::FundingPermits>> {
    active_guard().filter(|g| g.managed).map(|g| {
        Arc::new(funding::registry::RegistryPermits::shared(g.clone()))
            as Arc<dyn crate::rotation::restriction::FundingPermits>
    })
}

fn decode_binding(bytes: &[u8]) -> Result<Binding> {
    events::decode_object(&crate::config_io::parse_json(bytes)?)
}

fn install_mode(path: &Path, config: &Path, managed: bool) -> Result<()> {
    let file = crate::private_fs::open_file(path, false)?;
    let binding = decode_binding(&read_document(file, path, LIMIT)?)?;
    ensure!(
        binding.version == 1 && identifier(&binding.run) && identifier(&binding.session),
        "invalid qualification binding"
    );
    let guard = Guard::new(binding, managed)?;
    let db = guard.database()?;
    let (manifest, pins) = session_authority(&db, &guard.binding, now()?)?;
    let files: std::collections::BTreeMap<String, String> =
        crate::config_io::decode_json(&pins["catalogs"]["files"])?;
    let inputs = contract::QualificationInputs::from_binding(
        &manifest,
        managed,
        files.contains_key("client.sb"),
    )?;
    let session = Session {
        inputs,
        guard: guard.clone(),
        directory: crate::config_io::decode_json(&pins["catalogs"]["directory"])?,
        files,
    };
    ensure!(
        config == session.directory.join("deployment.toml")
            && session.files.get("deployment.toml") == Some(&guard.binding.config_sha256),
        "qualification configuration binding differs"
    );
    if !managed {
        require_unsigned(session.inputs.unsigned)?;
    }
    // The parent creates this unique index under exclusive supervisor ownership.
    let index: i64 = db.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='application_claim_once'",
        [],
        |r| r.get(0),
    )?;
    ensure!(
        index == 1,
        "qualification registry lacks durable single-claim enforcement"
    );
    if managed {
        let indexes: i64 = db.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='application_payment_attempt_once'", [], |r| r.get(0))?;
        ensure!(
            indexes == 1,
            "qualification registry lacks per-attempt enforcement"
        );
    }
    ensure!(
        ACTIVE.set(session).is_ok(),
        "qualification guard already installed"
    );
    drop(db);
    install_scope_observer(guard)?;
    Ok(())
}
fn install_scope_observer(guard: Arc<Guard>) -> Result<()> {
    crate::network::install_http_scope_observer(move |observation| {
        // Private evidence only. Recording a scope grants no request or funding
        // authority; failure precedes disclosure of its SOCKS credentials.
        let db = guard.database()?;
        let detail = events::ApplicationNetworkScope {
            session: guard.binding.session.clone(),
            observation: observation.clone(),
        };
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_network_scope',?2,?3)",
            params![guard.binding.run, serde_json::to_string(&detail)?, now()?],
        )?;
        Ok(())
    })
}
pub struct Claim {
    guard: Arc<Guard>,
    claim: Arc<payment::ApplicationClaim>,
    started: Instant,
    unsigned: bool,
}
pub async fn claim(
    server: &str,
    tool: &str,
    arguments: &serde_json::Map<String, Value>,
    id: &rmcp::model::RequestId,
) -> Result<Option<Claim>> {
    let Some(guard) = active_guard().cloned() else {
        return Ok(None);
    };
    claim_with(guard, server, tool, arguments, id)
        .await
        .map(Some)
}
async fn claim_with(
    guard: Arc<Guard>,
    server: &str,
    tool: &str,
    arguments: &serde_json::Map<String, Value>,
    id: &rmcp::model::RequestId,
) -> Result<Claim> {
    let id = serde_json::to_value(id)?;
    let case = id
        .as_str()
        .filter(|s| identifier(s))
        .context("qualification requires a reviewed string case ID")?
        .to_owned();
    let server = server.to_owned();
    let tool = tool.to_owned();
    let arguments = arguments.clone();
    let permit = guard
        .slots
        .clone()
        .try_acquire_owned()
        .context("qualification admission exceeds 64 concurrent checks")?;
    let work = guard.clone();
    let saved = case.clone();
    let (unsigned, claim) = tokio::task::spawn_blocking(move || -> Result<_> {
        let _permit = permit;
        let mut db = work.database()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let at = now()?;
        let (manifest, pins) = session_authority(&tx, &work.binding, at)?;
        if !work.managed {
            require_unsigned(contract::all_unsigned(&manifest)?)?;
        }
        let reviewed = manifest["cases"]
            .as_array()
            .context("qualification cases missing")?
            .iter()
            .find(|c| c["id"] == saved)
            .context("unreviewed qualification case")?;
        ensure!(
            reviewed["server"] == server
                && reviewed["tool"] == tool
                && reviewed["arguments"] == Value::Object(arguments),
            "qualification case listener/tool/arguments differ from review"
        );
        let (state, start, end): (String, i64, i64) = tx.query_row(
            "SELECT execution,window_start,window_end FROM cases WHERE run=?1 AND id=?2",
            params![work.binding.run, saved],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        ensure!(
            state == "DISPATCHING" && at >= start && at < end,
            "qualification case is not dispatched within its authorized window"
        );
        let unsigned = reviewed["unsigned"]
            .as_bool()
            .context("qualification case mode missing")?;
        if !unsigned {
            payment::reviewed_wallet(&pins, reviewed)?;
        }
        let detail = payment::ApplicationClaim {
            case: saved,
            session: work.binding.session.clone(),
            server,
            tool,
            source: reviewed["source"]
                .as_str()
                .context("claim source missing")?
                .to_owned(),
            mode: if unsigned { "unsigned" } else { "managed" }.into(),
            started_micros: work.elapsed_micros()?,
        };
        tx.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_claim',?2,?3)",
            params![work.binding.run, serde_json::to_string(&detail)?, at],
        )
        .context("qualification case already claimed or journal unavailable")?;
        detail.verify(&tx, &work.binding.run)?;
        tx.commit()?;
        Ok((unsigned, Arc::new(detail)))
    })
    .await??;
    Ok(Claim {
        guard,
        claim,
        started: Instant::now(),
        unsigned,
    })
}
impl Claim {
    pub async fn finish(self, is_error: bool, failure: Option<FailureCategory>) -> Result<()> {
        ensure!(
            is_error || failure.is_none(),
            "successful completion cannot carry a failure category"
        );
        let elapsed_ms = u64::try_from(self.started.elapsed().as_millis())?;
        tokio::task::spawn_blocking(move || -> Result<()> {
            // Completion remains permitted after expiry/revocation; this records
            // accepted work and grants no new execution authority.
            let db = self.guard.database()?;
            let detail = events::ApplicationFinished {
                case: self.claim.case.clone(),
                session: self.guard.binding.session.clone(),
                is_error,
                failure_category: failure.map(|category| category.as_str().to_owned()),
                elapsed_ms,
                finished_micros: self.guard.elapsed_micros()?,
            };
            db.execute(
                "INSERT INTO events(run,kind,detail,at) VALUES(?1,'application_finished',?2,?3)",
                params![
                    self.guard.binding.run,
                    serde_json::to_string(&detail)?,
                    now()?
                ],
            )?;
            Ok(())
        })
        .await??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    #[tokio::test]
    async fn failure_categories_are_typed_and_durable_not_inferred_from_prose() {
        assert_eq!(
            failure_category(&anyhow::anyhow!("Connection refused")),
            FailureCategory::Other
        );
        let status = reqwest::Response::from(
            axum::http::Response::builder()
                .status(403)
                .body("denied")
                .unwrap(),
        )
        .error_for_status()
        .unwrap_err();
        assert_eq!(
            failure_category(&anyhow::Error::new(status)),
            FailureCategory::HttpStatus
        );
        let url = format!(
            "http://{}/",
            crate::test_ports::non_ephemeral_address().await
        );
        let context =
            crate::network::NetworkContext::new(crate::network::NetworkPolicy::default()).unwrap();
        let error = context
            .discovery(&url, Duration::from_secs(2))
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap_err();
        let category = failure_category(&anyhow::Error::new(error).context("outer help error"));
        assert_eq!(category, FailureCategory::HttpConnect);
        let (_dir, guard, db) = fixture();
        claim_with(guard, "listener", "read", &args(), &id())
            .await
            .unwrap()
            .finish(true, Some(category))
            .await
            .unwrap();
        let recorded:String = db.query_row("SELECT json_extract(CASE WHEN json_valid(detail) THEN detail END,'$.failure_category') FROM events WHERE kind='application_finished'",[],|r|r.get(0)).unwrap();
        assert_eq!(recorded, "http_connect");
    }
    #[tokio::test]
    async fn qualification_records_actual_http_scopes_without_claiming_work() {
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .envs(std::env::var("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
            .args([
                "--ignored",
                "--exact",
                "qualification::tests::http_scope_event_child",
                "--nocapture",
            ])
            .output()
            .await
            .unwrap();
        crate::exact::assert_passed(&output);
    }
    #[tokio::test]
    #[ignore = "private observer state; invoked by parent"]
    async fn http_scope_event_child() {
        let (_directory, guard, db) = fixture();
        install_scope_observer(guard.clone()).unwrap();
        let network = crate::network::NetworkContext::new(crate::network::NetworkPolicy {
            mode: crate::network::Mode::Tor,
            socks_endpoint: Some("127.0.0.1:1".parse().unwrap()),
            ..Default::default()
        })
        .unwrap();
        let owner =
            crate::network::IsolationId::evm("0x0000000000000000000000000000000000000001").unwrap();
        let selected = network
            .http_participating(
                &owner,
                "https://api.example.com/private?credential=fixture",
                None,
                false,
                Default::default(),
            )
            .unwrap();
        let candidate = network.http_candidate(&selected).unwrap();
        let rows: Vec<String> = db
            .prepare(
                "SELECT detail FROM events WHERE kind='application_network_scope' ORDER BY seq",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        for (row, transport) in rows.iter().zip([selected, candidate]) {
            let detail: Value = serde_json::from_str(row).unwrap();
            assert_eq!(detail["session"], guard.binding.session);
            let observation: crate::network::ScopeObservation =
                serde_json::from_value(detail["observation"].clone()).unwrap();
            assert_eq!(observation.canonical, network.credentials(&owner));
            assert_eq!(observation.scope, network.credentials(&transport.scope));
            assert_eq!(observation.origin, "https://api.example.com");
            assert!(!row.contains("credential=fixture"));
        }
        let claims: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_claim'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            claims, 0,
            "scope metadata grants no application work authority"
        );
    }
    pub(super) fn fixture() -> (tempfile::TempDir, Arc<Guard>, Connection) {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = dir.path().join("registry.sqlite");
        let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        file.persist(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA user_version=2; CREATE TABLE pins(run TEXT,payload TEXT,digest TEXT,revision INTEGER);
        CREATE TABLE identity(singleton INTEGER,treasury TEXT);
        INSERT INTO identity VALUES(1,'treasury');
        CREATE TABLE runs(id TEXT,manifest TEXT,authorization TEXT);
        CREATE TABLE authorizations(id TEXT,seq INTEGER,budget INTEGER);
        CREATE TABLE cases(run TEXT,id TEXT,execution TEXT,window_start INTEGER,window_end INTEGER);
        CREATE TABLE events(seq INTEGER PRIMARY KEY,run TEXT,kind TEXT,detail TEXT,at INTEGER);
        CREATE UNIQUE INDEX application_claim_once ON events(run,json_extract(detail,'$.case')) WHERE kind='application_claim';
        INSERT INTO authorizations VALUES('review',1,100000000);").unwrap();
        let pins = json!({"catalogs":{"build":crate::build_identity::current()}}).to_string();
        let digest = alloy_primitives::hex::encode(Sha256::digest(pins.as_bytes()));
        db.execute(
            "INSERT INTO pins VALUES('run',?1,?2,1)",
            params![pins, digest],
        )
        .unwrap();
        let manifest=json!({"treasury_id":"treasury","limits":{"total_test_budget_usdc":"100"},"cases":[{"id":"case","server":"listener","source":"api","tool":"read","arguments":{"n":1},"unsigned":true}]}).to_string();
        db.execute("INSERT INTO runs VALUES('run',?1,'review')", [manifest])
            .unwrap();
        db.execute(
            "INSERT INTO cases VALUES('run','case','DISPATCHING',0,?1)",
            [now().unwrap() + 600],
        )
        .unwrap();
        let guard = Guard::new(
            Binding {
                version: 1,
                run: "run".into(),
                session: "session".into(),
                registry: path,
                pin_digest: digest,
                config_sha256: "unused".into(),
                expires_at: now().unwrap() + 600,
            },
            false,
        )
        .unwrap();
        db.execute(
            "INSERT INTO events(run,kind,detail,at) VALUES('run','application_session',?1,0)",
            [serde_json::to_string(&guard.binding).unwrap()],
        )
        .unwrap();
        (dir, guard, db)
    }
    pub(super) fn id() -> rmcp::model::RequestId {
        serde_json::from_value(json!("case")).unwrap()
    }
    pub(super) fn args() -> serde_json::Map<String, Value> {
        serde_json::from_value(json!({"n":1})).unwrap()
    }
    #[tokio::test]
    async fn claims_bind_review_and_are_durably_single_use() {
        let (_dir, guard, db) = fixture();
        assert!(
            claim_with(guard.clone(), "wrong", "read", &args(), &id())
                .await
                .is_err()
        );
        assert!(
            claim_with(guard.clone(), "listener", "wrong", &args(), &id())
                .await
                .is_err()
        );
        assert!(
            claim_with(
                guard.clone(),
                "listener",
                "read",
                &serde_json::Map::new(),
                &id()
            )
            .await
            .is_err()
        );
        db.execute("UPDATE cases SET execution='UNATTEMPTED'", [])
            .unwrap();
        assert!(
            claim_with(guard.clone(), "listener", "read", &args(), &id())
                .await
                .is_err()
        );
        db.execute("UPDATE cases SET execution='DISPATCHING'", [])
            .unwrap();
        let claim = claim_with(guard.clone(), "listener", "read", &args(), &id())
            .await
            .unwrap();
        assert!(
            claim_with(guard, "listener", "read", &args(), &id())
                .await
                .is_err()
        );
        // Revocation stops starts, but must not discard completion of accepted work.
        db.execute(
            "INSERT INTO authorizations(id,seq,budget) VALUES('revoked',2,100000000)",
            [],
        )
        .unwrap();
        claim.finish(false, None).await.unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }
    #[tokio::test]
    async fn expired_revoked_and_changed_pin_bindings_refuse_before_claim() {
        for mode in 0..4 {
            let (_dir, mut guard, db) = fixture();
            match mode {
                0 => Arc::get_mut(&mut guard).unwrap().binding.expires_at = 0,
                1 => {
                    db.execute(
                        "INSERT INTO authorizations(id,seq,budget) VALUES('revoked',2,100000000)",
                        [],
                    )
                    .unwrap();
                }
                2 => {
                    db.execute("UPDATE pins SET digest='changed'", []).unwrap();
                }
                _ => {
                    db.execute("UPDATE identity SET treasury='different'", [])
                        .unwrap();
                }
            }
            assert!(
                claim_with(guard, "listener", "read", &args(), &id())
                    .await
                    .is_err()
            );
            let count: i64 = db
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1);
        }
    }
    #[test]
    fn oversized_latest_registry_document_never_selects_an_older_revision() {
        let db = Connection::open_in_memory().unwrap();
        let sql = format!(
            "WITH pins(revision,payload) AS (VALUES (1,'old'), (2,?1)) SELECT {} FROM pins ORDER BY revision DESC LIMIT 1",
            sqlite::document_column("payload", 4)
        );
        let latest = |text: &str| {
            db.query_row(&sql, [text], |row| {
                sqlite::read_document(row, 0, 4, "registry size limit", "fixture")
            })
        };
        assert_eq!(latest("new!").unwrap(), "new!");
        assert!(latest("new!!").is_err());
    }

    #[test]
    fn child_reuses_one_connection_across_parent_writes() {
        let (_dir, guard, mut parent) = fixture();
        guard.database().unwrap().execute_batch("CREATE TEMP TABLE connection_probe(id INTEGER); INSERT INTO connection_probe VALUES (1)").unwrap();
        let other = guard.clone();
        let tx = parent
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        let child = std::thread::spawn(move || {
            let mut db = other.database().unwrap();
            thread_local! {
                static BUSY:std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>>=const {std::cell::RefCell::new(None)};
            }
            BUSY.with(|slot| slot.replace(Some(send)));
            db.busy_handler(Some(|_| {
                BUSY.with(|slot| {
                    if let Some(send) = slot.take() {
                        let _ = send.send(());
                    }
                });
                std::thread::yield_now();
                true
            }))
            .unwrap();
            let tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            tx.execute("UPDATE connection_probe SET id=id+1", [])
                .unwrap();
            tx.commit().unwrap();
        });
        recv.recv().unwrap();
        tx.commit().unwrap();
        child.join().unwrap();
        assert_eq!(
            guard
                .database()
                .unwrap()
                .query_row("SELECT id FROM connection_probe", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
        let path = &guard.binding.registry;
        std::fs::rename(path, path.with_extension("saved")).unwrap();
        crate::private_fs::create_file(path).unwrap();
        assert!(guard.database().is_err());
    }

    #[test]
    fn concurrent_registry_validation_preserves_sqlite_writer_locks() {
        for mode in ["DELETE", "WAL"] {
            let (dir, guard, mut writer) = fixture();
            let root = crate::private_fs::directory(dir.path()).unwrap();
            assert_eq!(
                fs2::FileExt::try_lock_exclusive(&root).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            writer.pragma_update(None, "journal_mode", mode).unwrap();
            let tx = writer
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let reader = connection(&guard.binding).unwrap();
            crate::private_fs::assert_writer_excluded(&guard.binding.registry);
            tx.commit().unwrap();
            reader.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
        }
    }

    #[test]
    fn child_accepts_journal_removal_during_registry_validation() {
        let (dir, guard, mut writer) = fixture();
        let journal = dir.path().join("registry.sqlite-journal");
        writer.execute_batch("PRAGMA journal_mode=DELETE").unwrap();
        let tx = writer.transaction().unwrap();
        tx.execute("UPDATE cases SET execution='UNATTEMPTED'", [])
            .unwrap();
        // Reproduce a writer committing between the old existence and privacy checks.
        assert!(journal.try_exists().unwrap());
        tx.commit().unwrap();
        assert!(!journal.try_exists().unwrap());
        crate::private_fs::check_sqlite_sidecar(&journal).unwrap();
        assert!(crate::private_fs::open_file(&journal, false).is_err());
        assert!(
            crate::private_fs::check_sqlite_sidecar(
                &guard.binding.registry.join("not-a-directory")
            )
            .is_err()
        );
        let reader = connection(&guard.binding).unwrap();
        let state: String = reader
            .query_row("SELECT execution FROM cases", [], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "UNATTEMPTED");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn child_rejects_acl_exposed_registry_sidecar_before_claiming_work() {
        let (dir, guard, db) = fixture();
        let sidecar = dir.path().join("registry.sqlite-journal");
        crate::private_fs::create_file(&sidecar).unwrap();
        assert!(
            std::process::Command::new("/bin/chmod")
                .arg("+a")
                .arg("everyone allow read")
                .arg(&sidecar)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            claim_with(guard.clone(), "listener", "read", &args(), &id())
                .await
                .is_err()
        );
        let claims: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_claim'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(claims, 0);
        std::fs::remove_file(sidecar).unwrap();
        claim_with(guard, "listener", "read", &args(), &id())
            .await
            .unwrap()
            .finish(false, None)
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_rejects_unsafe_registry_sidecars_before_claiming_work() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (dir, guard, db) = fixture();
        for suffix in ["journal", "wal", "shm"] {
            let sidecar = dir.path().join(format!("registry.sqlite-{suffix}"));
            match suffix {
                "journal" => symlink(dir.path().join("missing"), &sidecar).unwrap(),
                "wal" => {
                    let original = dir.path().join("other");
                    crate::private_fs::create_file(&original).unwrap();
                    std::fs::hard_link(original, &sidecar).unwrap();
                }
                _ => crate::private_fs::create_file(&sidecar)
                    .unwrap()
                    .set_permissions(std::fs::Permissions::from_mode(0o644))
                    .unwrap(),
            }
            assert!(crate::private_fs::check_sqlite_sidecar(&sidecar).is_err());
            assert!(
                claim_with(guard.clone(), "listener", "read", &args(), &id())
                    .await
                    .is_err()
            );
            std::fs::remove_file(sidecar).unwrap();
        }
        let claims: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_claim'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(claims, 0);
        claim_with(guard, "listener", "read", &args(), &id())
            .await
            .unwrap()
            .finish(false, None)
            .await
            .unwrap();
    }

    #[test]
    fn child_connection_rejects_schema_1_without_recovering_hot_rollback_journal() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.sqlite");
        let db = Connection::open(&source).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA user_version=1; BEGIN IMMEDIATE; PRAGMA user_version=2;",
        )
        .unwrap();
        db.cache_flush().unwrap();
        let frozen = crate::private_fs::tempdir().unwrap();
        for (src, dst) in [
            ("source.sqlite", "registry.sqlite"),
            ("source.sqlite-journal", "registry.sqlite-journal"),
        ] {
            let mut target = crate::private_fs::create_file(&frozen.path().join(dst)).unwrap();
            std::io::copy(
                &mut std::fs::File::open(dir.path().join(src)).unwrap(),
                &mut target,
            )
            .unwrap();
        }
        assert!(
            frozen
                .path()
                .join("registry.sqlite-journal")
                .metadata()
                .unwrap()
                .len()
                > 0
        );
        let contents = || {
            let mut map = std::collections::BTreeMap::new();
            for entry in std::fs::read_dir(frozen.path()).unwrap() {
                let entry = entry.unwrap();
                map.insert(entry.file_name(), std::fs::read(entry.path()).unwrap());
            }
            map
        };
        let before = contents();
        let binding = Binding {
            version: 1,
            run: "run".into(),
            session: "session".into(),
            registry: frozen.path().join("registry.sqlite"),
            pin_digest: String::new(),
            config_sha256: String::new(),
            expires_at: 0,
        };
        assert!(decode_binding(&serde_json::to_vec(&binding).unwrap()).unwrap() == binding);
        let positional = serde_json::json!([
            binding.version,
            binding.run,
            binding.session,
            binding.registry,
            binding.pin_digest,
            binding.config_sha256,
            binding.expires_at
        ]);
        assert!(decode_binding(&serde_json::to_vec(&positional).unwrap()).is_err());
        assert!(connection(&binding).is_err());
        assert_eq!(contents(), before);
    }
}

#[cfg(test)]
mod concurrency_tests {
    use super::*;
    #[tokio::test]
    async fn competing_claims_have_one_winner_and_queue_bound_is_explicit() {
        let (_dir, guard, db) = super::tests::fixture();
        let args = super::tests::args();
        let id = super::tests::id();
        let held = guard.slots.clone().acquire_many_owned(64).await.unwrap();
        let error = claim_with(guard.clone(), "listener", "read", &args, &id)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("64 concurrent checks"));
        drop(held);
        let (a, b) = tokio::join!(
            claim_with(guard.clone(), "listener", "read", &args, &id),
            claim_with(guard, "listener", "read", &args, &id)
        );
        assert_ne!(a.is_ok(), b.is_ok());
        a.or(b).unwrap().finish(false, None).await.unwrap();
        let claims: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='application_claim'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(claims, 1);
    }
}

pub(crate) fn active() -> bool {
    ACTIVE.get().is_some()
}
