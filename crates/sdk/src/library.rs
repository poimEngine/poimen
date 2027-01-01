//! Local library operations. Paging does not download source bodies.
use crate::{ControlClient, ControlError};
use poimen_protocol::v2::Uuid;
pub use poimen_protocol::v2::library::*;
use poimen_protocol::v2::{Operation, Reply};
use std::time::Instant;

impl ControlClient {
    pub fn flow_head_until(
        &mut self,
        workspace: &str,
        scope: &Scope,
        name: &str,
        deadline: Instant,
    ) -> Result<Entry, ControlError> {
        match self.library_until(
            workspace,
            scope,
            Command::Lookup {
                name: name.to_owned(),
            },
            deadline,
        )? {
            Answer::Head { entry } => Ok(entry),
            _ => Err(ControlError::InvalidReply),
        }
    }

    pub fn library_until(
        &mut self,
        workspace: &str,
        scope: &Scope,
        command: Command,
        deadline: Instant,
    ) -> Result<Answer, ControlError> {
        match self.call_until(
            Operation::FlowLibrary {
                workspace: workspace.into(),
                scope: scope.clone(),
                command,
            },
            deadline,
        )? {
            Reply::FlowLibrary { result } => Ok(result),
            _ => Err(ControlError::InvalidReply),
        }
    }

    pub fn save_flow_until(
        &mut self,
        workspace: &str,
        scope: &Scope,
        edit: Edit,
        source: &str,
        deadline: Instant,
    ) -> Result<Entry, ControlError> {
        if source.len() > poimen_domain::flow::MAX_DOCUMENT_BYTES {
            return Err(ControlError::Rejected {
                code: "document_too_large".into(),
                message: "Flow exceeds the source limit".into(),
            });
        }
        let Answer::Upload { upload, offset: 0 } =
            self.library_until(workspace, scope, Command::Begin { edit }, deadline)?
        else {
            return Err(ControlError::InvalidReply);
        };
        let mut start = 0;
        while start < source.len() {
            let mut end = source.len().min(start + CHUNK_BYTES);
            while !source.is_char_boundary(end) {
                end -= 1;
            }
            let cmd = Command::Append {
                upload,
                offset: start as u32,
                text: source[start..end].to_owned(),
            };
            match self.library_until(workspace, scope, cmd, deadline)? {
                Answer::Upload { upload: id, offset } if id == upload && offset as usize == end => {
                    start = end
                }
                _ => return Err(ControlError::InvalidReply),
            }
        }
        match self.library_until(workspace, scope, Command::Save { upload }, deadline)? {
            Answer::Saved { entry } => Ok(entry),
            _ => Err(ControlError::InvalidReply),
        }
    }

    pub fn open_flow_until(
        &mut self,
        workspace: &str,
        scope: &Scope,
        id: Uuid,
        mut revision: Option<Uuid>,
        deadline: Instant,
    ) -> Result<(Entry, String), ControlError> {
        use sha2::{Digest, Sha256};
        let mut source = String::new();
        loop {
            let received = source.len() as u32;
            let Answer::Content {
                entry,
                offset,
                text,
                next,
            } = self.library_until(
                workspace,
                scope,
                Command::Open {
                    id,
                    revision,
                    offset: received,
                },
                deadline,
            )?
            else {
                return Err(ControlError::InvalidReply);
            };
            if entry.id != id
                || revision.is_some_and(|r| r != entry.revision)
                || offset != received
                || entry.length as usize > poimen_domain::flow::MAX_DOCUMENT_BYTES
                || text.len() > CHUNK_BYTES
            {
                return Err(ControlError::InvalidReply);
            }
            source.push_str(&text);
            if source.len() > entry.length as usize {
                return Err(ControlError::InvalidReply);
            }
            match next {
                Some(end)
                    if end > received && end as usize == source.len() && end < entry.length =>
                {
                    revision = Some(entry.revision)
                }
                None if source.len() == entry.length as usize
                    && format!("{:x}", Sha256::digest(source.as_bytes())) == entry.digest =>
                {
                    return Ok((entry, source));
                }
                _ => return Err(ControlError::InvalidReply),
            }
        }
    }
}

