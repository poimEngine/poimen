//! Operator client for authorized replication. Each round trip carries at most
//! one page or one chunk. The destination's receipt is the durable resume point.
use crate::{PoimenClient, SdkError};
pub use poimen_protocol::library_mesh::*;
use poimen_protocol::{RequestBody, ResponseBody};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Default, Debug, PartialEq, Eq)]
pub struct SyncStats {
    pub heads: usize,
    pub chunks: usize,
    pub bytes: usize,
}
pub fn source_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn invalid() -> SdkError {
    SdkError::UnexpectedResponse("invalid library response".into())
}

impl PoimenClient {
    pub fn library_mesh(&mut self, command: Command) -> Result<Answer, SdkError> {
        if !self.supports(CAPABILITY) {
            return Err(SdkError::Daemon {
                code: poimen_protocol::ErrorCode::UnsupportedVersion,
                message: "daemon lacks library mesh v1".into(),
            });
        }
        match self.call(RequestBody::LibraryMesh {
            command: Box::new(command),
        })? {
            ResponseBody::LibraryMesh { answer } => Ok(*answer),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            _ => Err(invalid()),
        }
    }

    pub fn sync_library(
        &mut self,
        peer: &str,
        scope: &Scope,
        push: bool,
    ) -> Result<SyncStats, SdkError> {
        sync(
            |remote, action| {
                let request = PeerRequest::Transfer {
                    scope: scope.clone(),
                    action,
                };
                self.library_mesh(if remote {
                    Command::Remote {
                        peer: peer.into(),
                        request,
                    }
                } else {
                    Command::Local { request }
                })
            },
            push,
        )
    }

    pub fn library_heads(&mut self, scope: &Scope) -> Result<Vec<Entry>, SdkError> {
        pages(|action| {
            self.library_mesh(Command::Local {
                request: PeerRequest::Transfer {
                    scope: scope.clone(),
                    action,
                },
            })
        })
    }

    pub fn library_entry(&mut self, scope: &Scope, id: &str) -> Result<Entry, SdkError> {
        let Answer::Metadata { entry } = self.library_mesh(Command::Local {
            request: PeerRequest::Transfer {
                scope: scope.clone(),
                action: Transfer::Metadata { id: id.into() },
            },
        })?
        else {
            return Err(invalid());
        };
        if entry.id != id || !entry.revision.bounded() {
            return Err(invalid());
        }
        Ok(entry)
    }

    pub fn library_source(&mut self, scope: &Scope, entry: &Entry) -> Result<Vec<u8>, SdkError> {
        let mut out = Vec::new();
        if !entry.revision.bounded() {
            return Err(invalid());
        }
        while out.len() < entry.revision.size as usize {
            let offset = out.len() as u32;
            let action = Transfer::Chunk {
                id: entry.id.clone(),
                offset,
            };
            let answer = self.library_mesh(Command::Local {
                request: PeerRequest::Transfer {
                    scope: scope.clone(),
                    action,
                },
            })?;
            let bytes = chunk(answer, offset, entry.revision.size)?;
            out.extend_from_slice(&bytes);
        }
        if source_digest(&out) != entry.revision.blob {
            return Err(invalid());
        }
        Ok(out)
    }

    pub fn restore_mesh_revision(
        &mut self,
        scope: &Scope,
        base: &str,
        historical: &str,
        id: &str,
    ) -> Result<(), SdkError> {
        let entry = self.library_entry(scope, historical)?;
        let bytes = self.library_source(scope, &entry)?;
        let mut revision = entry.revision;
        revision.parents = vec![base.into()];
        revision.deleted = false;
        self.save_mesh_revision(scope, id, revision, &bytes)
    }

