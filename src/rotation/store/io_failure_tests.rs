//! Exercise SQLite's real rollback/recovery after write, fsync and capacity
//! errors. A failed checkpoint must not erase committed financial obligations.
use super::*;
use test_vfs::{Failure, arm, install};

fn reopen(dir: &Path, id: &str) -> Store {
    Store::open(&dir.join("state"), &dir.join("key"), id).unwrap()
}
fn assert_consistent(store: &Store) {
    assert_eq!(
        store
            .db
            .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(
        store
            .db
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
        0
    );
}
fn reservation(store: &Store, id: &str) -> i64 {
    let resolved: bool = store
        .db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM outgoing WHERE id=?1 AND state='RESOLVED')",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    if resolved {
        0
    } else {
        store.preparation_intent(id).unwrap().cost_zatoshis as i64
    }
}

#[test]
fn address_snapshot_saves_when_the_optional_scan_projection_is_malformed() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"initial",
    )
    .unwrap();
    store
        .db
        .execute(
            "INSERT OR REPLACE INTO treasury_sync VALUES (1,'malformed')",
            [],
        )
        .unwrap();
    assert_eq!(
        store
            .save_derived_address_snapshot(1, b"address snapshot")
            .unwrap(),
        2
    );
    assert_eq!(store.snapshot().unwrap().1.as_slice(), b"address snapshot");
}

#[tokio::test]
async fn failed_low_balance_write_returns_error_without_publishing_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"initial",
    )
    .unwrap();
    let id = store.id().to_owned();
    let pool = test_support::declare_two_reserves(&mut store, "pool", "2", Some(U256::from(1)), 0)
        .unwrap();
    let wallet = store.funding_jobs().unwrap().remove(0).wallet_id;
    store
        .db
        .execute("UPDATE wallets SET role='ACTIVE' WHERE id=?1", [&wallet])
        .unwrap();
    install(&mut store);
    let capacity = store.capacity_changes(&pool);
    let changed = capacity.notified();
    tokio::pin!(changed);
    changed.as_mut().enable();

    let fault = arm(&dir.path().join("state/state.sqlite-wal"), Failure::Write);
    let error = store.low_balance(&pool, &wallet).unwrap_err();
    assert!(fault.fired());
    assert_eq!(
        error
            .downcast_ref::<rusqlite::Error>()
            .unwrap()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::SystemIoFailure)
    );
    assert!(!store.active_insufficient_funds.contains_key(&pool));
    assert!(futures_util::poll!(&mut changed).is_pending());
    drop(fault);
    drop(store);

    let store = reopen(dir.path(), &id);
    let flags: (bool, bool) = store
        .db
        .query_one(
            "SELECT low_balance,refresh_pending FROM wallets WHERE id=?1",
            [&wallet],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(flags, (false, false));
}

#[test]
fn failed_wal_write_or_sync_never_partially_prepares_or_releases_reservation() {
    for kind in [Failure::Write, Failure::Sync] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"initial",
        )
        .unwrap();
        let id = store.id().to_owned();
        install(&mut store);
        store
            .accept_preparation("operation", None, 100, None)
            .unwrap();
        let before = store.snapshot().unwrap().0;
        let fault = arm(&dir.path().join("state/state.sqlite-wal"), kind);
        let error = store
            .prepare(
                "operation",
                before,
                b"prepared-wallet",
                b"exact-signed-bytes",
            )
            .unwrap_err();
        assert!(fault.fired());
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .unwrap()
                .sqlite_error_code(),
            Some(rusqlite::ErrorCode::SystemIoFailure)
        );
        drop(fault);
        drop(store);
        let mut store = reopen(dir.path(), &id);
        assert_consistent(&store);
        assert_eq!(reservation(&store, "operation"), 100);
        // A sync error may leave a complete WAL commit readable. Either outcome
        // must be atomic; never interpret the error as proof of no preparation.
        let pending = store.operation_pending("operation").unwrap();
        assert_eq!(store.snapshot().unwrap().0, before + i64::from(pending));
        if pending {
            assert_eq!(
                &*store.prepared_bytes("operation").unwrap(),
                b"exact-signed-bytes"
            );
            assert_eq!(&*store.snapshot().unwrap().1, b"prepared-wallet");
            assert!(
                store
                    .prepare("operation", before, b"other", b"replacement")
                    .is_err()
            );
        } else {
            assert_eq!(&*store.snapshot().unwrap().1, b"initial");
        }
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT COALESCE(SUM(attempts),0) FROM treasury_operations",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }
}

