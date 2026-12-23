//! Project files through the daemon, with pages already joined.
use crate::{ControlClient, ControlError, control::Uuid};
pub use poimen_protocol::v2::files::{
    FileContent, FileEntry, FileKind, FileList, FileMatches, MAX_FILE_BYTES,
};
use poimen_protocol::v2::{Operation, Reply, git::GitPath};
use std::time::Instant;

/// `root` is an absolute directory. A managed agent passes `None`.
pub fn open(
    client: &mut ControlClient,
    workspace: &str,
    root: Option<GitPath>,
    deadline: Instant,
) -> Result<Uuid, ControlError> {
    let operation = Operation::FilesOpen {
        workspace: workspace.into(),
        root,
    };
    match client.call_until(operation, deadline)? {
        Reply::FilesRoot { root } => Ok(root),
        _ => Err(ControlError::InvalidReply),
    }
}

/// The entries of one directory. `None` lists the root.
pub fn list(
    client: &mut ControlClient,
    workspace: &str,
    root: Uuid,
    path: Option<&GitPath>,
    deadline: Instant,
) -> Result<FileList, ControlError> {
    let mut page = None;
    let mut entries = Vec::new();
    let mut known = true;
    loop {
        let operation = Operation::FilesList {
            workspace: workspace.into(),
            root,
            path: path.cloned(),
            page,
        };
        let Reply::FilesList { mut files } = client.call_until(operation, deadline)? else {
            return Err(ControlError::InvalidReply);
        };
        page = files.next.take();
        // A page that adds nothing would never end.
        if page.is_some() && files.entries.is_empty() {
            return Err(ControlError::InvalidReply);
        }
        known &= files.ignored_known;
        entries.append(&mut files.entries);
        if page.is_none() {
            files.entries = entries;
            files.ignored_known = known;
            return Ok(files);
        }
    }
}

pub fn find(
    client: &mut ControlClient,
    workspace: &str,
    root: Uuid,
    query: &str,
    deadline: Instant,
) -> Result<FileMatches, ControlError> {
    let mut page = None;
    let mut paths = Vec::new();
    loop {
        let operation = Operation::FilesFind {
            workspace: workspace.into(),
            root,
            query: query.into(),
            page,
        };
        let Reply::FilesFound { mut matches } = client.call_until(operation, deadline)? else {
            return Err(ControlError::InvalidReply);
        };
        page = matches.next.take();
        if page.is_some() && matches.paths.is_empty() {
            return Err(ControlError::InvalidReply);
        }
        paths.append(&mut matches.paths);
        if page.is_none() {
            matches.paths = paths;
            return Ok(matches);
        }
    }
}

/// The bytes, and the last page for its size, version and flags.
pub fn read(
    client: &mut ControlClient,
    workspace: &str,
    root: Uuid,
    path: &GitPath,
    deadline: Instant,
) -> Result<(Vec<u8>, FileContent), ControlError> {
    let mut page = None;
    let mut bytes = Vec::new();
    loop {
        let operation = Operation::FilesRead {
            workspace: workspace.into(),
            root,
            path: path.clone(),
            page,
        };
        let Reply::FilesContent { content } = client.call_until(operation, deadline)? else {
            return Err(ControlError::InvalidReply);
        };
        let part = content.bytes().ok_or(ControlError::InvalidReply)?;
        page = content.next;
        if page.is_some() && part.is_empty() {
            return Err(ControlError::InvalidReply);
        }
        bytes.extend(part);
        if page.is_none() {
            return Ok((bytes, content));
        }
    }
}
