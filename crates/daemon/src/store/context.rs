//! Origin snapshots are materialized once, never reopened by pathname on fetch.
//! All content is private to the user database, absent from resources and effects.
use super::{Store, now_ms, peers::valid_peer, results::sha256_hex};
use crate::artifacts::validate_rel_path;
use poimen_protocol::v2::{
    artifacts::{ARTIFACT_CHUNK_BYTES, ArtifactChunk, ArtifactEntry},
    context::{Context, MAX_BYTES, MAX_ITEMS, MAX_TTL_MS, Manifest, Scope, Selection, VERSION},
    threads::{MAX_ATTACHMENT_BYTES, ThreadChange},
};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) type Outcome<T> = Result<T, &'static str>;
pub(crate) trait Db<T> {
    fn db(self) -> Outcome<T>;
}
impl<T, E> Db<T> for Result<T, E> {
    fn db(self) -> Outcome<T> {
        self.map_err(|_| "storage_error")
    }
}

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS context_grants (
 attempt TEXT PRIMARY KEY, assignment TEXT UNIQUE NOT NULL,
 thread TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
 scope TEXT NOT NULL, manifest TEXT NOT NULL, expires INTEGER NOT NULL,
 state TEXT NOT NULL, transferred INTEGER NOT NULL DEFAULT 0, result TEXT
) STRICT;
CREATE TABLE IF NOT EXISTS context_inputs (
 attempt TEXT REFERENCES context_grants(attempt) ON DELETE CASCADE,
 path TEXT NOT NULL, content BLOB NOT NULL, enabled INTEGER NOT NULL,
 PRIMARY KEY(attempt,path)
) STRICT;
CREATE TABLE IF NOT EXISTS context_audit (
 id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL, peer TEXT NOT NULL,
 attempt TEXT NOT NULL, decision TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS context_leases (
 attempt TEXT PRIMARY KEY, origin TEXT NOT NULL, scope TEXT NOT NULL,
 expires INTEGER NOT NULL, reserved INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE TABLE IF NOT EXISTS context_revocations (
 origin TEXT NOT NULL, attempt TEXT NOT NULL, expires INTEGER NOT NULL, PRIMARY KEY(origin,attempt)
) STRICT;
CREATE TABLE IF NOT EXISTS context_enabled (
 attempt TEXT REFERENCES context_leases(attempt) ON DELETE CASCADE,
 path TEXT NOT NULL, PRIMARY KEY(attempt,path)
) STRICT;
CREATE TABLE IF NOT EXISTS context_parts (
 attempt TEXT REFERENCES context_leases(attempt) ON DELETE CASCADE,
 digest TEXT NOT NULL, bytes BLOB NOT NULL, PRIMARY KEY(attempt,digest)
) STRICT;
CREATE TABLE IF NOT EXISTS context_refs (
 attempt TEXT REFERENCES context_leases(attempt) ON DELETE CASCADE,
 digest TEXT NOT NULL, PRIMARY KEY(attempt,digest)
) STRICT;
CREATE TABLE IF NOT EXISTS context_polls (
 kind TEXT NOT NULL, attempt TEXT NOT NULL, peer TEXT NOT NULL,
 due INTEGER NOT NULL, failures INTEGER NOT NULL, blocked_until INTEGER NOT NULL,
 PRIMARY KEY(kind,attempt)
) STRICT;
CREATE INDEX IF NOT EXISTS context_poll_peer ON context_polls(kind,peer,blocked_until);
-- The exclusive writer has restarted. Drop only in-flight reservations.
UPDATE context_polls SET blocked_until=0 WHERE blocked_until>due;
CREATE TRIGGER IF NOT EXISTS drop_lease_poll AFTER DELETE ON context_leases
BEGIN DELETE FROM context_polls WHERE kind='lease' AND attempt=OLD.attempt; END;
CREATE TRIGGER IF NOT EXISTS drop_result_poll AFTER DELETE ON context_grants
BEGIN DELETE FROM context_polls WHERE kind='result' AND attempt=OLD.attempt; END;
CREATE TABLE IF NOT EXISTS context_blobs (
 digest TEXT PRIMARY KEY, bytes BLOB NOT NULL
) STRICT;
";

pub(crate) fn digest<T: serde::Serialize>(value: &T) -> Outcome<String> {
    Ok(sha256_hex(&serde_json::to_vec(value).db()?))
}

pub(crate) fn chunk(
    attempt: Uuid,
    path: &str,
    offset: u64,
    bytes: &[u8],
) -> Outcome<ArtifactChunk> {
    let start = usize::try_from(offset).map_err(|_| "invalid_offset")?;
    let rest = bytes.get(start..).ok_or("invalid_offset")?;
    let block = &rest[..rest.len().min(ARTIFACT_CHUNK_BYTES)];
    let eof = block.len() == rest.len();
    Ok(ArtifactChunk {
        artifact_uid: attempt,
        path: path.into(),
        offset,
        total_size: bytes.len() as u64,
        data: ArtifactChunk::encode(block),
        eof,
        next_offset: (!eof).then_some(offset + block.len() as u64),
    })
}

pub(crate) fn validate(scope: &Scope, manifest: &Manifest, now: i64) -> Outcome<u64> {
    if scope.version != VERSION
        || !valid_peer(&scope.origin)
        || !valid_peer(&scope.machine)
        || scope.expires_ms <= now
        || scope.expires_ms > now.saturating_add(MAX_TTL_MS)
        || scope.manifest_sha256 != digest(manifest)?
        || manifest.entries.len() > MAX_ITEMS
        || manifest.deferred.len() > MAX_ITEMS
        || manifest
            .entries
            .first()
            .is_none_or(|e| e.path != "objective")
        || manifest
            .deferred
            .iter()
            .any(|p| p == "objective" || !manifest.entries.iter().any(|e| &e.path == p))
    {
        return Err("invalid_context");
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut total = 0;
    for entry in &manifest.entries {
        if !seen.insert(&entry.path)
            || entry.path.len() > 256
            || validate_rel_path(&entry.path).is_err()
            || !valid_peer(&entry.sha256)
            || entry.size > MAX_ATTACHMENT_BYTES as u64
        {
            return Err("invalid_context");
        }
        total += entry.size;
    }
    if total > MAX_BYTES as u64 {
        return Err("quota_exceeded");
    }
    Ok(total)
}

fn safe(bytes: &[u8]) -> bool {
    // Only explicitly selected text. Reject provider config, token and key material
    // even in a pasted excerpt or a file with an innocuous name.
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    !lower.contains('\0')
        && ![
            "sk-",
            "ghp_",
            "github_pat_",
            "xoxb-",
            "akia",
            "bearer ",
            "private key",
            "api_key",
            "api-key",
            "apikey",
            "access_token",
            "refresh_token",
            "oauth_token",
            "password=",
            "authorization:",
            "auth_token",
        ]
        .iter()
        .any(|pattern| lower.contains(pattern))
}

impl Store {
    fn context_message(&self, thread: Uuid, seq: u64) -> Outcome<Vec<u8>> {
        let body:String=self.conn.query_row(
            "SELECT e.change FROM thread_events e JOIN thread_items i
             ON e.thread_uid=i.thread_uid AND e.turn_uid=i.turn_uid AND json_extract(e.change,'$.item')=i.item
             WHERE e.thread_uid=?1 AND e.seq=?2 AND json_extract(i.kind,'$') IN ('user_message','agent_message')",
            params![thread.to_string(),seq],|r|r.get(0)).map_err(|_|"missing_reference")?;
        match serde_json::from_str(&body).db()? {
            ThreadChange::ItemText { text, .. } => Ok(text.into_bytes()),
            _ => Err("missing_reference"),
        }
    }

    fn context_attachment(&self, thread: Uuid, id: Uuid) -> Outcome<Vec<u8>> {
        let (size,hash):(usize,[u8;32])=self.conn.query_row(
            "SELECT p.size,p.digest FROM pending_attachments p JOIN thread_attachments a ON p.uid=a.uid
             WHERE a.thread_uid=?1 AND a.uid=?2 AND p.confirmed=p.size AND p.size<=?3",
             params![thread.to_string(),id.to_string(),MAX_ATTACHMENT_BYTES],|r|Ok((r.get(0)?,r.get(1)?)))
             .map_err(|_|"missing_reference")?;
        let mut data = Vec::with_capacity(size);
        let actual = super::attachments::scan_blocks(&self.conn, &id.to_string(), |b| {
            if data.len() + b.len() > size {
                return Err(std::io::Error::other("invalid attachment"));
            }
            data.extend_from_slice(b);
            Ok(())
        })
        .db()?;
        if data.len() != size || actual != hash {
            return Err("checksum_mismatch");
        }
        Ok(data)
    }

    pub(crate) fn pin_context(
        &mut self,
        origin: &str,
        record: &super::ThreadRecord,
        selection: Selection,
        mut manifest: Manifest,
        files: BTreeMap<String, Vec<u8>>,
    ) -> Outcome<Context> {
        let thread = record.resource.uid;
        let s = selection;
        let now = now_ms() as i64;
        if s.objective.trim().is_empty()
            || s.objective.len() > 8192
            || !(1..=MAX_TTL_MS).contains(&s.ttl_ms)
            || !valid_peer(&s.machine)
            || s.machine == origin
            || !safe(s.provider.as_bytes())
            || !safe(s.role.as_bytes())
            || poimen_config::validate_slug(&s.provider).is_err()
            || poimen_config::validate_slug(&s.role).is_err()
            || s.terminal_excerpt.as_ref().is_some_and(|t| t.len() > 2048)
            || s.decisions.len() + s.messages.len() + s.files.len() + s.attachments.len()
                >= MAX_ITEMS
            || s.files.len() != files.len()
            || self.thread(thread).map_err(|e| e.code())?.seq != record.seq
        {
            return Err("invalid_request");
        }
        let exists:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM thread_events WHERE thread_uid=?1 AND turn_uid=?2 AND seq<=?3)",
            params![thread.to_string(),s.turn.to_string(),record.seq],|r|r.get(0)).db()?;
        if !exists {
            return Err("missing_reference");
        }
        let mut items = vec![("objective".to_string(), s.objective.into_bytes())];
        for (i, d) in s.decisions.into_iter().enumerate() {
            items.push((format!("decisions/{i}"), d.into_bytes()));
        }
        for seq in s.messages {
            items.push((
                format!("messages/{seq}"),
                self.context_message(thread, seq)?,
            ));
        }
        if let Some(text) = s.terminal_excerpt {
            items.push(("terminal-excerpt".into(), text.into_bytes()));
        }
        for (name, bytes) in files {
            items.push((format!("files/{name}"), bytes));
        }
        for id in s.attachments {
            items.push((
                format!("attachments/{id}"),
                self.context_attachment(thread, id)?,
            ));
        }
        for (path, bytes) in &items {
            if !safe(bytes) || !safe(path.as_bytes()) {
                return Err("sensitive_context");
            }
            manifest.entries.push(ArtifactEntry {
                path: path.clone(),
                size: bytes.len() as u64,
                sha256: sha256_hex(bytes),
            });
        }
        manifest.deferred = s.deferred;
        let scope = Scope {
            version: VERSION,
            assignment: Uuid::now_v7(),
            attempt: Uuid::now_v7(),
            origin: origin.into(),
            machine: s.machine,
            workspace: record.resource.workspace.clone(),
            thread,
            turn: s.turn,
            revision: record.seq,
            provider: s.provider,
            role: s.role,
            expires_ms: now + s.ttl_ms,
            manifest_sha256: digest(&manifest)?,
        };
        let size = validate(&scope, &manifest, now)?;
        if serde_json::to_vec(&manifest).db()?.len() > poimen_protocol::MAX_FRAME_LEN - 4096 {
            return Err("frame_too_large");
        }
        let tx = self.conn.transaction().db()?;
        let (count, used): (usize, u64) = tx
            .query_row(
                "SELECT (SELECT count(*) FROM context_grants WHERE expires>?1),
          coalesce(sum(length(content)),0) FROM context_inputs",
                [now],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .db()?;
        if count >= 256 || used + size > 64 << 20 {
            return Err("quota_exceeded");
        }
        tx.execute(
            "INSERT INTO context_grants(attempt,assignment,thread,scope,manifest,expires,state)
            VALUES(?1,?2,?3,?4,?5,?6,'preview')",
            params![
                scope.attempt.to_string(),
                scope.assignment.to_string(),
                thread.to_string(),
                serde_json::to_string(&scope).db()?,
                serde_json::to_string(&manifest).db()?,
                scope.expires_ms
            ],
        )
        .db()?;
        for (path, data) in items {
            tx.execute(
                "INSERT INTO context_inputs VALUES(?1,?2,?3,?4)",
                params![
                    scope.attempt.to_string(),
                    path,
                    data,
                    !manifest.deferred.contains(&path)
                ],
            )
            .db()?;
        }
        tx.commit().db()?;
        self.context(scope.attempt)
    }

    pub(crate) fn context(&self, attempt: Uuid) -> Outcome<Context> {
        let (scope,manifest,mut state,transferred_bytes,result):(String,String,String,u64,Option<String>)=
            self.conn.query_row("SELECT scope,manifest,state,transferred,result FROM context_grants WHERE attempt=?1",
            [attempt.to_string()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional().db()?.ok_or("not_found")?;
        let scope: Scope = serde_json::from_str(&scope).db()?;
        if scope.expires_ms <= now_ms() as i64 && state != "revoked" {
            state = "expired".into();
        }
        let confirm = if state == "preview" {
            Some(digest(&scope)?)
        } else {
            None
        };
        Ok(Context {
            scope,
            manifest: serde_json::from_str(&manifest).db()?,
            state,
            confirm,
            transferred_bytes,
            result,
        })
    }

    pub(crate) fn context_audit(&self, peer: &str, id: Uuid, decision: &str) -> Outcome<()> {
        self.conn
            .execute(
                "INSERT INTO context_audit(at_ms,peer,attempt,decision) VALUES(?1,?2,?3,?4)",
                params![now_ms(), peer, id.to_string(), decision],
            )
            .db()?;
        self.conn
            .execute(
                "DELETE FROM context_audit WHERE id<=last_insert_rowid()-2048",
                [],
            )
            .db()?;
        Ok(())
    }

    pub(crate) fn approve_context(&self, scope: &Scope, confirm: &str) -> Outcome<()> {
        if confirm != digest(scope)?
            || self
                .conn
                .execute(
                    "UPDATE context_grants SET state='approved'
             WHERE attempt=?1 AND scope=?2 AND expires>?3 AND state='preview'",
                    params![
                        scope.attempt.to_string(),
                        serde_json::to_string(scope).db()?,
                        now_ms()
                    ],
                )
                .db()?
                != 1
        {
            return Err("conflict");
        }
        self.context_audit(&scope.machine, scope.attempt, "approved")
    }

    pub(crate) fn revoke_context(&mut self, scope: &Scope) -> Outcome<()> {
        let tx = self.conn.transaction().db()?;
        tx.execute(
            "UPDATE context_grants SET state='revoked' WHERE attempt=?1",
            [scope.attempt.to_string()],
        )
        .db()?;
        tx.execute(
            "DELETE FROM context_inputs WHERE attempt=?1",
            [scope.attempt.to_string()],
        )
        .db()?;
        tx.commit().db()?;
        self.context_audit(&scope.machine, scope.attempt, "revoked")
    }

    pub(crate) fn authorized_context(&self, peer: &str, scope: &Scope) -> Outcome<Manifest> {
        let c = self.context(scope.attempt).map_err(|_| "forbidden")?;
        if c.scope != *scope
            || peer != scope.machine
            || c.state != "approved"
            || c.result.is_some()
            || digest(&c.manifest)? != scope.manifest_sha256
        {
            return Err("forbidden");
        }
        let claim = self
            .assignment_claim_record(scope.assignment)
            .db()?
            .ok_or("forbidden")?;
        if claim.destination != peer
            || claim.attempt_uid != Some(scope.attempt)
            || !matches!(claim.phase.as_str(), "claimed" | "committed")
            || (claim.phase.as_str() == "claimed"
                && claim.claim_until_ms.is_none_or(|t| t <= now_ms() as i64))
        {
            return Err("forbidden");
        }
        Ok(c.manifest)
    }

    pub(crate) fn enable_context(&self, scope: &Scope, path: &str) -> Outcome<()> {
        if !self
            .authorized_context(&scope.machine, scope)?
            .deferred
            .iter()
            .any(|p| p == path)
            || self
                .conn
                .execute(
                    "UPDATE context_inputs SET enabled=1 WHERE attempt=?1 AND path=?2",
                    params![scope.attempt.to_string(), path],
                )
                .db()?
                != 1
        {
            return Err("forbidden");
        }
        Ok(())
    }

    pub(crate) fn check_context(&self, peer: &str, s: &Scope, path: Option<&str>) -> Outcome<()> {
        if let Some(path) = path {
            self.authorized_context(peer, s)?;
            let enabled:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM context_inputs WHERE attempt=?1 AND path=?2 AND enabled=1)",
                params![s.attempt.to_string(),path],|r|r.get(0)).db()?;
            return enabled.then_some(()).ok_or("forbidden");
        }
        let c = self.context(s.attempt).map_err(|_| "forbidden")?;
        (c.scope == *s
            && s.machine == peer
            && c.state == "approved"
            && (c.result.is_some() || self.authorized_context(peer, s).is_ok()))
        .then_some(())
        .ok_or("forbidden")
    }

    pub(crate) fn context_block(
        &self,
        peer: &str,
        scope: &Scope,
        path: &str,
        offset: u64,
    ) -> Outcome<ArtifactChunk> {
        let m = self.authorized_context(peer, scope)?;
        let entry = m
            .entries
            .iter()
            .find(|e| e.path == path)
            .ok_or("forbidden")?;
        let bytes: Vec<u8> = self
            .conn
            .query_row(
                "SELECT content FROM context_inputs WHERE attempt=?1 AND path=?2 AND enabled=1",
                params![scope.attempt.to_string(), path],
                |r| r.get(0),
            )
            .optional()
            .db()?
            .ok_or("forbidden")?;
        if bytes.len() as u64 != entry.size || sha256_hex(&bytes) != entry.sha256 {
            return Err("checksum_mismatch");
        }
        let block = chunk(scope.attempt, path, offset, &bytes)?;
        self.conn
            .execute(
                "UPDATE context_grants SET transferred=transferred+?2 WHERE attempt=?1",
                params![
                    scope.attempt.to_string(),
                    (entry.size - offset).min(ARTIFACT_CHUNK_BYTES as u64)
                ],
            )
            .db()?;
        Ok(block)
    }
}

mod cache;
mod poll;
pub(crate) use poll::Poll;

#[cfg(test)]
mod tests;
