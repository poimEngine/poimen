//! Large managed results are written before their attempt acknowledges submission.
//! A durable reservation accounts for interrupted writes until retention expires.
use super::{charged, limits, now_ms};
use crate::store::{ResourceError, patterns::Output};
use poimen_domain::bus::MAX_MESSAGE_PAYLOAD_BYTES;
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const INLINE: usize = 4096;

fn directory(conn: &Connection, scope: &str) -> io::Result<PathBuf> {
    let parent = conn
        .path()
        .and_then(|p| Path::new(p).parent())
        .ok_or(io::ErrorKind::NotFound)?;
    let base = parent.join("flow-outputs");
    let dir = base.join(crate::controllers::patterns::result_hash(scope));
    for path in [&base, &dir] {
        poimen_local::ensure_owned_dir(path, poimen_local::current_uid())?;
    }
    Ok(dir)
}

fn validate_digest(digest: &str) -> io::Result<()> {
    if digest.len() == 64
        && digest
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

fn read_at(dir: &Path, digest: &str) -> io::Result<String> {
    validate_digest(digest)?;
    let file = poimen_local::open_regular_beneath(dir, Path::new(digest))?;
    let mut body = String::new();
    file.take(MAX_MESSAGE_PAYLOAD_BYTES as u64 + 1)
        .read_to_string(&mut body)?;
    if body.len() > MAX_MESSAGE_PAYLOAD_BYTES
        || crate::controllers::patterns::result_hash(&body) != digest
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(body)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn publish(dir: &Path, output: &Output) -> io::Result<()> {
    match read_at(dir, &output.sha256) {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let target = dir.join(&output.sha256);
    let temp = target.with_extension("pending");
    remove_if_present(&temp)?;
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    file.write_all(output.payload.as_bytes())?;
    file.sync_all()?;
    fs::rename(temp, target)?;
    fs::File::open(dir)?.sync_all()
}

pub(in crate::store) fn stage(
    conn: &Connection,
    run: Uuid,
    output: &Output,
) -> Result<Option<String>, ResourceError> {
    if output.payload.len() <= INLINE {
        return Ok(None);
    }
    let scope:Option<String>=conn.query_row("SELECT r.scope FROM flow_pins p JOIN flow_revisions r ON r.rev=p.revision WHERE p.owner=?",[run.to_string()],|r|r.get(0)).optional()?;
    let Some(scope) = scope else { return Ok(None) };
    validate_digest(&output.sha256).map_err(ResourceError::OutputFile)?;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM flow_output_blobs WHERE scope=? AND digest=?)",
        params![scope, output.sha256],
        |r| r.get(0),
    )?;
    if !exists {
        let used = charged(conn, &scope).map_err(|_| {
            ResourceError::OutputFile(io::Error::other("library accounting unavailable"))
        })?;
        let cap = limits(conn, &scope)
            .map_err(|_| ResourceError::OutputFile(io::Error::other("library limit unavailable")))?
            .1;
        if used.saturating_add(output.payload.len() as u64) > cap {
            return Err(ResourceError::OutputQuota);
        }
    }
    conn.execute("INSERT INTO flow_output_blobs VALUES(?,?,?,?) ON CONFLICT(scope,digest) DO UPDATE SET last_used=excluded.last_used",params![scope,output.sha256,output.payload.len() as u64,now_ms()])?;
    let dir = directory(conn, &scope).map_err(ResourceError::OutputFile)?;
    publish(&dir, output).map_err(ResourceError::OutputFile)?;
    Ok(Some(scope))
}

pub(in crate::store) fn read(
    conn: &Connection,
    scope: &str,
    digest: &str,
) -> Result<String, ResourceError> {
    read_at(
        &directory(conn, scope).map_err(ResourceError::OutputFile)?,
        digest,
    )
    .map_err(ResourceError::OutputFile)
}

pub(super) fn collect(
    conn: &Connection,
    scope: &str,
    cutoff: u64,
    apply: bool,
) -> super::Result<u64> {
    const UNUSED: &str = "FROM flow_output_blobs AS b WHERE b.scope=?1 AND b.last_used<=?2 AND NOT EXISTS(SELECT 1 FROM flow_output_refs r WHERE r.scope=b.scope AND r.digest=b.digest)";
    let bytes = super::db(conn.query_row(
        &format!("SELECT coalesce(sum(length),0) {UNUSED}"),
        params![scope, cutoff],
        |r| r.get::<_, u64>(0),
    ))?;
    if apply && bytes > 0 {
        let dir = directory(conn, scope).map_err(|_| "storage_error")?;
        let mut statement = super::db(conn.prepare(&format!("SELECT digest {UNUSED}")))?;
        let mut rows = super::db(statement.query(params![scope, cutoff]))?;
        while let Some(row) = super::db(rows.next())? {
            let digest: String = super::db(row.get(0))?;
            validate_digest(&digest).map_err(|_| "storage_error")?;
            let target = dir.join(digest);
            remove_if_present(&target)
                .and_then(|_| remove_if_present(&target.with_extension("pending")))
                .map_err(|_| "storage_error")?;
        }
        fs::File::open(dir)
            .and_then(|file| file.sync_all())
            .map_err(|_| "storage_error")?;
        super::db(conn.execute(&format!("DELETE {UNUSED}"), params![scope, cutoff]))?;
    }
    Ok(bytes)
}