#[test]
fn failed_checkpoint_retains_committed_bytes_and_liability_after_reopen() {
    for kind in [Failure::Write, Failure::Sync] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(
            &dir.path().join("state"),
            &dir.path().join("key"),
            1,
            b"initial",
        )
        .unwrap();
        let id = store.id().to_owned();
        install(&mut store);
        store
            .db
            .execute_batch("PRAGMA wal_autocheckpoint=0")
            .unwrap();
        store
            .accept_preparation("operation", None, 100, None)
            .unwrap();
        store
            .prepare("operation", 1, b"prepared-wallet", b"exact-signed-bytes")
            .unwrap();
        let fault = arm(&dir.path().join("state/state.sqlite"), kind);
        assert!(
            store
                .db
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .is_err()
        );
        assert!(fault.fired());
        drop(fault);
        drop(store);
        let store = reopen(dir.path(), &id);
        assert_consistent(&store);
        assert_eq!(reservation(&store, "operation"), 100);
        assert_eq!(
            &*store.prepared_bytes("operation").unwrap(),
            b"exact-signed-bytes"
        );
        assert_eq!(&*store.snapshot().unwrap().1, b"prepared-wallet");
    }
}

#[test]
fn sqlite_full_rolls_back_preparation_without_releasing_existing_funds() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(
        &dir.path().join("state"),
        &dir.path().join("key"),
        1,
        b"initial",
    )
    .unwrap();
    let id = store.id().to_owned();
    store
        .accept_preparation("operation", None, 100, None)
        .unwrap();
    let pages: i64 = store
        .db
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    store
        .db
        .pragma_update(None, "max_page_count", pages)
        .unwrap();
    let error = store
        .prepare("operation", 1, &vec![3; 1024 * 1024], b"signed")
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<rusqlite::Error>()
            .unwrap()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::DiskFull)
    );
    drop(store);
    let store = reopen(dir.path(), &id);
    assert_consistent(&store);
    assert_eq!(reservation(&store, "operation"), 100);
    assert!(!store.operation_pending("operation").unwrap());
    assert_eq!(&*store.snapshot().unwrap().1, b"initial");
}

#[test]
fn external_key_parent_must_open_before_creation() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let keys = temp.path().join("keys");
    crate::private_fs::create_dir(&keys).unwrap();
    let dir = temp.path().join("state");
    let key = keys.join("wallet.key");
    fs::set_permissions(&keys, fs::Permissions::from_mode(0o300)).unwrap();
    // Privileged users may still open the directory.
    if File::open(&keys).is_err() {
        assert!(Store::create(&dir, &key, 1, b"fixture").is_err());
        assert!(!dir.exists() && !key.exists());
    }
    fs::set_permissions(&keys, fs::Permissions::from_mode(0o700)).unwrap();
    Store::create(&dir, &key, 1, b"fixture").unwrap();
}

#[test]
fn cache_journal_cannot_become_an_external_wallet_key() {
    for existing in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("http-cache");
        crate::private_fs::create_dir(&cache).unwrap();
        let db = cache.join("discovery-v1.sqlite");
        if existing {
            crate::private_fs::create_file(&db).unwrap();
            sqlite::open_shared(&db, std::time::Duration::ZERO, None)
                .unwrap()
                .execute_batch("CREATE TABLE entries(k TEXT)")
                .unwrap();
        }
        let key = sqlite::sibling(&db, "-journal");
        let dir = temp.path().join("state");
        assert!(Store::create(&dir, &key, 1, b"fixture").is_err());
        assert!(!dir.exists() && !key.exists());
        assert_eq!(db.exists(), existing);
    }
}

#[test]
fn reserved_external_key_names_are_creation_only() {
    let temp = tempfile::tempdir().unwrap();
    let keys = temp.path().join("keys");
    crate::private_fs::create_dir(&keys).unwrap();
    let dir = temp.path().join("state");
    for name in [
        "owner.lock",
        "state.sqlite",
        "state.sqlite-journal",
        "state.sqlite-wal",
        "state.sqlite-shm",
        "registry.sqlite",
        "registry.sqlite-journal",
        "registry.sqlite-wal",
        "registry.sqlite-shm",
        "discovery-v1.sqlite",
        "discovery-v1.sqlite-journal",
        "discovery-v1.sqlite-wal",
        "discovery-v1.sqlite-shm",
        "backup.json",
        "backup.json.tmp",
    ] {
        let key = keys.join(name);
        assert!(Store::create(&dir, &key, 1, b"fixture").is_err());
        assert!(!dir.exists() && !key.exists());
        assert_eq!(keys.read_dir().unwrap().count(), 0);
    }
    let original = keys.join("custom");
    let store = Store::create(&dir, &original, 1, b"fixture").unwrap();
    let id = store.id().to_owned();
    drop(store);
    let legacy = keys.join("backup.json");
    std::fs::rename(original, &legacy).unwrap();
    let reopened = Store::open(&dir, &legacy, &id).unwrap();
    assert_eq!(reopened.snapshot().unwrap().1.as_slice(), b"fixture");
}

#[test]
fn deeply_nested_missing_external_key_directory_reports_explicit_error() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("state");
    let key = temp.path().join("missing").join("nested").join("store.key");
    let err = Store::create(&dir, &key, 1, b"fixture")
        .err()
        .expect("missing nested key parent must fail");
    assert!(
        err.to_string()
            .contains("create the external key directory before initialization"),
        "expected explicit missing-directory error, got {err:#}"
    );
    assert!(!dir.exists());
    assert!(!temp.path().join("missing").exists());
}
