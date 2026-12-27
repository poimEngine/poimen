//! Pending message attachments (P61). This database belongs to one OS user.
//! Reserve the entire file before accepting bytes, across all of that user's
//! clients. The authenticated actor scopes access, never the supplied filename.
use super::{Store, db_err, now_ms};
use poimen_domain::access::ActorId;
use poimen_protocol::v2::artifacts::ARTIFACT_CHUNK_BYTES;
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
        "DELETE FROM pending_attachments WHERE expires_ms <= ?1",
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
        if next == size && hash_blocks(&tx, &key)? != digest {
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

fn hash_blocks(db: &Connection, uid: &str) -> io::Result<[u8; 32]> {
    let mut stmt = db
        .prepare("SELECT data FROM attachment_blocks WHERE uid=?1 ORDER BY pos")
        .map_err(db_err)?;
    let mut rows = stmt.query([uid]).map_err(db_err)?;
    let mut hash = Sha256::new();
    while let Some(row) = rows.next().map_err(db_err)? {
        hash.update(
            row.get_ref(0)
                .map_err(db_err)?
                .as_blob()
                .map_err(io::Error::other)?,
        );
    }
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests;
