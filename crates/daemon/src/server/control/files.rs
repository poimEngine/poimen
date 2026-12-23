//! File requests: who may read which root, and how answers are cut in pages.
use super::*;
use crate::git::{Content, Found, Listing};
use poimen_protocol::v2::files::{
    FILE_PAGE_BYTES, FileContent, FileEntry, FileList, FileMatches, FileSaved, MAX_FILE_BYTES,
    MAX_QUERY_BYTES,
};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

const PAGE_ENTRIES: usize = 200;
const PAGE_ROOM: usize = 48 * 1024;

pub(super) enum Files {
    List(PathBuf, Listing),
    Found(String, Found),
    Content(PathBuf, Content),
    /// Parts of a save, with the version they replace.
    Draft(PathBuf, String, Vec<u8>),
}

/// How many of these encoded names fit in one page. At least one always does.
fn fitting(lengths: impl Iterator<Item = usize>) -> usize {
    let mut room = PAGE_ROOM;
    lengths
        .take(PAGE_ENTRIES)
        .take_while(|len| {
            let size = 128 + len;
            let fits = size <= room;
            room = room.saturating_sub(size);
            fits
        })
        .count()
}

fn after(page: git::GitPage, count: usize, left: usize) -> Option<git::GitPage> {
    (count < left).then_some(git::GitPage {
        snapshot: page.snapshot,
        offset: page.offset + count as u32,
    })
}