    /// An explicit edit or reviewed merge. The daemon checks the parent set at commit.
    pub fn save_mesh_revision(
        &mut self,
        scope: &Scope,
        id: &str,
        rev: Revision,
        source: &[u8],
    ) -> Result<(), SdkError> {
        if !rev.bounded() || rev.size as usize != source.len() || rev.blob != source_digest(source)
        {
            return Err(invalid());
        }
        let mut answer = self.library_mesh(Command::Save {
            scope: scope.clone(),
            id: id.into(),
            revision: rev,
        })?;
        loop {
            match answer {
                Answer::Receipt { offset: None } => return Ok(()),
                Answer::Receipt {
                    offset: Some(offset),
                } if (offset as usize) < source.len() => {
                    let start = offset as usize;
                    let data =
                        ArtifactChunk::encode(&source[start..source.len().min(start + CHUNK)]);
                    answer = self.library_mesh(Command::SaveChunk {
                        scope: scope.clone(),
                        id: id.into(),
                        offset,
                        data,
                    })?;
                    if matches!(answer,Answer::Receipt{offset:Some(n)} if n<=offset) {
                        return Err(invalid());
                    }
                }
                _ => return Err(invalid()),
            }
        }
    }
}

fn pages(
    mut call: impl FnMut(Transfer) -> Result<Answer, SdkError>,
) -> Result<Vec<Entry>, SdkError> {
    let mut entries = Vec::new();
    let mut after = 0;
    loop {
        let Answer::Page {
            entries: batch,
            next,
        } = call(Transfer::Page {
            after,
            heads_only: true,
        })?
        else {
            return Err(invalid());
        };
        if batch.len() > PAGE
            || entries.len() + batch.len() > MAX_REVISIONS
            || !batch
                .iter()
                .all(|e| e.head && revision_id(&e.id) && e.revision.bounded())
        {
            return Err(invalid());
        }
        let full = batch.len() == PAGE;
        entries.extend(batch);
        match next {
            None => return Ok(entries),
            Some(n) if full && n > after => after = n,
            _ => return Err(invalid()),
        }
    }
}

fn chunk(answer: Answer, start: u32, size: u32) -> Result<Vec<u8>, SdkError> {
    let Answer::Chunk { offset, data } = answer else {
        return Err(invalid());
    };
    let bytes = ArtifactChunk::decode(&data).ok_or_else(invalid)?;
    if offset != start
        || bytes.len() != CHUNK.min(size.checked_sub(start).ok_or_else(invalid)? as usize)
        || bytes.is_empty()
    {
        return Err(invalid());
    }
    Ok(bytes)
}

fn sync(
    mut call: impl FnMut(bool, Transfer) -> Result<Answer, SdkError>,
    push: bool,
) -> Result<SyncStats, SdkError> {
    let heads = pages(|action| call(!push, action))?;
    let mut stats = SyncStats {
        heads: heads.len(),
        ..Default::default()
    };
    let mut done = HashSet::new();
    for entry in heads {
        let mut stack = vec![entry];
        let mut visiting = HashSet::new();
        while let Some(e) = stack.pop() {
            if done.contains(&e.id) {
                continue;
            }
            if done.len() + stack.len() >= MAX_REVISIONS + 2 {
                return Err(invalid());
            }
            let offer = Transfer::Offer {
                id: e.id.clone(),
                revision: e.revision.clone(),
            };
            let mut answer = call(push, offer)?;
            if let Answer::Parents { missing } = answer {
                if missing.is_empty()
                    || missing.len() > 2
                    || !visiting.insert(e.id.clone())
                    || !missing
                        .iter()
                        .all(|id| e.revision.parents.contains(id) && !done.contains(id))
                {
                    return Err(invalid());
                }
                stack.push(e);
                for id in missing {
                    let Answer::Metadata { entry } =
                        call(!push, Transfer::Metadata { id: id.clone() })?
                    else {
                        return Err(invalid());
                    };
                    if entry.id != id || !entry.revision.bounded() {
                        return Err(invalid());
                    }
                    stack.push(entry);
                }
                continue;
            }
            while let Answer::Receipt {
                offset: Some(offset),
            } = answer
            {
                let value = call(
                    !push,
                    Transfer::Chunk {
                        id: e.id.clone(),
                        offset,
                    },
                )?;
                let bytes = chunk(value, offset, e.revision.size)?;
                stats.chunks += 1;
                stats.bytes += bytes.len();
                if stats.bytes > MAX_BYTES {
                    return Err(invalid());
                }
                answer = call(
                    push,
                    Transfer::Append {
                        id: e.id.clone(),
                        offset,
                        data: ArtifactChunk::encode(&bytes),
                    },
                )?;
                if matches!(answer,Answer::Receipt{offset:Some(n)} if n!=offset+bytes.len() as u32)
                {
                    return Err(invalid());
                }
            }
            if !matches!(answer, Answer::Receipt { offset: None }) {
                return Err(invalid());
            }
            visiting.remove(&e.id);
            done.insert(e.id);
        }
    }
    Ok(stats)
}

