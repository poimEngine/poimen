//! Local library operations. Paging does not download source bodies.
use crate::{ControlClient, ControlError};
use poimen_protocol::v2::Uuid;
pub use poimen_protocol::v2::library::*;
use poimen_protocol::v2::{Operation, Reply};
use std::time::Instant;

impl ControlClient {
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
