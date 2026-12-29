//! Worker storage. Partial blocks belong to one attempt. A complete blob can
//! be shared within one origin/workspace/profile, with separate lease refs.
use super::*;
use std::path::{Path, PathBuf};

const SCOPE_QUOTA: u64 = 8 << 20;
const USER_QUOTA: u64 = 64 << 20;

fn key(s: &Scope, e: &ArtifactEntry) -> Outcome<String> {
    digest(&(&s.origin, &s.workspace, &s.provider, &e.sha256))
}

impl Store {
    pub(crate) fn reserve_context(&self, s: &Scope, m: &Manifest) -> Outcome<()> {
        let size = validate(s, m, now_ms() as i64)?;
        let serialized = serde_json::to_string(s).db()?;
        if self
            .conn
            .execute(
                "INSERT INTO context_leases(attempt,origin,scope,expires,reserved)
            SELECT ?1,?2,?3,?4,?5 WHERE
            NOT EXISTS(SELECT 1 FROM context_revocations WHERE origin=?2 AND attempt=?1) AND
            (SELECT count(*) FROM context_leases)<256 AND
            (SELECT coalesce(sum(reserved),0) FROM context_leases)<=?6 AND
            (SELECT coalesce(sum(reserved),0) FROM context_leases WHERE origin=?2 AND
              json_extract(scope,'$.workspace')=?7 AND json_extract(scope,'$.provider')=?8)<=?9
            ON CONFLICT DO NOTHING",
                params![
                    s.attempt.to_string(),
                    s.origin,
                    serialized,
                    s.expires_ms,
                    size,
                    USER_QUOTA - size,
                    s.workspace,
                    s.provider,
                    SCOPE_QUOTA - size
                ],
            )
            .db()?
            == 0
        {
            self.check_lease(s).map_err(|_| "quota_exceeded")?;
        }
        Ok(())
    }

