//! Single serialized registry snapshot; no wallet material or network activity.
use super::{Record, State};
use crate::private_fs::sqlite::{self, ParentPolicy::*};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
};
pub struct Store {
    db: Connection,
    // Keep ownership until SQLite has closed (fields drop in declaration order).
    _lock: crate::private_fs::ExclusiveLock,
}
fn parent_normalized(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_relative() {
        std::env::current_dir()?.join(path)
    } else {
        path.to_path_buf()
    };
    let parent = absolute.parent().context("registry parent missing")?;
    let name = absolute.file_name().context("invalid registry path")?;
    Ok(normalized(parent)?.join(name))
}
fn normalized(path: &Path) -> Result<PathBuf> {
    if path.is_relative() {
        return normalized(&std::env::current_dir()?.join(path));
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => return Ok(path.canonicalize()?),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(e) => return Err(e.into()),
    }
    let parent = path.parent().context("registry parent missing")?;
    if path.file_name().is_none() {
        anyhow::bail!("invalid registry path")
    }
    Ok(normalized(parent)?.join(path.file_name().unwrap()))
}
pub fn protect(path: &Path, protected: &[PathBuf]) -> Result<()> {
    let path = parent_normalized(path)?;
    protect_registry(&path, protected)
}
fn protect_registry(path: &Path, protected: &[PathBuf]) -> Result<()> {
    for suffix in ["", ".owner.lock", "-journal", "-wal", "-shm"] {
        protect_one(&sqlite::sibling(path, suffix), protected)?;
    }
    Ok(())
}
fn protect_one(path: &Path, protected: &[PathBuf]) -> Result<()> {
    let path = normalized(path)?;
    for p in protected {
        let protected = normalized(p)?;
        ensure!(
            !path.starts_with(&protected) && !protected.starts_with(&path),
            "registry aliases a protected config/treasury path"
        );
        #[cfg(unix)]
        if path.exists() && protected.exists() {
            use std::os::unix::fs::MetadataExt;
            let a = std::fs::metadata(&path)?;
            let b = std::fs::metadata(&protected)?;
            ensure!(
                a.dev() != b.dev() || a.ino() != b.ino(),
                "registry aliases a protected file"
            );
        }
    }
    Ok(())
}
fn open_or_create(path: &Path) -> Result<File> {
    match crate::private_fs::create_file(path) {
        Ok(file) => Ok(file),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) =>
        {
            crate::private_fs::open_file(path, true)
        }
        Err(error) => Err(error),
    }
}
const MAX_REGISTRY_STATE_BYTES: usize = 256 * 1024 * 1024;

impl Store {
    #[cfg(test)]
    pub fn open(path: &Path, protected: &[PathBuf]) -> Result<Self> {
        Self::open_and_load(path, protected).map(|(store, _)| store)
    }

