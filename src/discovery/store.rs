//! Single serialized registry snapshot; no wallet material or network activity.
use super::{Record, State};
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
    if path.exists() {
        return Ok(path.canonicalize()?);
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
        protect_one(
            &PathBuf::from(format!("{}{suffix}", path.display())),
            protected,
        )?;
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

// Both admission and inspection must see each saved identity exactly once.
// Inspection borrows raw records so one incompatible entry can stay isolated.
pub(super) fn unique_records<'de, D, V>(de: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: serde::Deserialize<'de>,
{
    struct Records<V>(std::marker::PhantomData<V>);

    impl<'de, V: serde::Deserialize<'de>> serde::de::Visitor<'de> for Records<V> {
        type Value = BTreeMap<String, V>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of unique source IDs")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut records = BTreeMap::new();
            while let Some(id) = map.next_key::<String>()? {
                let std::collections::btree_map::Entry::Vacant(entry) = records.entry(id) else {
                    return Err(serde::de::Error::custom("duplicate source ID"));
                };
                entry.insert(map.next_value()?);
            }
            Ok(records)
        }
    }

    de.deserialize_map(Records(std::marker::PhantomData))
}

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
        crate::private_fs::parent_acl(path.parent().context("registry parent missing")?)?;
        check_sidecars(&path)?;
        let lock = open_or_create(&PathBuf::from(format!("{}.owner.lock", path.display())))?;
        let lock = crate::private_fs::ExclusiveLock::acquire(lock, "source_registry")
            .context("source registry already owned")?;
        check_sidecars(&path)?;
        drop(open_or_create(&path)?);
        // SQLite can recover a journal on the first read. Decode the stopped
        // registry under ownership before allowing recovery on the original.
        let snapshot = crate::rotation::store::preflight::snapshot_named(
            path.parent().context("registry parent missing")?,
            path.file_name()
                .and_then(|name| name.to_str())
                .context("invalid registry name")?,
        )?;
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
        let db = Connection::open(&path)?;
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
        use rusqlite::OptionalExtension;
        let data: Option<String> = db
            .query_row("SELECT json FROM snapshot WHERE id=1", [], |r| r.get(0))
            .optional()?;
        let state: State = data
            .map(|s| {
                crate::limits::check(
                    s.len(),
                    MAX_REGISTRY_STATE_BYTES,
                    "registry size limit",
                    "hardcoded_registry_state_bytes",
                )?;
                serde_json::from_str(&s).context("corrupt source registry")
            })
            .unwrap_or_else(|| Ok(State::default()))?;
        for (id, r) in &state.records {
            validate_saved_record(id, r)?;
            ensure!(r.revision > 0, "corrupt source revision");
            ensure!(
                r.removed || super::hash(r.document.as_bytes()) == r.hash,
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

pub fn inspect(path: &Path) -> Result<serde_json::Value> {
    inspect_with_limit(path, MAX_REGISTRY_STATE_BYTES)
}

fn check_sidecars(path: &Path) -> Result<()> {
    for suffix in ["-journal", "-wal", "-shm"] {
        crate::private_fs::check_sqlite_sidecar(&PathBuf::from(format!(
            "{}{suffix}",
            path.display()
        )))?;
    }
    Ok(())
}

fn inspect_with_limit(path: &Path, max_bytes: usize) -> Result<serde_json::Value> {
    crate::private_fs::check_sqlite_database(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    crate::private_fs::parent_acl(parent)?;
    check_sidecars(path)?;
    let parent = parent.canonicalize()?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid registry name")?;
    let database = parent.join(file_name);
    let lock_path = PathBuf::from(format!("{}.owner.lock", database.display()));
    let stopped_lock = match crate::private_fs::open_file(&lock_path, false) {
        Ok(file) => match crate::private_fs::ExclusiveLock::try_reader(file, "source_registry") {
            Ok(lock) => Some(lock),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(error) => return Err(error.into()),
        },
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    if let Some(_lock) = stopped_lock {
        // When stopped, inspect under ownership via preflight so hot rollback
        // journals recover privately and WAL registries do not create -shm.
        let snapshot = crate::rotation::store::preflight::snapshot_named(&parent, file_name)?;
        return inspect_connection(&snapshot.db, max_bytes);
    }
    let db = Connection::open_with_flags(
        &database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    inspect_connection(&db, max_bytes)
}

fn inspect_connection(db: &Connection, max_bytes: usize) -> Result<serde_json::Value> {
    let version: u32 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(version == 1, "unsupported source registry version");
    use rusqlite::OptionalExtension;
    let data: Option<String> = db
        .query_row("SELECT json FROM snapshot WHERE id=1", [], |r| r.get(0))
        .optional()?;
    #[derive(Default, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Snapshot<'a> {
        generation: u64,
        #[serde(borrow, deserialize_with = "unique_records")]
        records: BTreeMap<String, &'a serde_json::value::RawValue>,
    }
    let state: Snapshot<'_> = data
        .as_deref()
        .map(|s| {
            crate::limits::check(
                s.len(),
                max_bytes,
                "registry size limit",
                "hardcoded_registry_state_bytes",
            )?;
            serde_json::from_str(s).map_err(anyhow::Error::from)
        })
        .transpose()?
        .unwrap_or_default();
    let mut sources = Vec::new();
    for (id, raw) in state.records {
        // Keep unknown settings opaque and omit untrusted document and error text.
        let source = match serde_json::from_str::<Record>(raw.get()) {
            Ok(record) if validate_saved_record(&id, &record).is_ok() => inspect_source(&record),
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

fn inspect_source(record: &Record) -> serde_json::Value {
    let mut source = serde_json::json!({"id":record.id,"name":record.candidate.name,"owner":record.owner,"revision":record.revision,"targets":record.targets,"disabled":record.disabled,"removed":record.removed,"spec_hash":record.hash});
    if let Some(provider) = &record.candidate.provider {
        source["provider_id"] = serde_json::json!(provider.id);
        source["schema"] = serde_json::json!({"kind": if record.candidate.remote_spec().is_some() { "remote" } else { "bundled" }, "reference": provider.settings.spec});
    }
    if record.removed {
        source["tools"] = serde_json::json!([]);
        return source;
    }
    let tools = (|| -> Result<_> {
        ensure!(
            record.format == super::FORMAT,
            "unsupported saved source format"
        );
        ensure!(
            super::hash(record.document.as_bytes()) == record.hash,
            "corrupt source document hash"
        );
        super::import::saved_tools(&record.candidate, record.document.as_bytes())
    })();
    match tools {
        Ok(built) => {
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
            candidate: serde_json::from_value(json!({"name":name,"spec_url":"https://offline.invalid/openapi.json","lifetime":"persistent"})).unwrap(),
            targets: vec!["toolbox".into()],
            revision: 1,
            hash: super::super::hash(document.as_bytes()),
            document,
            format: super::super::FORMAT,
            accepted_at: 1,
            updated_at: 1,
            removed: false,
            disabled: None,
        }
    }

    #[test]
    fn inspect_rejects_snapshots_exceeding_the_registry_size_limit() {
        let directory = crate::private_fs::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite");
        let mut store = Store::open(&path, &[]).unwrap();
        let document = json!({"openapi":"3.0.3","paths":{"/read":{"get":{}}}});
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

    #[test]
    fn incompatible_records_are_isolated_only_for_read_only_inspection() {
        let directory = crate::private_fs::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite");
        let store = Store::open(&path, &[]).unwrap();
        let document = json!({"openapi":"3.0.3","paths":{"/read":{"get":{}}}});
        let good = record(1, "good", &document);
        let bad = record(2, "incompatible", &document);
        for patch in [
            json!({"lifetime":null}),
            json!({"lifetime":"process"}),
            json!({"visibility":"server"}),
            json!({"targets":["reader"]}),
            json!({"base_url":"https://private.invalid/SECRET"}),
            json!({"selection":{"unknown":"SECRET"}}),
            json!({"provider":{"id":"curated","settings":{"pricing_key":"x-SECRET"}}}),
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
        selected.candidate.selection.include = vec!["/api".into()];
        selected.candidate.selection.tags = vec!["company".into()];
        selected.candidate.selection.include_tools =
            vec![format!("{prefix}_read"), format!("{prefix}_write")];
        selected.candidate.selection.exclude_tools = vec![format!("{prefix}_write")];
        let mut disabled = record(2, "disabled", &document);
        disabled.candidate.selection.include = vec!["/api".into()];
        disabled.candidate.selection.tags = vec!["company".into()];
        disabled.disabled = Some("policy_or_catalog_invalid".into());
        let disabled_prefix = "dyn_disabled_";
        let mut removed = record(3, "removed", &document);
        removed.removed = true;
        removed.document.clear();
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
        let state = State {
            generation: 7,
            records: [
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
        assert_eq!(shown["sources"].as_array().unwrap().len(), 7);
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
        for name in ["invalid_json", "unknown_format", "hash_mismatch", "cyclic"] {
            assert_eq!(source(name)["tools"], Value::Null);
            assert_eq!(source(name)["tools_error"], "saved_catalog_invalid");
        }
    }
}