    pub(crate) fn check_lease(&self, s: &Scope) -> Outcome<()> {
        let allowed: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM context_leases
            WHERE attempt=?1 AND scope=?2 AND revoked=0 AND expires>?3)",
                params![
                    s.attempt.to_string(),
                    serde_json::to_string(s).db()?,
                    now_ms()
                ],
                |r| r.get(0),
            )
            .db()?;
        allowed.then_some(()).ok_or("forbidden")
    }

    pub(crate) fn allow_deferred(&self, s: &Scope, path: &str) -> Outcome<()> {
        self.check_lease(s)?;
        self.conn
            .execute(
                "INSERT OR IGNORE INTO context_enabled VALUES(?1,?2)",
                params![s.attempt.to_string(), path],
            )
            .db()?;
        Ok(())
    }

    /// Called only after a live authenticated check of this exact manifest.
    pub(crate) fn cached_input(
        &self,
        s: &Scope,
        m: &Manifest,
        e: &ArtifactEntry,
    ) -> Outcome<Option<Vec<u8>>> {
        self.check_lease(s)?;
        if digest(m)? != s.manifest_sha256 || !m.entries.contains(e) {
            return Err("forbidden");
        }
        if m.deferred.contains(&e.path)
            && !self
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM context_enabled WHERE attempt=?1 AND path=?2)",
                    params![s.attempt.to_string(), e.path],
                    |r| r.get::<_, bool>(0),
                )
                .db()?
        {
            return Err("forbidden");
        }
        let k = key(s, e)?;
        let data: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT bytes FROM context_blobs WHERE digest=?1",
                [&k],
                |r| r.get(0),
            )
            .optional()
            .db()?;
        if let Some(bytes) = &data {
            if bytes.len() as u64 != e.size || sha256_hex(bytes) != e.sha256 {
                return Err("checksum_mismatch");
            }
            self.conn
                .execute(
                    "INSERT OR IGNORE INTO context_refs VALUES(?1,?2)",
                    params![s.attempt.to_string(), k],
                )
                .db()?;
        }
        Ok(data)
    }

    pub(crate) fn context_offset(&self, s: &Scope, e: &ArtifactEntry) -> Outcome<u64> {
        self.check_lease(s)?;
        Ok(self
            .conn
            .query_row(
                "SELECT length(bytes) FROM context_parts WHERE attempt=?1 AND digest=?2",
                params![s.attempt.to_string(), key(s, e)?],
                |r| r.get(0),
            )
            .optional()
            .db()?
            .unwrap_or(0))
    }

    pub(crate) fn receive_context(
        &mut self,
        s: &Scope,
        e: &ArtifactEntry,
        block: ArtifactChunk,
    ) -> Outcome<()> {
        let offset = self.context_offset(s, e)?;
        let data = block.bytes().ok_or("invalid_chunk")?;
        let next = offset + data.len() as u64;
        if block.artifact_uid != s.attempt
            || block.path != e.path
            || block.offset != offset
            || block.total_size != e.size
            || data.len() > ARTIFACT_CHUNK_BYTES
            || next > e.size
            || block.eof != (next == e.size)
            || (!block.eof && data.is_empty())
            || block.next_offset != (!block.eof).then_some(next)
        {
            return Err("invalid_chunk");
        }
        let k = key(s, e)?;
        let id = s.attempt.to_string();
        let tx = self.conn.transaction().db()?;
        tx.execute(
            "INSERT INTO context_parts VALUES(?1,?2,?3) ON CONFLICT(attempt,digest)
             DO UPDATE SET bytes=cast(bytes || excluded.bytes AS BLOB)",
            params![id, k, data],
        )
        .db()?;
        if block.eof {
            let bytes: Vec<u8> = tx
                .query_row(
                    "SELECT bytes FROM context_parts WHERE attempt=?1 AND digest=?2",
                    params![id, k],
                    |r| r.get(0),
                )
                .db()?;
            tx.execute(
                "DELETE FROM context_parts WHERE attempt=?1 AND digest=?2",
                params![id, k],
            )
            .db()?;
            if bytes.len() as u64 != e.size || sha256_hex(&bytes) != e.sha256 {
                tx.commit().db()?;
                return Err("checksum_mismatch");
            }
            tx.execute(
                "INSERT OR IGNORE INTO context_blobs VALUES(?1,?2)",
                params![k, bytes],
            )
            .db()?;
            tx.execute(
                "INSERT OR IGNORE INTO context_refs VALUES(?1,?2)",
                params![id, k],
            )
            .db()?;
        }
        tx.commit().db()
    }

    pub(crate) fn context_dir(runtime: &Path, attempt: Uuid) -> PathBuf {
        runtime.join("context").join(attempt.to_string())
    }

    /// Mark before unlink. On interruption the daemon retries the same directory
    /// and only drops references after successful removal.
    pub(crate) fn invalidate_context(&self, peer: &str, s: &Scope) -> Outcome<()> {
        if peer != s.origin {
            return Err("forbidden");
        }
        self.conn
            .execute(
                "UPDATE context_leases SET revoked=1 WHERE origin=?1 AND scope=?2",
                params![peer, serde_json::to_string(s).db()?],
            )
            .db()?;
        Ok(())
    }

    pub(crate) fn clean_context(&mut self, runtime: &Path, now: i64) -> Outcome<()> {
        self.conn
            .execute("DELETE FROM context_revocations WHERE expires<=?1", [now])
            .db()?;
        self.conn.execute("UPDATE context_grants SET state='expired' WHERE expires<=?1 AND state IN ('preview','approved')",[now]).db()?;
        self.conn
            .execute(
                "DELETE FROM context_inputs WHERE attempt IN
            (SELECT attempt FROM context_grants WHERE state IN ('expired','revoked'))",
                [],
            )
            .db()?;
        self.conn
            .execute(
                "UPDATE context_leases SET revoked=1 WHERE expires<=?1 AND revoked=0",
                [now],
            )
            .db()?;
        let ids = self
            .conn
            .prepare("SELECT attempt FROM context_leases WHERE revoked=1")
            .db()?
            .query_map([], |r| r.get::<_, String>(0))
            .db()?
            .collect::<rusqlite::Result<Vec<_>>>()
            .db()?;
        for key in ids {
            let dir = Self::context_dir(runtime, key.parse().db()?);
            if let Err(e) = std::fs::remove_dir_all(dir)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                continue;
            }
            let tx = self.conn.transaction().db()?;
            tx.execute("INSERT OR IGNORE INTO context_revocations SELECT origin,attempt,expires FROM context_leases
                WHERE attempt=?1 AND expires>?2",params![key,now]).db()?;
            tx.execute("DELETE FROM context_leases WHERE attempt=?1", [key])
                .db()?;
            tx.execute(
                "DELETE FROM context_blobs WHERE NOT EXISTS
                (SELECT 1 FROM context_refs WHERE context_refs.digest=context_blobs.digest)",
                [],
            )
            .db()?;
            tx.commit().db()?;
        }
        Ok(())
    }

    pub(crate) fn live_leases(&self) -> Outcome<Vec<Scope>> {
        self.conn
            .prepare("SELECT scope FROM context_leases WHERE revoked=0")
            .db()?
            .query_map([], |r| r.get::<_, String>(0))
            .db()?
            .map(|s| serde_json::from_str(&s.db()?).db())
            .collect()
    }
}
