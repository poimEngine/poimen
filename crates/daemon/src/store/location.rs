//! SQLite migration and the single-writer boundary for one local instance.
use super::{Store, db_err};
use crate::topology_state::{
    PersistedTopology, default_machine_id, read_topology, save_persisted_topology,
};
use crate::transport::{current_uid, default_runtime_dir, ensure_owned_dir};
use rusqlite::backup::Progress;
use rusqlite::{Connection, MAIN_DB, OpenFlags};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn state_root() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state")
        })
        .join("poimen")
}

pub fn state_db_path(runtime: &Path) -> PathBuf {
    let mut dir = state_root();
    if default_runtime_dir().as_deref().ok() != Some(runtime) {
        // Preserve --runtime-dir isolation. Unix socket paths fit in one hex component.
        let absolute = std::path::absolute(runtime).unwrap_or_else(|_| runtime.into());
        let name = absolute
            .as_os_str()
            .as_bytes()
            .iter()
            .fold(String::new(), |mut s, b| {
                use std::fmt::Write;
                write!(s, "{b:02x}").unwrap();
                s
            });
        dir = dir.join("instances").join(name);
    }
    dir.join("state.db")
}

fn exists(path: &Path, uid: u32) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.uid() == uid && m.nlink() == 1 => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unsafe state file {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn private_file(path: &Path, uid: u32) -> io::Result<File> {
    let existing = exists(path, uid)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(!existing)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn check_sidecars(dir: &Path, uid: u32) -> io::Result<()> {
    for name in ["state.db-wal", "state.db-shm", "state.db-journal"] {
        exists(&dir.join(name), uid)?;
    }
    Ok(())
}

pub(super) fn open(runtime: &Path) -> io::Result<Store> {
    let uid = current_uid()?;
    let path = state_db_path(runtime);
    let dir = path.parent().unwrap();
    let root = state_root();
    let run_path = std::path::absolute(runtime)?;
    if !root.is_absolute()
        || dir.starts_with(&run_path)
        || run_path.starts_with(&root)
        || root
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(io::Error::other(
            "state requires an absolute home outside the runtime",
        ));
    }
    for parent in dir.ancestors() {
        if let Ok(meta) = fs::symlink_metadata(parent)
            && meta.is_symlink()
        {
            return Err(io::Error::other(format!(
                "symlink in state path {}",
                parent.display()
            )));
        }
    }
    ensure_owned_dir(&root, uid)?;
    if dir != root {
        ensure_owned_dir(&root.join("instances"), uid)?;
        ensure_owned_dir(dir, uid)?;
    }
    let writer = private_file(&dir.join("writer.lock"), uid)?;
    // A previous connection may still be dropping its last writer reference
    // during an immediate restart. Never proceed until we own this exact lock.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
    loop {
        match writer.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(e) => return Err(io::Error::other(format!("state writer unavailable: {e}"))),
        }
    }
    ensure_owned_dir(&dir.join("history"), uid)?;
    check_sidecars(dir, uid)?;
    let topology = dir.join("topology.json");
    // Never resurrect stale runtime data after this instance accepted writes.
    let marker = dir.join("state.ready");
    let ready = exists(&marker, uid)?;
    let has_db = exists(&path, uid)?;
    if ready && (!has_db || fs::metadata(&path)?.len() == 0 || !exists(&topology, uid)?) {
        return Err(io::Error::other(
            "durable state missing, restore a verified backup",
        ));
    }
    if exists(&topology, uid)? && read_topology(&topology, uid).is_none() {
        return Err(io::Error::other(
            "invalid durable topology, refusing to reset IDs",
        ));
    }
    if !has_db {
        let legacy = runtime.join("state.db");
        let counters = runtime.join("topology.json");
        if exists(&counters, uid)? {
            let state = read_topology(&counters, uid)
                .ok_or_else(|| io::Error::other("invalid legacy topology"))?;
            save_persisted_topology(runtime, &state)?;
        }
        if exists(&legacy, uid)? {
            check_sidecars(runtime, uid)?;
            migrate(&legacy, dir, uid)?;
        }
    }
    if !exists(&topology, uid)? {
        let initial = PersistedTopology::from_state(
            &poimen_domain::topology::Topology::new(default_machine_id(), Default::default()),
            1,
        );
        save_persisted_topology(runtime, &initial)?;
    }
    private_file(&path, uid)?;
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(db_err)?;
    Store::initialize(&conn)?;
    // A daemon that stopped during a deletion may have left text in the log.
    if let Err(e) = super::threads::empty_wal(&conn) {
        eprintln!("poimen could not empty the state log: {e}");
    }
    if !ready {
        private_file(&marker, uid)?.sync_all()?;
        File::open(dir)?.sync_all()?;
    }
    Ok(Store {
        conn,
        mailbox_writes: Default::default(),
        _writer: writer,
    })
}

