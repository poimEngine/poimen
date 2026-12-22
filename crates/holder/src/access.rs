//! Holder-side input authorization gate, pending-write cancellation on revocation,
//! and separate internal path for terminal-generated replies.

use poimen_protocol::holder::HolderRole;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessRejection {
    UnknownGrant,
    ObserverCannotWrite,
    Revoked,
}

impl fmt::Display for AccessRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownGrant => f.write_str("unknown access grant"),
            Self::ObserverCannotWrite => f.write_str("observer grant cannot inject PTY input"),
            Self::Revoked => f.write_str("access grant has been revoked"),
        }
    }
}

impl std::error::Error for AccessRejection {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GrantEntry {
    role: HolderRole,
    revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedWrite {
    pub grant_id: Option<String>,
    pub input_seq: u64,
    pub data: Vec<u8>,
}

/// Next chunk ready to commit to the PTY fd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitItem {
    /// Internal terminal-generated reply (always prioritized and never gated by writer revocation).
    TerminalReply(Vec<u8>),
    /// Authorized user/agent write.
    UserWrite(QueuedWrite),
}

/// Enforces per-grant write authorization, cancels uncommitted queued writes on revocation,
/// and keeps terminal-generated replies on a separate internal queue.
#[derive(Debug, Default)]
pub struct InputGate {
    grants: BTreeMap<String, GrantEntry>,
    pending_user: VecDeque<QueuedWrite>,
    pending_replies: VecDeque<Vec<u8>>,
}

impl InputGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Repeated delivery cannot change a role or clear a revocation.
    pub fn grant(&mut self, grant_id: String, role: HolderRole) -> bool {
        let entry = self.grants.entry(grant_id).or_insert(GrantEntry {
            role,
            revoked: false,
        });
        !entry.revoked && entry.role == role
    }

    /// Revoke `grant_id` and immediately cancel every uncommitted pending write queued under it.
    /// Returns the number of pending writes canceled.
    pub fn revoke(&mut self, grant_id: &str) -> usize {
        if let Some(entry) = self.grants.get_mut(grant_id) {
            entry.revoked = true;
        } else {
            self.grants.insert(
                grant_id.to_owned(),
                GrantEntry {
                    role: HolderRole::Observer,
                    revoked: true,
                },
            );
        }
        let before = self.pending_user.len();
        self.pending_user
            .retain(|w| w.grant_id.as_deref() != Some(grant_id));
        before - self.pending_user.len()
    }

    /// Validate whether `grant_id` is currently authorized to inject PTY input.
    /// An authenticated owner uses the separate control path in the socket handler.
    pub fn check_write(&self, grant_id: Option<&str>) -> Result<(), AccessRejection> {
        let Some(gid) = grant_id else {
            return Err(AccessRejection::UnknownGrant);
        };
        let entry = self.grants.get(gid).ok_or(AccessRejection::UnknownGrant)?;
        if entry.revoked {
            return Err(AccessRejection::Revoked);
        }
        if entry.role != HolderRole::Writer {
            return Err(AccessRejection::ObserverCannotWrite);
        }
        Ok(())
    }

    /// Admit a user/agent write onto the uncommitted queue if its grant is currently live.
    pub fn enqueue_user_write(
        &mut self,
        grant_id: Option<String>,
        input_seq: u64,
        data: Vec<u8>,
    ) -> Result<(), AccessRejection> {
        self.check_write(grant_id.as_deref())?;
        self.pending_user.push_back(QueuedWrite {
            grant_id,
            input_seq,
            data,
        });
        Ok(())
    }

    /// Enqueue an internal terminal-generated reply (never subject to writer grants or revocation).
    pub fn enqueue_terminal_reply(&mut self, data: Vec<u8>) {
        if !data.is_empty() {
            self.pending_replies.push_back(data);
        }
    }

    pub fn pending_user_len(&self) -> usize {
        self.pending_user.len()
    }

    pub fn pending_replies_len(&self) -> usize {
        self.pending_replies.len()
    }

    /// Pop the next authorized item to commit to the PTY, prioritizing internal terminal replies.
    pub fn pop_next_commit(&mut self) -> Option<CommitItem> {
        if let Some(reply) = self.pending_replies.pop_front() {
            return Some(CommitItem::TerminalReply(reply));
        }
        while let Some(w) = self.pending_user.pop_front() {
            if self.check_write(w.grant_id.as_deref()).is_ok() {
                return Some(CommitItem::UserWrite(w));
            }
        }
        None
    }
}