impl Session<'_> {
    pub(super) fn files_open(&self, workspace: &str, root: Option<git::GitPath>) -> Outcome<Reply> {
        self.authorize(workspace)?;
        let root = match (self.pane, root) {
            (Some(pane), None) => self.agent_root(pane)?,
            (Some(_), Some(_)) => return Err("forbidden"),
            (None, None) => return Err("invalid_request"),
            (None, Some(root)) => {
                let bytes = root.bytes().ok_or("invalid_request")?;
                std::ffi::OsString::from_vec(bytes).into()
            }
        };
        let root = self
            .shared
            .git
            .open_root(&self.principal, workspace, &root)?;
        Ok(Reply::FilesRoot { root })
    }

    pub(super) fn files_list(
        &mut self,
        (conn, deadline): (&UnixStream, u64),
        workspace: &str,
        root: Uuid,
        path: Option<git::GitPath>,
        page: Option<git::GitPage>,
    ) -> Outcome<Reply> {
        self.authorize(workspace)?;
        let opened = self.shared.git.root(&self.principal, workspace, root)?;
        let path = match path {
            Some(path) => crate::git::relative(&path)?,
            None => PathBuf::new(),
        };
        let call = self.git_call(conn, deadline)?;
        let page = match page {
            Some(page) => page,
            None => {
                self.git = None;
                let listing = call.list(&opened, &path)?;
                self.keep(root, KeptBody::Files(Files::List(path.clone(), listing)))
            }
        };
        let KeptBody::Files(Files::List(asked, listing)) = &self.kept(page, root)?.body else {
            return Err("cursor_expired");
        };
        if *asked != path {
            return Err("cursor_expired");
        }
        let rest = listing
            .entries
            .get(page.offset as usize..)
            .ok_or("invalid_request")?;
        let count = fitting(rest.iter().map(|(name, ..)| name.len().div_ceil(3) * 4));
        let names: Vec<_> = rest[..count].iter().map(|(n, ..)| n.as_os_str()).collect();
        // Browsing must work even where Git does not.
        let marks = match call.ignored_labels(&opened.path.join(&path), &names) {
            Err("git_failed" | "git_unavailable") => None,
            other => other?,
        };
        let entries = rest[..count]
            .iter()
            .enumerate()
            .map(|(i, (name, kind, size))| FileEntry {
                name: git::GitPath::new(name.as_bytes()),
                kind: *kind,
                size: *size,
                ignored: marks.as_ref().is_some_and(|m| m[i]),
            })
            .collect();
        let files = FileList {
            root,
            entries,
            ignored_known: marks.is_some(),
            truncated: listing.truncated,
            next: after(page, count, rest.len()),
        };
        if files.next.is_none() {
            self.git = None;
        }
        Ok(Reply::FilesList { files })
    }

    pub(super) fn files_find(
        &mut self,
        (conn, deadline): (&UnixStream, u64),
        workspace: &str,
        root: Uuid,
        query: String,
        page: Option<git::GitPage>,
    ) -> Outcome<Reply> {
        self.authorize(workspace)?;
        if query.is_empty() || query.len() > MAX_QUERY_BYTES {
            return Err("invalid_request");
        }
        let opened = self.shared.git.root(&self.principal, workspace, root)?;
        let page = match page {
            Some(page) => page,
            None => {
                self.git = None;
                let found = self.git_call(conn, deadline)?.find(&opened, &query)?;
                self.keep(root, KeptBody::Files(Files::Found(query.clone(), found)))
            }
        };
        let KeptBody::Files(Files::Found(asked, found)) = &self.kept(page, root)?.body else {
            return Err("cursor_expired");
        };
        if *asked != query {
            return Err("cursor_expired");
        }
        let rest = found
            .paths
            .get(page.offset as usize..)
            .ok_or("invalid_request")?;
        let encoded = |p: &PathBuf| p.as_os_str().len().div_ceil(3) * 4;
        let count = fitting(rest.iter().map(encoded));
        let matches = FileMatches {
            root,
            paths: rest[..count]
                .iter()
                .map(|p| git::GitPath::new(p.as_os_str().as_bytes()))
                .collect(),
            truncated: found.truncated,
            next: after(page, count, rest.len()),
        };
        if matches.next.is_none() {
            self.git = None;
        }
        Ok(Reply::FilesFound { matches })
    }

    pub(super) fn files_read(
        &mut self,
        (conn, deadline): (&UnixStream, u64),
        workspace: &str,
        root: Uuid,
        path: &git::GitPath,
        page: Option<git::GitPage>,
    ) -> Outcome<Reply> {
        self.authorize(workspace)?;
        let opened = self.shared.git.root(&self.principal, workspace, root)?;
        let path = crate::git::relative(path)?;
        let page = match page {
            Some(page) => page,
            None => {
                self.git = None;
                if self.pane.is_some() {
                    // Ignored files hold secrets such as `.env`. If Git cannot
                    // tell, an agent gets the error and not the file.
                    let dir = opened.path.join(path.parent().unwrap_or(Path::new("")));
                    let name = path.file_name().ok_or("invalid_request")?;
                    let marks = self.git_call(conn, deadline)?.ignored(&dir, &[name])?;
                    if marks.is_some_and(|m| m[0]) {
                        return Err("forbidden");
                    }
                }
                let content = opened.read(&path)?;
                self.keep(root, KeptBody::Files(Files::Content(path.clone(), content)))
            }
        };
        let KeptBody::Files(Files::Content(asked, content)) = &self.kept(page, root)?.body else {
            return Err("cursor_expired");
        };
        if *asked != path {
            return Err("cursor_expired");
        }
        let rest = content
            .bytes
            .get(page.offset as usize..)
            .ok_or("invalid_request")?;
        let count = rest.len().min(FILE_PAGE_BYTES);
        let content = FileContent {
            root,
            size: content.size,
            version: content.version.clone(),
            binary: content.binary,
            truncated: content.truncated,
            data: FileContent::encode(&rest[..count]),
            next: after(page, count, rest.len()),
        };
        if content.next.is_none() {
            self.git = None;
        }
        Ok(Reply::FilesContent { content })
    }

    pub(super) fn files_save(
        &mut self,
        workspace: &str,
        root: Uuid,
        path: &git::GitPath,
        version: String,
        (data, last): (String, bool),
        page: Option<git::GitPage>,
    ) -> Outcome<Reply> {
        self.operator(workspace)?;
        let opened = self.shared.git.root(&self.principal, workspace, root)?;
        let path = crate::git::relative(path)?;
        let data = FileContent::decode(&data).ok_or("invalid_request")?;
        if data.len() > FILE_PAGE_BYTES || (data.is_empty() && !last) {
            return Err("invalid_request");
        }
        let page = match page {
            Some(page) => page,
            None => {
                let draft = Files::Draft(path.clone(), version.clone(), Vec::new());
                self.keep(root, KeptBody::Files(draft))
            }
        };
        self.kept(page, root)?;
        // Any mistake below ends this save. The client starts again.
        let Some(mut kept) = self.git.take() else {
            return Err("cursor_expired");
        };
        let KeptBody::Files(Files::Draft(asked, expected, bytes)) = &mut kept.body else {
            return Err("cursor_expired");
        };
        if *asked != path || *expected != version {
            return Err("cursor_expired");
        }
        if page.offset as usize != bytes.len() || bytes.len() + data.len() > MAX_FILE_BYTES {
            return Err("invalid_request");
        }
        bytes.extend(data);
        let mut saved = FileSaved {
            root,
            version: None,
            next: None,
        };
        if last {
            saved.version = Some(self.shared.git.save(&opened, &path, &version, bytes)?);
        } else {
            saved.next = Some(git::GitPage {
                snapshot: page.snapshot,
                offset: bytes.len() as u32,
            });
            self.git = Some(kept);
        }
        Ok(Reply::FilesSaved { saved })
    }
}