fn integrity(db: &Connection) -> io::Result<()> {
    let check: String = db
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(db_err)?;
    if check != "ok" {
        return Err(io::Error::other(format!(
            "SQLite integrity check failed: {check}"
        )));
    }
    Ok(())
}

fn migrate(legacy: &Path, dir: &Path, uid: u32) -> io::Result<()> {
    // A separate reserved writer prevents concurrent commits. Backup reads the
    // last committed snapshot, including pages that exist only in the WAL.
    let flags = OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let guard = Connection::open_with_flags(legacy, flags | OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(db_err)?;
    guard.busy_timeout(super::BUSY_TIMEOUT).map_err(db_err)?;
    guard.execute_batch("BEGIN IMMEDIATE;").map_err(db_err)?;
    let source = Connection::open_with_flags(legacy, flags | OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(db_err)?;
    source.busy_timeout(super::BUSY_TIMEOUT).map_err(db_err)?;
    integrity(&source)?;
    let stage = dir.join("migration");
    ensure_owned_dir(&stage, uid)?;
    for name in [
        "state.db",
        "state.db-shm",
        "state.db-wal",
        "state.db-journal",
        "before-v1.db",
        "before-v1.db-shm",
        "before-v1.db-wal",
        "before-v1.db-journal",
    ] {
        let file = stage.join(name);
        if exists(&file, uid)? {
            fs::remove_file(file)?;
        }
    }
    let staged = stage.join("state.db");
    private_file(&staged, uid)?;
    source
        .backup(MAIN_DB, &staged, None::<fn(Progress)>)
        .map_err(db_err)?;
    let copy = Connection::open(&staged).map_err(db_err)?;
    integrity(&copy)?;
    // Compare every table including primary keys and sqlite_sequence before upgrading it.
    let mut tables = source
        .prepare("SELECT name FROM sqlite_schema WHERE type='table'")
        .map_err(db_err)?;
    let names = tables
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(db_err)?;
    copy.execute(
        "ATTACH DATABASE ?1 AS original",
        [legacy
            .to_str()
            .ok_or_else(|| io::Error::other("invalid legacy path"))?],
    )
    .map_err(db_err)?;
    for table in names {
        let table = table.map_err(db_err)?.replace('"', "\"\"");
        let matches: bool = copy.query_row(&format!(
            "SELECT (SELECT count(*) FROM main.\"{table}\") = (SELECT count(*) FROM original.\"{table}\")
             AND NOT EXISTS(SELECT * FROM original.\"{table}\" EXCEPT SELECT * FROM main.\"{table}\")"
        ), [], |r| r.get(0)).map_err(db_err)?;
        if !matches {
            return Err(io::Error::other("backup content mismatch"));
        }
    }
    copy.execute_batch("DETACH DATABASE original;")
        .map_err(db_err)?;
    // Keep an independent, checkpointed recovery copy outside the volatile runtime.
    let backup = stage.join("before-v1.db");
    private_file(&backup, uid)?;
    copy.backup(MAIN_DB, &backup, None::<fn(Progress)>)
        .map_err(db_err)?;
    let saved = Connection::open(&backup).map_err(db_err)?;
    integrity(&saved)?;
    saved
        .execute_batch("PRAGMA journal_mode=DELETE;")
        .map_err(db_err)?;
    saved.close().map_err(|(_, e)| db_err(e))?;
    File::open(&backup)?.sync_all()?;
    Store::initialize(&copy)?;
    integrity(&copy)?;
    copy.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
        .map_err(db_err)?;
    copy.close().map_err(|(_, e)| db_err(e))?;
    File::open(&staged)?.sync_all()?;
    fs::rename(&backup, dir.join("before-v1.db"))?;
    File::open(dir)?.sync_all()?;
    fs::rename(&staged, dir.join("state.db"))?;
    File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_full_cannot_commit_a_partial_schema() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE retained(id INTEGER PRIMARY KEY);
             INSERT INTO retained VALUES(77);
             PRAGMA max_page_count=2;",
        )
        .unwrap();
        let err = Store::initialize(&conn).unwrap_err();
        assert!(
            err.to_string().contains("database or disk is full"),
            "{err}"
        );
        let query = |sql| conn.query_row(sql, [], |row| row.get::<_, u64>(0)).unwrap();
        assert_eq!(query("PRAGMA user_version"), 0);
        assert_eq!(query("SELECT id FROM retained"), 77);
        assert_eq!(
            query("SELECT count(*) FROM sqlite_schema WHERE name='create_requests'"),
            0
        );
    }
}