pub(crate) fn matches(command: &Command, result: &Answer) -> bool {
    match (command, result) {
        (Command::Review { .. }, Answer::Review { fingerprint, .. }) => fingerprint.len() == 64,
        (
            Command::Review { id, revision, .. },
            Answer::BindingReview {
                id: actual,
                revision: rev,
                plan,
            },
        ) => id == actual && revision == rev && plan["preview"] == true,
        (Command::Lookup { name }, Answer::Head { entry }) => &entry.name == name && !entry.deleted,
        (
            Command::Gallery { offset, anchor, .. },
            Answer::Gallery {
                rows,
                total,
                position,
                snapshot,
            },
        ) => {
            rows.len() == total.saturating_sub(*offset).min(MAX_PAGE as u32) as usize
                && rows
                    .iter()
                    .all(|r| !r.entry.deleted && r.entry.sequence <= *snapshot)
                && rows.windows(2).all(|p| {
                    (!p[0].event_driven, &p[0].entry.name) < (!p[1].event_driven, &p[1].entry.name)
                })
                && position.is_none_or(|rank| {
                    anchor.is_some()
                        && rank < *total
                        && rank
                            .checked_sub(*offset)
                            .and_then(|i| rows.get(i as usize))
                            .is_none_or(|r| Some(&r.entry.name) == anchor.as_ref())
                })
        }
        (
            Command::List {
                limit,
                cursor,
                deleted,
                ..
            },
            Answer::Page {
                entries,
                next,
                snapshot,
            },
        ) => {
            entries.len() <= usize::from(*limit)
                && cursor.as_ref().is_none_or(|c| {
                    c.snapshot == *snapshot && entries.first().is_none_or(|e| e.id > c.after)
                })
                && entries.windows(2).all(|pair| pair[0].id < pair[1].id)
                && entries
                    .iter()
                    .all(|e| e.sequence <= *snapshot && (*deleted || !e.deleted))
                && next.as_ref().is_none_or(|c| {
                    c.snapshot == *snapshot && entries.last().is_some_and(|e| e.id == c.after)
                })
        }
        (
            Command::Open {
                id,
                revision,
                offset,
            },
            Answer::Content {
                entry,
                offset: returned,
                text,
                ..
            },
        ) => {
            entry.id == *id
                && revision.is_none_or(|r| r == entry.revision)
                && returned == offset
                && text.len() <= CHUNK_BYTES
        }
        (Command::Begin { .. }, Answer::Upload { offset: 0, .. }) => true,
        (
            Command::Append {
                upload,
                offset,
                text,
            },
            Answer::Upload {
                upload: actual,
                offset: end,
            },
        ) => upload == actual && (*offset as usize).checked_add(text.len()) == Some(*end as usize),
        (Command::Save { .. }, Answer::Saved { entry }) => !entry.deleted,
        (Command::Rename { id, base, name }, Answer::Saved { entry }) => {
            entry.id == *id && entry.parent == Some(*base) && entry.name == *name
        }
        (Command::Duplicate { id, name, .. }, Answer::Saved { entry }) => {
            entry.id != *id && entry.name == *name
        }
        (Command::Delete { id, base }, Answer::Saved { entry }) => {
            entry.id == *id && entry.parent == Some(*base) && entry.deleted
        }
        (Command::Restore { id, base, .. }, Answer::Saved { entry }) => {
            entry.id == *id && entry.parent == Some(*base) && !entry.deleted
        }
        (
            Command::Changes { after, limit },
            Answer::Changes {
                entries, cursor, ..
            },
        ) => {
            entries.len() <= usize::from(*limit)
                && entries.first().is_none_or(|e| e.sequence > *after)
                && entries.windows(2).all(|p| p[0].sequence < p[1].sequence)
                && *cursor == entries.last().map_or(*after, |e| e.sequence)
        }
        (
            Command::Start {
                id,
                revision,
                binding_fingerprint: None,
                ..
            },
            Answer::BindingReview {
                id: reviewed,
                revision: rev,
                plan,
            },
        ) => id == reviewed && revision == rev && plan["preview"] == true,
        (Command::Start { request_id, .. }, Answer::Started { uid, .. }) => request_id == uid,
        (Command::Refresh, Answer::Refreshed { .. })
        | (
            Command::SetLimits { .. } | Command::Storage | Command::Collect,
            Answer::Storage { .. },
        ) => true,
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct FlowLaunch {
    pub options: LaunchOptions,
    pub workspace: String,
    pub scope: Scope,
    pub id: Uuid,
    pub revision: Uuid,
    pub request_id: Uuid,
    pub cwd: String,
    pub input_revision: String,
    pub goal: String,
    pub task_uid: Option<String>,
}

impl FlowLaunch {
    pub fn review(
        &self,
        client: &mut ControlClient,
        deadline: Instant,
    ) -> Result<serde_json::Value, ControlError> {
        let action = Command::Review {
            options: self.options.clone(),
            id: self.id,
            revision: self.revision,
            cwd: self.cwd.clone(),
            input_revision: self.input_revision.clone(),
            goal: self.goal.clone(),
            task_uid: self.task_uid.clone(),
        };
        match client.library_until(&self.workspace, &self.scope, action, deadline)? {
            Answer::Review {
                fingerprint,
                details,
            } => Ok(serde_json::json!({"preview":true,"review":fingerprint,"nodes":details})),
            Answer::BindingReview { plan, .. } => {
                if let Some(reason) = plan["diagnostic"].as_str() {
                    return Err(ControlError::Rejected {
                        code: "binding_preflight".into(),
                        message: reason.into(),
                    });
                }
                if plan["review"].as_str().is_none_or(|s| s.len() != 64) {
                    return Err(ControlError::InvalidReply);
                }
                Ok(plan)
            }
            _ => Err(ControlError::InvalidReply),
        }
    }
    pub fn start(
        &self,
        client: &mut ControlClient,
        fingerprint: Option<String>,
        deadline: Instant,
    ) -> Result<(Uuid, u64, u64), ControlError> {
        let action = Command::Start {
            options: self.options.clone(),
            id: self.id,
            revision: self.revision,
            request_id: self.request_id,
            cwd: self.cwd.clone(),
            input_revision: self.input_revision.clone(),
            goal: self.goal.clone(),
            task_uid: self.task_uid.clone(),
            binding_fingerprint: fingerprint,
        };
        match client.library_until(&self.workspace, &self.scope, action, deadline)? {
            Answer::Started {
                uid,
                resource_version,
                generation,
            } => Ok((uid, resource_version, generation)),
            _ => Err(ControlError::InvalidReply),
        }
    }
}