    pub fn open_and_load(path: &Path, protected: &[PathBuf]) -> Result<(Self, State)> {
        let path = parent_normalized(path)?;
        protect_registry(&path, protected)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let path = sqlite::validate_parent(&path, ExistingDirNoAcl)?;
        let lock = open_or_create(&sqlite::sibling(&path, ".owner.lock"))?;
        let lock = crate::private_fs::ExclusiveLock::acquire(lock, "source_registry")
            .context("source registry already owned")?;
        if !path.try_exists()? {
            crate::private_fs::create_file(&path)?;
        }
        // Authenticate the stopped registry before permitting SQLite recovery.
        let snapshot = sqlite::snapshot(&path, ExistingDirNoAcl)?;
        let version: u32 = snapshot
            .db
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(version <= 1, "unsupported source registry version");
        let state = if version == 0 {
            let count: u32 = snapshot.db.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table'",
                [],
                |r| r.get(0),
            )?;
            ensure!(count == 0, "unrecognized source registry");
            State::default()
        } else {
            Self::read(&snapshot.db)?
        };
        drop(snapshot);
        let db = sqlite::open_exclusive(&path, ExistingDirNoAcl, &lock)?;
        if version == 0 {
            db.execute_batch("BEGIN IMMEDIATE; CREATE TABLE snapshot(id INTEGER PRIMARY KEY CHECK(id=1),json TEXT NOT NULL); PRAGMA user_version=1; COMMIT;")?;
        }
        Ok((Self { db, _lock: lock }, state))
    }
    // SQLite defers rollback until the first read. Recover the original only
    // after all registries pass admission, before live read-only inspection.
    pub(super) fn finish_recovery(&self) -> Result<()> {
        let version: u32 = self.db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(version == 1, "unsupported source registry version");
        Ok(())
    }
    #[cfg(test)]
    pub fn reject_writes(&self) {
        self.db.execute_batch("PRAGMA query_only=ON").unwrap();
    }
    #[cfg(test)]
    pub fn load(&self) -> Result<State> {
        Self::read(&self.db)
    }
    fn read(db: &Connection) -> Result<State> {
        let data = read_document(db, MAX_REGISTRY_STATE_BYTES)?;
        let state: State = data
            .map(|s| crate::config_io::parse_json(s.as_bytes()).context("corrupt source registry"))
            .unwrap_or_else(|| Ok(State::default()))?;
        for (id, r) in &state.records {
            validate_saved_record(id, r)?;
            ensure!(r.revision > 0, "corrupt source revision");
            ensure!(
                r.removed() || super::hash(r.document.as_bytes()) == r.hash,
                "corrupt source document hash"
            );
        }
        Ok(state)
    }
    pub(super) fn save_owner(&mut self, owner: &str, state: &State) -> Result<()> {
        let mut saved = state.clone();
        saved.records.retain(|_, record| {
            record.owner == owner && record.candidate.lifetime == super::Lifetime::Persistent
        });
        self.save(&saved)
    }
    pub fn save(&mut self, state: &State) -> Result<()> {
        let bytes = serde_json::to_string(state)?;
        crate::limits::check(
            bytes.len(),
            MAX_REGISTRY_STATE_BYTES,
            "registry size limit",
            "hardcoded_registry_state_bytes",
        )?;
        let tx = self.db.transaction()?;
        tx.execute("INSERT INTO snapshot(id,json) VALUES (1,?1) ON CONFLICT(id) DO UPDATE SET json=excluded.json",[bytes])?;
        tx.commit()?;
        Ok(())
    }
}
fn validate_saved_record(id: &str, record: &Record) -> Result<()> {
    ensure!(
        id == record.id && uuid::Uuid::parse_str(id).is_ok(),
        "corrupt source identity"
    );
    ensure!(
        record.candidate.lifetime == super::Lifetime::Persistent,
        "invalid saved source lifetime"
    );
    Ok(())
}

pub(super) fn inspect_for_listener(
    path: &Path,
    owner: &str,
    listener: &super::ListenerConfig,
) -> Result<serde_json::Value> {
    inspect_saved(path, MAX_REGISTRY_STATE_BYTES, Some((owner, listener)))
}

#[cfg(test)]
pub fn inspect(path: &Path) -> Result<serde_json::Value> {
    inspect_with_limit(path, MAX_REGISTRY_STATE_BYTES)
}

#[cfg(test)]
fn inspect_with_limit(path: &Path, max_bytes: usize) -> Result<serde_json::Value> {
    inspect_saved(path, max_bytes, None)
}

type Endpoint<'a> = (&'a str, &'a super::ListenerConfig);

fn inspect_saved(
    path: &Path,
    max_bytes: usize,
    endpoint: Option<Endpoint<'_>>,
) -> Result<serde_json::Value> {
    let path = parent_normalized(path)?;
    sqlite::inspect(
        &path,
        ExistingDirNoAcl,
        &sqlite::sibling(&path, ".owner.lock"),
        |db| inspect_connection(db, max_bytes, endpoint),
    )
}

