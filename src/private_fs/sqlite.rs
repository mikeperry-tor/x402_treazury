//! Private SQLite files. Only stopped snapshots may open ordinary file
//! descriptors on a database, since closing one releases POSIX locks.
use super::{ExclusiveLock, TempDir};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use std::{
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy)]
pub enum ParentPolicy {
    StrictPrivateDir,
    ExistingDirNoAcl,
}

pub(crate) const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

pub(crate) fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

pub(crate) fn validate_parent(path: &Path, policy: ParentPolicy) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match policy {
        ParentPolicy::StrictPrivateDir => drop(super::directory(parent)?),
        ParentPolicy::ExistingDirNoAcl => super::parent_acl(parent)?,
    }
    let path = parent
        .canonicalize()?
        .join(path.file_name().context("missing database name")?);
    for suffix in SIDECARS {
        super::check_sqlite_sidecar(&sibling(&path, suffix))?;
    }
    Ok(path)
}

pub(crate) fn checked(path: &Path, policy: ParentPolicy) -> Result<PathBuf> {
    let path = validate_parent(path, policy)?;
    super::check_sqlite_database(&path)?;
    Ok(path)
}

fn connect(path: &Path, mode: OpenFlags) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        mode | OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // SQLite can fall back to read-only when the OS denies write access.
    if mode.contains(OpenFlags::SQLITE_OPEN_READ_WRITE) {
        ensure!(
            !db.is_readonly(rusqlite::MAIN_DB)?,
            "private database is read-only"
        );
    }
    Ok(db)
}

/// The owner creates the private file before opening it and retains the
/// lock until after connection close. SQLite must never recreate a lost file.
pub fn open_exclusive(
    path: &Path,
    policy: ParentPolicy,
    _owner: &ExclusiveLock,
) -> Result<Connection> {
    connect(&checked(path, policy)?, OpenFlags::SQLITE_OPEN_READ_WRITE)
}

pub(crate) fn open_shared(
    path: &Path,
    timeout: Duration,
    max_bytes: Option<usize>,
) -> Result<Connection> {
    let path = checked(path, ParentPolicy::StrictPrivateDir)?;
    let db = connect(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(timeout)?;
    if let Some(limit) = max_bytes {
        let page_size: i64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        ensure!(page_size == 4096, "unsupported cache database page size");
        let pages = i64::try_from(limit)? / page_size;
        let actual: i64 =
            db.query_row(&format!("PRAGMA max_page_count={pages}"), [], |r| r.get(0))?;
        ensure!(actual == pages, "cache database exceeds storage limit");
    }
    Ok(db)
}

const INSPECT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn open_readonly(
    path: &Path,
    policy: ParentPolicy,
    timeout: Duration,
) -> Result<Connection> {
    let db = connect(&checked(path, policy)?, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(timeout)?;
    Ok(db)
}

/// Without an owner file a standalone registry can only use live SQLite reads.
pub(crate) fn inspect<T>(
    path: &Path,
    policy: ParentPolicy,
    lock: &Path,
    read: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let guard = match super::open_file(lock, false) {
        Ok(file) => match ExclusiveLock::try_reader(file, "sqlite") {
            Ok(reader) => Some(reader),
            Err(e) if e.kind() == ErrorKind::WouldBlock => None,
            Err(e) => return Err(e.into()),
        },
        Err(e)
            if matches!(policy, ParentPolicy::ExistingDirNoAcl)
                && e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == ErrorKind::NotFound) =>
        {
            None
        }
        Err(e) => return Err(e),
    };
    if guard.is_some() {
        return read(&snapshot(path, policy)?.db);
    }
    let mut db = open_readonly(path, policy, INSPECT_BUSY_TIMEOUT)?;
    let tx = db.transaction()?;
    let result = read(&tx)?;
    tx.commit()?;
    Ok(result)
}

/// Retain the selected row so an oversized revision cannot reveal an older
/// one. CAST uses the database encoding. Only UTF-8 gives the document length.
pub(crate) fn document_column(column: &'static str, limit: usize) -> String {
    format!(
        "CASE WHEN length(CAST({column} AS BLOB)) <= {limit}
        OR (SELECT encoding FROM pragma_encoding) <> 'UTF-8'
        THEN {column} ELSE length(CAST({column} AS BLOB)) END"
    )
}

/// SQLite exposes text as borrowed UTF-8 even for UTF-16 databases.
pub(crate) fn read_document(
    row: &rusqlite::Row<'_>,
    index: usize,
    limit: usize,
    reason: &'static str,
    setting: &'static str,
) -> rusqlite::Result<String> {
    use rusqlite::types::ValueRef;
    let value = row.get_ref(index)?;
    let size = match value {
        ValueRef::Text(bytes) => bytes.len(),
        ValueRef::Integer(n) if n > 0 => usize::try_from(n).unwrap_or(usize::MAX),
        _ => return row.get(index),
    };
    crate::limits::check(size, limit, reason, setting).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(index, value.data_type(), e.into())
    })?;
    row.get(index)
}

pub(crate) struct Snapshot {
    pub db: Connection,
    // SQLite closes before the private temporary directory is removed.
    pub(crate) _directory: Option<TempDir>,
}

impl Snapshot {
    pub(crate) fn into_parts(self) -> (Connection, Option<TempDir>) {
        (self.db, self._directory)
    }
}

/// Caller excludes writers until the snapshot closes.
pub(crate) fn snapshot(path: &Path, policy: ParentPolicy) -> Result<Snapshot> {
    let path = checked(path, policy)?;
    let dir = path.parent().context("missing database parent")?;
    let mut sources = Vec::new();
    for suffix in ["-wal", "-journal"] {
        let sidecar = sibling(&path, suffix);
        if sidecar.try_exists()? {
            let file = super::open_file(&sidecar, false)?;
            let len = file.metadata()?.len();
            if len > 0 {
                sources.push((sidecar, file, len));
            }
        }
    }
    if sources.is_empty() {
        // Immutable mode ignores journals. Use it only on a clean, stopped file.
        let mut uri = reqwest::Url::from_file_path(&path)
            .map_err(|()| anyhow::anyhow!("invalid preflight database path"))?;
        uri.set_query(Some("immutable=1"));
        let db = connect(
            Path::new(uri.as_str()),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        return Ok(Snapshot {
            db,
            _directory: None,
        });
    }
    let file = super::open_file(&path, false)?;
    let len = file.metadata()?.len();
    sources.push((path.clone(), file, len));
    let temporary = match super::tempdir_in(dir) {
        Err(e)
            if e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
                )
            }) =>
        {
            super::tempdir()?
        }
        result => result?,
    };
    // SHM is derived. SQLite rebuilds it from the copied WAL.
    for (source, file, len) in sources {
        let mut destination =
            super::create_file(&temporary.path().join(source.file_name().unwrap()))?;
        ensure!(
            std::io::copy(&mut file.take(len), &mut destination)? == len,
            "short SQLite snapshot copy"
        );
    }
    let copy = temporary.path().join(path.file_name().unwrap());
    let db = connect(
        &checked(&copy, ParentPolicy::StrictPrivateDir)?,
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    db.execute_batch("PRAGMA query_only=ON;")?;
    Ok(Snapshot {
        db,
        _directory: Some(temporary),
    })
}
