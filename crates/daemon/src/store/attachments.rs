//! Pending message attachments (P61). This database belongs to one OS user.
//! Reserve the entire file before accepting bytes, across all of that user's
//! clients. The authenticated actor scopes access, never the supplied filename.
use super::{Store, db_err, now_ms};
use poimen_domain::access::ActorId;
use poimen_protocol::holder::MAX_INPUT_FRAME_BYTES;
use poimen_protocol::v2::artifacts::ARTIFACT_CHUNK_BYTES;
use poimen_providers::acp::{Acp, PromptFile};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::io;
use uuid::Uuid;

const TTL_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_PENDING: u64 = 1024;

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS pending_attachments (
        uid TEXT PRIMARY KEY, actor TEXT NOT NULL, message_uid TEXT NOT NULL,
        size INTEGER NOT NULL CHECK(size > 0),
        digest BLOB NOT NULL CHECK(length(digest) = 32),
        confirmed INTEGER NOT NULL CHECK(confirmed BETWEEN 0 AND size),
        expires_ms INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS attachment_blocks (
        uid TEXT NOT NULL REFERENCES pending_attachments(uid) ON DELETE CASCADE,
        pos INTEGER NOT NULL, data BLOB NOT NULL,
        PRIMARY KEY (uid, pos)
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS thread_attachments (
        thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        message_uid TEXT NOT NULL, position INTEGER NOT NULL,
        uid TEXT NOT NULL REFERENCES pending_attachments(uid),
        PRIMARY KEY(thread_uid, message_uid, position), UNIQUE(thread_uid, uid)
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS attachment_refs ON thread_attachments(uid);
    CREATE TRIGGER IF NOT EXISTS drop_last_attachment AFTER DELETE ON thread_attachments
    BEGIN
        DELETE FROM pending_attachments WHERE uid=OLD.uid
            AND NOT EXISTS (SELECT 1 FROM thread_attachments WHERE uid=OLD.uid);
    END;
";

pub struct AttachmentUpload {
    pub uid: Uuid,
    pub message_uid: Uuid,
    pub size: u64,
    pub sha256: [u8; 32],
}

/// Trusted daemon policy in bytes, independent of client-supplied metadata.
pub struct AttachmentLimits {
    pub file: u64,
    pub message: u64,
    pub user: u64,
}

pub(super) fn expire(db: &Connection) -> io::Result<()> {
    db.execute(
        "DELETE FROM pending_attachments WHERE expires_ms <= ?1 AND NOT EXISTS
         (SELECT 1 FROM thread_attachments a WHERE a.uid=pending_attachments.uid)",
        [now_ms()],
    )
    .map_err(db_err)?;
    Ok(())
}

impl Store {
    /// Reserve a new upload or recover its durable next offset. A retry must
    /// match every field, including the authenticated actor and the message.
    pub fn begin_attachment(
        &mut self,
        actor: &ActorId,
        upload: &AttachmentUpload,
        limits: &AttachmentLimits,
    ) -> io::Result<u64> {
        let AttachmentUpload {
            uid,
            message_uid,
            size,
            sha256,
        } = *upload;
        if uid.is_nil()
            || message_uid.is_nil()
            || size == 0
            || size > limits.file
            || size > i64::MAX as u64
        {
            return Err(io::Error::other("invalid attachment"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        expire(&tx)?;
        let key = uid.to_string();
        let message = message_uid.to_string();
        let existing = tx
            .query_row(
                "SELECT confirmed FROM pending_attachments
                 WHERE uid=?1 AND actor=?2 AND message_uid=?3 AND size=?4 AND digest=?5",
                params![key, actor.as_str(), message, size, sha256],
                |row| row.get::<_, u64>(0),
            )
            .optional()
            .map_err(db_err)?;
        if let Some(offset) = existing {
            tx.commit().map_err(db_err)?;
            return Ok(offset);
        }
        let (count, used, in_message): (u64, u64, u64) = tx
            .query_row(
                "SELECT count(*), coalesce(sum(size), 0),
                    coalesce(sum(size) FILTER (WHERE message_uid=?1), 0)
                 FROM pending_attachments",
                [&message],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(db_err)?;
        if count >= MAX_PENDING
            || size > limits.user.min(i64::MAX as u64).saturating_sub(used)
            || size > limits.message.saturating_sub(in_message)
        {
            return Err(io::Error::other("attachment quota exceeded"));
        }
        let inserted = tx.execute(
            "INSERT INTO pending_attachments (uid, actor, message_uid, size, digest, confirmed, expires_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6) ON CONFLICT(uid) DO NOTHING",
            params![key, actor.as_str(), message, size, sha256, now_ms() + TTL_MS],
        ).map_err(db_err)?;
        if inserted == 0 {
            return Err(io::Error::other("attachment conflict"));
        }
        tx.commit().map_err(db_err)?;
        Ok(0)
    }

    /// Resolve the exact ordered list bound when the message entered the queue.
    /// No client-provided identity or path is needed after a daemon restart.
    pub(crate) fn turn_prompt(
        &self,
        thread: Uuid,
        text: &str,
        note: Option<&str>,
        acp: &mut Acp,
    ) -> io::Result<String> {
        let message = self
            .active_turn(thread)
            .ok()
            .flatten()
            .ok_or_else(|| io::Error::other("no active turn"))?;
        let mut query = self
            .conn
            .prepare(
                "SELECT m.digest, a.uid, p.actor FROM thread_messages m
             LEFT JOIN thread_attachments a ON a.thread_uid=m.thread_uid AND a.message_uid=m.uid
             LEFT JOIN pending_attachments p ON p.uid=a.uid
             WHERE m.thread_uid=?1 AND m.uid=?2 ORDER BY a.position",
            )
            .map_err(db_err)?;
        let mut rows = query
            .query(params![thread.to_string(), message.to_string()])
            .map_err(db_err)?;
        let mut ids = Vec::new();
        let mut actor = None;
        while let Some(row) = rows.next().map_err(db_err)? {
            let digest: String = row.get(0).map_err(db_err)?;
            if !digest.starts_with("attached:") {
                return match note {
                    Some(note) => acp
                        .prompt_with_note_and_attachments(
                            text,
                            Some(note),
                            &[],
                            MAX_INPUT_FRAME_BYTES,
                        )
                        .map_err(io::Error::other),
                    None => acp
                        .prompt(text)
                        .ok_or_else(|| io::Error::other("agent not ready")),
                };
            }
            let uid: String = row.get(1).map_err(db_err)?;
            ids.push(uid.parse().map_err(io::Error::other)?);
            let principal: String = row.get(2).map_err(db_err)?;
            actor = Some(ActorId::parse(&principal).map_err(io::Error::other)?);
        }
        let actor = actor.ok_or_else(|| io::Error::other("message unavailable"))?;
        self.attachment_prompt_with_note(&actor, message, &ids, text, note, acp)
    }

    /// Prepare a single bounded ACP request. On failure the caller can warn
    /// the operator and retry the same turn without sending a partial prompt.
    pub fn attachment_prompt(
        &self,
        actor: &ActorId,
        message: Uuid,
        ids: &[Uuid],
        text: &str,
        acp: &mut Acp,
    ) -> io::Result<String> {
        self.attachment_prompt_with_note(actor, message, ids, text, None, acp)
    }

    fn attachment_prompt_with_note(
        &self,
        actor: &ActorId,
        message: Uuid,
        ids: &[Uuid],
        text: &str,
        note: Option<&str>,
        acp: &mut Acp,
    ) -> io::Result<String> {
        let files = self.prompt_files(actor, message, ids)?;
        acp.prompt_with_note_and_attachments(text, note, &files, MAX_INPUT_FRAME_BYTES)
            .map_err(io::Error::other)
    }

    /// Recheck ownership and bytes when preparing a prompt, even after restart.
    /// No part of a mixed selection is returned if a single upload is missing.
    fn prompt_files(
        &self,
        actor: &ActorId,
        message: Uuid,
        ids: &[Uuid],
    ) -> io::Result<Vec<PromptFile>> {
        let mut budget = MAX_INPUT_FRAME_BYTES;
        let mut seen = std::collections::BTreeSet::new();
        let mut files = Vec::new();
        let now = now_ms();
        let mut metadata = self
            .conn
            .prepare(
                "SELECT size, digest FROM pending_attachments
             WHERE uid=?1 AND actor=?2 AND message_uid=?3 AND confirmed=size
             AND (expires_ms>?4 OR EXISTS (SELECT 1 FROM thread_attachments a
                 WHERE a.uid=pending_attachments.uid))",
            )
            .map_err(db_err)?;
        for &uid in ids {
            if !seen.insert(uid) {
                return Err(io::Error::other("duplicate attachment"));
            }
            let key = uid.to_string();
            let (size, digest): (usize, [u8; 32]) = metadata
                .query_row(
                    params![key, actor.as_str(), message.to_string(), now],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| io::Error::other("attachment unavailable"))?;
            budget = budget
                .checked_sub(size)
                .ok_or_else(|| io::Error::other("attachments too large"))?;
            let mut data = Vec::with_capacity(size);
            let actual = scan_blocks(&self.conn, &key, |block| {
                if block.len() > size - data.len() {
                    return Err(io::Error::other("invalid attachment size"));
                }
                data.extend_from_slice(block);
                Ok(())
            })?;
            if data.len() != size || actual != digest {
                return Err(io::Error::other("attachment checksum mismatch"));
            }
            files.push(PromptFile { uid, data });
        }
        Ok(files)
    }

    /// Commit one full block (or the final short tail) before acknowledging
    /// it. If an acknowledgement is lost, call begin_attachment again.
    pub fn append_attachment(
        &mut self,
        actor: &ActorId,
        uid: Uuid,
        offset: u64,
        data: &[u8],
    ) -> io::Result<u64> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let key = uid.to_string();
        let (size, confirmed, digest): (u64, u64, [u8; 32]) = tx
            .query_row(
                "SELECT size, confirmed, digest FROM pending_attachments
                 WHERE uid=?1 AND actor=?2 AND expires_ms>?3",
                params![key, actor.as_str(), now_ms()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(db_err)?
            .ok_or_else(|| io::Error::other("attachment unavailable"))?;
        let expected = (size - confirmed).min(ARTIFACT_CHUNK_BYTES as u64);
        if confirmed != offset || expected == 0 || data.len() as u64 != expected {
            return Err(io::Error::other("invalid attachment block"));
        }
        tx.execute(
            "INSERT INTO attachment_blocks (uid, pos, data) VALUES (?1, ?2, ?3)",
            params![key, offset, data],
        )
        .map_err(db_err)?;
        let next = confirmed + expected;
        if next == size && scan_blocks(&tx, &key, |_| Ok(()))? != digest {
            // A bad earlier block cannot be repaired by retrying the tail.
            tx.execute("DELETE FROM pending_attachments WHERE uid=?1", [&key])
                .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            return Err(io::Error::other("attachment checksum mismatch"));
        }
        tx.execute(
            "UPDATE pending_attachments SET confirmed=?2, expires_ms=?3 WHERE uid=?1",
            params![key, next, now_ms() + TTL_MS],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(next)
    }
}

pub(super) fn scan_blocks(
    db: &Connection,
    uid: &str,
    mut visit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<[u8; 32]> {
    let mut stmt = db
        .prepare("SELECT data FROM attachment_blocks WHERE uid=?1 ORDER BY pos")
        .map_err(db_err)?;
    let mut rows = stmt.query([uid]).map_err(db_err)?;
    let mut hash = Sha256::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        let block = row
            .get_ref(0)
            .map_err(db_err)?
            .as_blob()
            .map_err(io::Error::other)?;
        visit(block)?;
        hash.update(block);
    }
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests;