/// Two immutable heads together with the source the operator reviewed.
pub struct Review {
    pub left: Entry,
    pub right: Entry,
    pub left_source: Vec<u8>,
    pub right_source: Vec<u8>,
}
impl Review {
    pub fn load(
        client: &mut PoimenClient,
        scope: &Scope,
        left: &str,
        right: &str,
    ) -> Result<Self, SdkError> {
        let Answer::Review { left, right } = client.library_mesh(Command::Review {
            scope: scope.clone(),
            left: left.into(),
            right: right.into(),
        })?
        else {
            return Err(invalid());
        };
        let (left, right) = (*left, *right);
        let left_source = client.library_source(scope, &left)?;
        let right_source = client.library_source(scope, &right)?;
        Ok(Self {
            left,
            right,
            left_source,
            right_source,
        })
    }

    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (mark, entry) in [('-', &self.left), ('+', &self.right)] {
            out.push(format!(
                "{mark} {}  {}  {}  tags: {}",
                entry.id,
                entry.revision.name,
                if entry.revision.deleted {
                    "deleted"
                } else {
                    "active"
                },
                entry.revision.tags.join(", ")
            ));
        }
        let a = String::from_utf8_lossy(&self.left_source);
        let b = String::from_utf8_lossy(&self.right_source);
        // Trim unchanged context at either end. Keep source text inert in terminals.
        let (left, right) = (a.lines().collect::<Vec<_>>(), b.lines().collect::<Vec<_>>());
        let prefix = left.iter().zip(&right).take_while(|(a, b)| a == b).count();
        let suffix = left[prefix..]
            .iter()
            .rev()
            .zip(right[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        for (sign, lines) in [
            ('-', &left[prefix..left.len() - suffix]),
            ('+', &right[prefix..right.len() - suffix]),
        ] {
            for line in lines {
                let safe: String = line
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                out.push(format!("{sign} {safe}"));
            }
        }
        out
    }

    /// Passing reviewed source creates a live merge. Selecting a side preserves
    /// that side's name, tags, format and deletion state.
    pub fn resolve(
        &self,
        client: &mut PoimenClient,
        scope: &Scope,
        take_right: bool,
        edited: Option<(Format, &[u8])>,
        id: &str,
    ) -> Result<(), SdkError> {
        let (entry, source) = if take_right {
            (&self.right, &self.right_source)
        } else {
            (&self.left, &self.left_source)
        };
        let mut rev = entry.revision.clone();
        rev.parents = vec![self.left.id.clone(), self.right.id.clone()];
        rev.parents.sort();
        let source = match edited {
            Some((format, bytes)) => {
                rev.format = format;
                rev.deleted = false;
                bytes
            }
            None => source.as_slice(),
        };
        rev.size = source.len().try_into().map_err(|_| invalid())?;
        rev.blob = source_digest(source);
        client.save_mesh_revision(scope, id, rev, source)
    }
}