fn read_document(db: &Connection, limit: usize) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    let column = sqlite::document_column("json", limit);
    Ok(db
        .query_row(
            &format!("SELECT {column} FROM snapshot WHERE id=1"),
            [],
            |row| {
                sqlite::read_document(
                    row,
                    0,
                    limit,
                    "registry size limit",
                    "hardcoded_registry_state_bytes",
                )
            },
        )
        .optional()?)
}

fn inspect_connection(
    db: &Connection,
    max_bytes: usize,
    endpoint: Option<Endpoint<'_>>,
) -> Result<serde_json::Value> {
    let version: u32 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(version == 1, "unsupported source registry version");
    let data = read_document(db, max_bytes)?;
    #[derive(Default, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Snapshot<'a> {
        generation: u64,
        #[serde(borrow)]
        records: BTreeMap<String, &'a serde_json::value::RawValue>,
    }
    // Validate framing and duplicate keys throughout. Check numeric precision
    // when decoding each opaque record so one bad revision stays local.
    let state: Snapshot<'_> = data
        .as_deref()
        .map(|s| {
            crate::strict_json::raw(s.as_bytes())
                .map_err(|error| crate::config_io::ParseError::Json(error.line()))
                .context("corrupt source registry")
        })
        .transpose()?
        .unwrap_or_default();
    let mut sources = Vec::new();
    for (id, raw) in state.records {
        // Keep unknown settings opaque and omit untrusted document and error text.
        let source = match crate::config_io::parse_json::<Record>(raw.get().as_bytes()) {
            Ok(record) if validate_saved_record(&id, &record).is_ok() => {
                inspect_source(&record, endpoint)
            }
            _ => serde_json::json!({
                "id": uuid::Uuid::parse_str(&id).ok().map(|_| id),
                "tools": null,
                "tools_error": "saved_record_invalid"
            }),
        };
        sources.push(source);
    }
    Ok(serde_json::json!({"generation":state.generation,"sources":sources}))
}

fn inspect_source(record: &Record, endpoint: Option<Endpoint<'_>>) -> serde_json::Value {
    let mut source = serde_json::json!({"id":record.id,"name":record.candidate.name,"owner":record.owner,"revision":record.revision,"targets":record.targets,"disabled":record.disabled,"removed":record.removed(),"spec_hash":record.hash});
    if record.removed() && endpoint.is_none_or(|(owner, _)| record.owner == owner) {
        source["tools"] = serde_json::json!([]);
        return source;
    }
    let tools = (|| -> Result<_> {
        if let Some((owner, listener)) = endpoint {
            record.validate_for_listener(owner, listener)?;
        }
        ensure!(
            record.format == super::FORMAT,
            "unsupported saved source format"
        );
        ensure!(
            super::hash(record.document.as_bytes()) == record.hash,
            "corrupt source document hash"
        );
        super::import::build(&record.candidate, record.document.as_bytes())
    })();
    match tools {
        Ok(built) => {
            record.describe_provider(&mut source);
            source["omitted_operations"] = serde_json::json!(built.issues);
            source["tools"] = built.tools.into_iter().map(|tool| serde_json::json!({"name":tool.name,"method":tool.method,"path":tool.path})).collect();
        }
        Err(_) => {
            // Do not turn an unreadable inventory into a successful empty list
            // or expose untrusted schema/error prose in operator diagnostics.
            source["tools"] = serde_json::Value::Null;
            source["tools_error"] = "saved_catalog_invalid".into();
        }
    }
    source
}

#[cfg(test)]
mod tests {
    #[test]
    fn duplicate_descriptor_cannot_retain_registry_ownership_after_store_drops() {
        let directory = crate::private_fs::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite");
        let store = super::Store::open(&path, &[]).unwrap();
        let duplicate = store._lock.try_clone().unwrap();
        assert!(super::Store::open(&path, &[]).is_err());
        drop(store);
        let reopened = super::Store::open(&path, &[]).unwrap();
        drop(duplicate);
        assert!(super::Store::open(&path, &[]).is_err());
        drop(reopened);
        super::Store::open(&path, &[]).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn registry_parent_rejects_inheritable_grants_before_file_creation() {
        let parent = crate::private_fs::tempdir().unwrap();
        for (grant, allowed, name) in [
            ("everyone allow read,write,execute", true, "allowed.sqlite"),
            (
                "everyone allow read,write,execute,file_inherit,directory_inherit",
                false,
                "blocked.sqlite",
            ),
        ] {
            assert!(
                std::process::Command::new("/bin/chmod")
                    .arg("+a")
                    .arg(grant)
                    .arg(parent.path())
                    .status()
                    .unwrap()
                    .success()
            );
            let path = parent.path().join(name);
            let result = super::Store::open(&path, &[]);
            assert_eq!(result.is_ok(), allowed);
            if !allowed {
                assert!(!path.exists());
                assert!(!parent.path().join(format!("{name}.owner.lock")).exists());
            }
            drop(result);
        }
    }

    use super::*;
    use serde_json::{Value, json};

    fn record(number: u128, name: &str, document: &Value) -> Record {
        let document = document.to_string();
        Record {
            built: None,
            id: uuid::Uuid::from_u128(number).to_string(),
            owner: "toolbox".into(),
            candidate: serde_json::from_value(json!({"name":name,"spec_url":"https://api.example.com/openapi.json","lifetime":"persistent"})).unwrap(),
            targets: vec!["toolbox".into()],
            revision: 1,
            hash: super::super::hash(document.as_bytes()),
            document,
            format: super::super::FORMAT,
            accepted_at: 1,
            updated_at: 1,
            disabled: None,
        }
    }

    #[test]
    fn inspect_rejects_snapshots_exceeding_the_registry_size_limit() {
        let directory = crate::private_fs::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite");
        let mut store = Store::open(&path, &[]).unwrap();
        let document = json!({"openapi":"3.0.3","servers":[{"url":"https://api.example.com"}],"paths":{"/read":{"get":{}}}});
        let saved = record(1, "oversized", &document);
        let state = State {
            generation: 1,
            records: [(saved.id.clone(), saved)].into_iter().collect(),
        };
        store.save(&state).unwrap();
        let before = std::fs::read(&path).unwrap();
        let error = inspect_with_limit(&path, 16).unwrap_err().to_string();
        assert!(error.contains("registry size limit"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(inspect(&path).unwrap()["sources"][0]["name"], "oversized");
    }

    #[cfg(unix)]
    #[test]
    fn readonly_registry_supports_inspection_but_cannot_admit_a_writer() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::private_fs::tempdir().unwrap();
        let path = dir.path().join("registry.sqlite");
        drop(Store::open(&path, &[]).unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        inspect(&path).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&path).is_err() {
            assert!(Store::open(&path, &[]).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn registry_limit_counts_utf8_document_bytes_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::private_fs::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.path().join("registry.sqlite");
        let mut store = Store::open(&path, &[]).unwrap();
        store
            .db
            .execute_batch("PRAGMA journal_mode=PERSIST")
            .unwrap();
        let saved = record(2, "example", &json!({"title":"\u{e9}".repeat(512)}));
        let state = State {
            generation: 1,
            records: [(saved.id.clone(), saved)].into_iter().collect(),
        };
        let limit = serde_json::to_vec(&state).unwrap().len();
        store.save(&state).unwrap();
        store.save(&state).unwrap();
        drop(store);
        let journal = sqlite::sibling(&path, "-journal");
        let before = std::fs::read(&journal).unwrap();
        assert!(before.len() > limit);
        assert_eq!(inspect_with_limit(&path, limit).unwrap()["generation"], 1);
        assert!(inspect_with_limit(&path, limit - 1).is_err());
        assert_eq!(std::fs::read(journal).unwrap(), before);
    }

    #[test]
    fn registry_limits_use_utf8_even_in_utf16_databases() {
        for encoding in ["UTF-16le", "UTF-16be"] {
            let db = Connection::open_in_memory().unwrap();
            db.pragma_update(None, "encoding", encoding).unwrap();
            db.execute_batch("CREATE TABLE snapshot(id INTEGER PRIMARY KEY, json TEXT)")
                .unwrap();
            for text in [
                "1234567890".to_owned(),
                serde_json::to_string(&"\u{6f22}".repeat(20)).unwrap(),
            ] {
                db.execute("INSERT OR REPLACE INTO snapshot VALUES(1,?1)", [&text])
                    .unwrap();
                assert_eq!(
                    read_document(&db, text.len()).unwrap().as_ref(),
                    Some(&text)
                );
                assert!(read_document(&db, text.len() - 1).is_err());
            }
        }
    }

    #[test]
    fn corrupt_snapshot_diagnostics_omit_values_on_both_read_paths() {
        let directory = crate::private_fs::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite");
        let store = Store::open(&path, &[]).unwrap();
        store
            .db
            .execute(
                "INSERT INTO snapshot VALUES(1,?1)",
                [r#"{"generation":"PRIVATE_VALUE","records":{}}"#],
            )
            .unwrap();
        drop(store);
        for error in [
            inspect(&path).unwrap_err(),
            Store::open(&path, &[]).err().unwrap(),
        ] {
            assert!(error.is::<crate::config_io::ParseError>());
            assert!(
                !format!("{error:?} {}", crate::terminal_error(&error)).contains("PRIVATE_VALUE")
            );
        }
    }

    #[test]
    fn nested_duplicate_settings_block_registry_admission_and_inspection() {
        let directory = crate::private_fs::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite");
        let store = Store::open(&path, &[]).unwrap();
        let saved = record(1, "saved", &json!({}));
        let text = serde_json::to_string(&State {
            generation: 1,
            records: [(saved.id.clone(), saved)].into_iter().collect(),
        })
        .unwrap()
        .replace(r#""candidate":{"#, r#""candidate":{"name":"other","#);
        store
            .db
            .execute("INSERT INTO snapshot VALUES(1,?1)", [&text])
            .unwrap();
        drop(store);
        assert!(inspect(&path).is_err());
        assert!(Store::open(&path, &[]).is_err());
    }

    #[test]
    fn incompatible_records_are_isolated_only_for_read_only_inspection() {
        let directory = crate::private_fs::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite");
        let store = Store::open(&path, &[]).unwrap();
        let document = json!({"openapi":"3.0.3","servers":[{"url":"https://api.example.com"}],"paths":{"/read":{"get":{}}}});
        let good = record(1, "good", &document);
        let bad = record(2, "incompatible", &document);
        let mut oversized = serde_json::to_value(&bad).unwrap();
        oversized["revision"] = json!("OVERSIZED");
        let raw =
            json!({"generation":2,"records":{(good.id.clone()):good,(bad.id.clone()):oversized}})
                .to_string()
                .replace(r#""OVERSIZED""#, "18446744073709551616");
        store
            .db
            .execute("INSERT INTO snapshot(id,json) VALUES(1,?1)", [raw])
            .unwrap();
        let files = || {
            ["", "-journal", "-wal", "-shm"]
                .map(|suffix| std::fs::read(sqlite::sibling(&path, suffix)).ok())
        };
        let before = files();
        assert!(store.load().is_err());
        let shown = inspect(&path).unwrap();
        assert_eq!(shown["sources"][0]["tools"][0]["path"], "/read");
        assert_eq!(shown["sources"][1]["tools_error"], "saved_record_invalid");
        assert_eq!(files(), before);
        for patch in [
            json!({"lifetime":null}),
            json!({"lifetime":"process"}),
            json!({"visibility":"process"}),
            json!({"targets":["reader"]}),
            json!({"base_url":"https://private.invalid/SECRET"}),
            json!({"selection":{"unknown":"SECRET"}}),
            json!({"provider":{"id":"curated","settings":{"unknown_setting":"x-SECRET"}}}),
            json!({"provider":{"id":"curated","settings":{"http_cache_enabled":true}}}),
        ] {
            let mut encoded = serde_json::to_value(&bad).unwrap();
            let candidate = encoded["candidate"].as_object_mut().unwrap();
            for (key, value) in patch.as_object().unwrap() {
                if value.is_null() {
                    candidate.remove(key);
                } else {
                    candidate.insert(key.clone(), value.clone());
                }
            }
            let data =
                json!({"generation":2,"records":{(good.id.clone()):good,(bad.id.clone()):encoded}});
            store
                .db
                .execute(
                    "INSERT OR REPLACE INTO snapshot(id,json) VALUES(1,?1)",
                    [data.to_string()],
                )
                .unwrap();
            let before = std::fs::read(&path).unwrap();
            assert!(store.load().is_err());
            let shown = inspect(&path).unwrap();
            assert_eq!(shown["sources"][0]["tools"][0]["path"], "/read");
            assert_eq!(
                shown["sources"][1],
                json!({"id":bad.id,"tools":null,"tools_error":"saved_record_invalid"})
            );
            assert!(!shown.to_string().contains("SECRET"));
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        // Non-UUID and mismatched map keys are isolated without leaking arbitrary key text.
        let mismatched_key = uuid::Uuid::from_u128(99).to_string();
        for (bad_key, expected_id) in [
            ("not-a-uuid-SECRET".to_owned(), Value::Null),
            (mismatched_key.clone(), json!(mismatched_key)),
        ] {
            let data =
                json!({"generation":2,"records":{(good.id.clone()):good,(bad_key):bad.clone()}});
            store
                .db
                .execute(
                    "INSERT OR REPLACE INTO snapshot(id,json) VALUES(1,?1)",
                    [data.to_string()],
                )
                .unwrap();
            let before = std::fs::read(&path).unwrap();
            assert!(store.load().is_err());
            let shown = inspect(&path).unwrap();
            let invalid = shown["sources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["tools_error"] == "saved_record_invalid")
                .unwrap();
            assert_eq!(
                invalid,
                &json!({"id":expected_id,"tools":null,"tools_error":"saved_record_invalid"})
            );
            assert!(!shown.to_string().contains("SECRET"));
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        // Revision zero is rejected on startup load but still shown during read-only inspection.
        let mut zero_rev = bad.clone();
        zero_rev.revision = 0;
        let data = json!({"generation":2,"records":{(good.id.clone()):good,(zero_rev.id.clone()):zero_rev}});
        store
            .db
            .execute(
                "INSERT OR REPLACE INTO snapshot(id,json) VALUES(1,?1)",
                [data.to_string()],
            )
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let Err(error) = store.load() else {
            panic!("revision zero must fail startup load");
        };
        assert!(
            error.to_string().contains("corrupt source revision"),
            "{error}"
        );
        let shown = inspect(&path).unwrap();
        let shown_zero = shown["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == zero_rev.id)
            .unwrap();
        assert_eq!(shown_zero["revision"], 0);
        assert_eq!(shown_zero["tools"][0]["path"], "/read");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn saved_inventory_preserves_selection_and_scopes_failures_without_mutation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite");
        let mut store = Store::open(&path, &[]).unwrap();
        let document = json!({"openapi":"3.0.3","servers":[{"url":"https://api.example.com"}],"paths":{
            "/api/read":{"get":{"tags":["company"],"description":"PRIVATE_SCHEMA_SENTINEL"}},
            "/api/write":{"post":{"tags":["company"]}},
            "/api/ignored":{"get":{"tags":["other"]}},
            "/outside":{"get":{"tags":["company"]}}
        }});
        let mut selected = record(1, "selected", &document);
        let prefix = "dyn_selected_";
        selected.candidate.selection_mut().include = vec!["/api".into()];
        selected.candidate.selection_mut().tags = vec!["company".into()];
        selected.candidate.selection_mut().include_tools =
            vec![format!("{prefix}_read"), format!("{prefix}_write")];
        selected.candidate.selection_mut().exclude_tools = vec![format!("{prefix}_write")];
        let mut disabled = record(2, "disabled", &document);
        disabled.candidate.selection_mut().include = vec!["/api".into()];
        disabled.candidate.selection_mut().tags = vec!["company".into()];
        disabled.disabled = Some("policy_or_catalog_invalid".into());
        let disabled_prefix = "dyn_disabled_";
        let mut removed = record(3, "removed", &document);
        removed.remove();
        let mut invalid = record(4, "invalid_json", &document);
        invalid.document = "{PRIVATE_SCHEMA_SENTINEL".into();
        invalid.hash = super::super::hash(invalid.document.as_bytes());
        let mut unknown = record(5, "unknown_format", &document);
        unknown.format = super::super::FORMAT + 1;
        let mut corrupt = record(6, "hash_mismatch", &document);
        corrupt.hash = "wrong".into();
        let cyclic = record(
            7,
            "cyclic",
            &json!({"openapi":"3.0.3","paths":{},"components":{"schemas":{"loop":{"$ref":"#/components/schemas/loop"}}}}),
        );
        let mut private = record(8, "private", &document);
        private
            .candidate
            .set_url("https://127.0.0.1/PRIVATE_SCHEMA_SENTINEL".into());
        let mut empty = record(9, "empty", &document);
        empty.candidate.selection_mut().include_tools = vec!["dyn_empty__absent".into()];
        let state = State {
            generation: 7,
            records: [
                private,
                empty,
                selected.clone(),
                disabled,
                removed,
                invalid,
                unknown,
                corrupt,
                cyclic,
            ]
            .into_iter()
            .map(|record| (record.id.clone(), record))
            .collect(),
        };
        store.save(&state).unwrap();
        let contents = || {
            std::fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    (
                        path.file_name().unwrap().to_owned(),
                        std::fs::read(path).unwrap(),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = contents();
        // Keep the write owner's exclusive lock held throughout inspection.
        assert!(Store::open(&path, &[]).is_err());
        let shown = inspect(&path).unwrap();
        assert_eq!(contents(), before);
        assert_eq!(shown["generation"], 7);
        assert_eq!(shown["sources"].as_array().unwrap().len(), 9);
        assert!(!shown.to_string().contains("PRIVATE_SCHEMA_SENTINEL"));
        let source = |name: &str| {
            shown["sources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|source| source["name"] == name)
                .unwrap()
        };
        assert_eq!(
            source("selected"),
            &json!({"id":selected.id,"name":"selected","owner":"toolbox","revision":1,"targets":["toolbox"],"disabled":null,"removed":false,"spec_hash":selected.hash,"tools":[{"name":format!("{prefix}_read"),"method":"GET","path":"/api/read"}],"omitted_operations":[]})
        );
        assert_eq!(
            source("disabled")["tools"],
            json!([
                {"name":format!("{disabled_prefix}_read"),"method":"GET","path":"/api/read"},
                {"name":format!("{disabled_prefix}_write"),"method":"POST","path":"/api/write"}
            ])
        );
        assert_eq!(source("disabled")["disabled"], "policy_or_catalog_invalid");
        assert_eq!(source("removed")["tools"], json!([]));
        assert!(source("removed").get("tools_error").is_none());
        for name in [
            "invalid_json",
            "unknown_format",
            "hash_mismatch",
            "cyclic",
            "private",
            "empty",
        ] {
            assert_eq!(source(name)["tools"], Value::Null);
            assert_eq!(source(name)["tools_error"], "saved_catalog_invalid");
        }
    }
}
