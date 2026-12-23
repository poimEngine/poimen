//! Reading project files below an opened root. Every directory on the way is
//! held open without following links, so replacing one cannot redirect a read.
use super::*;
use poimen_local::{Target, directory_names, entry_at, open_beneath, open_dir};
use poimen_protocol::v2::files::{FileKind, MAX_FILE_BYTES};
use std::ffi::OsString;
use std::fs::File;

const MAX_LISTED: usize = 10_000;
const MAX_FOUND: usize = 1000;
const MAX_VISITED: usize = 100_000;

pub(crate) struct Root {
    pub path: PathBuf,
    dir: File,
}

pub(crate) struct Listing {
    pub entries: Vec<(OsString, FileKind, u64)>,
    pub truncated: bool,
}

pub(crate) struct Found {
    pub paths: Vec<PathBuf>,
    pub truncated: bool,
}

pub(crate) struct Content {
    pub bytes: Vec<u8>,
    pub size: u64,
    pub version: Option<String>,
    pub binary: bool,
    pub truncated: bool,
}

fn hidden(name: &OsStr) -> bool {
    name.eq_ignore_ascii_case(".git")
}

fn denied(error: io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::NotFound => "not_found",
        _ => "unreadable_file",
    }
}

fn in_repository(path: &Path) -> bool {
    path.ancestors()
        .any(|dir| dir.join(".git").symlink_metadata().is_ok())
}

impl Service {
    /// Open the directory behind an ID and make sure it is still the same one.
    pub(crate) fn root(&self, principal: &str, workspace: &str, id: Uuid) -> Outcome<Root> {
        let path = self.locate(principal, workspace, id)?;
        let dir = open_dir(&path).map_err(denied)?;
        let meta = dir.metadata().map_err(denied)?;
        let same = lock(&self.known)
            .get(&id)
            .is_some_and(|k| (k.device, k.inode) == (meta.dev(), meta.ino()));
        if same {
            Ok(Root { path, dir })
        } else {
            Err("not_found")
        }
    }

    pub(crate) fn open_root(&self, principal: &str, workspace: &str, root: &Path) -> Outcome<Uuid> {
        if !root.is_absolute() {
            return Err("invalid_request");
        }
        let path = root.canonicalize().map_err(denied)?;
        if path.iter().any(hidden) {
            return Err("invalid_request");
        }
        let (device, inode) = identity(&path).ok_or("invalid_request")?;
        Ok(self.register(Known {
            principal: principal.into(),
            workspace: workspace.into(),
            path,
            device,
            inode,
        }))
    }
}

impl Call<'_> {
    fn alive(&self) -> Outcome<()> {
        if self.gone() {
            Err("cancelled")
        } else if Instant::now() >= self.until {
            Err("deadline_expired")
        } else {
            Ok(())
        }
    }

    /// Which names of one directory Git ignores. `None` outside a repository.
    pub(crate) fn ignored(&self, dir: &Path, names: &[&OsStr]) -> Outcome<Option<Vec<bool>>> {
        if !in_repository(dir) {
            return Ok(None);
        }
        self.check_ignore(dir, names, true).map(Some)
    }

    /// `ignored` for a whole page. Git looks through the index for every name,
    /// so match the patterns alone first and confirm only what they match.
    /// Only a label: a `.gitignore` left out of a sparse checkout is missed,
    /// so never decide access with this.
    pub(crate) fn ignored_labels(
        &self,
        dir: &Path,
        names: &[&OsStr],
    ) -> Outcome<Option<Vec<bool>>> {
        if !in_repository(dir) {
            return Ok(None);
        }
        let mut marks = self.check_ignore(dir, names, false)?;
        let matched: Vec<usize> = (0..names.len()).filter(|&i| marks[i]).collect();
        let again: Vec<&OsStr> = matched.iter().map(|&i| names[i]).collect();
        let exact = self.check_ignore(dir, &again, true)?;
        for (i, ignored) in matched.into_iter().zip(exact) {
            marks[i] = ignored;
        }
        Ok(Some(marks))
    }

    fn check_ignore(&self, dir: &Path, names: &[&OsStr], index: bool) -> Outcome<Vec<bool>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let mut command = plain(dir);
        command
            .args(["-c", "core.fsmonitor=false", "check-ignore"])
            .args(["--verbose", "--non-matching", "-z", "--stdin"])
            .args((!index).then_some("--no-index"))
            .env("GIT_OPTIONAL_LOCKS", "0");
        let mut input = Vec::new();
        for name in names {
            // The prefix keeps `:(magic)` names literal.
            input.extend_from_slice(b"./");
            input.extend_from_slice(name.as_bytes());
            input.push(0);
        }
        // Exit 1 only means that nothing is ignored. Count the answers instead.
        let mut out = Vec::new();
        self.run_with(&mut command, Some(input), false, &mut |bytes| {
            out.extend_from_slice(bytes);
            out.len() <= 4 * STATUS_BYTES
        })?;
        let fields: Vec<&[u8]> = out
            .split_inclusive(|&b| b == 0)
            .filter_map(|f| f.strip_suffix(&[0]))
            .collect();
        // Source, line, pattern and path. A `!` pattern takes the file back.
        let marks: Vec<bool> = fields
            .chunks_exact(4)
            .map(|f| !f[0].is_empty() && !f[2].starts_with(b"!"))
            .collect();
        if marks.len() == names.len() {
            Ok(marks)
        } else {
            Err("git_failed")
        }
    }

    pub(crate) fn list(&self, root: &Root, path: &Path) -> Outcome<Listing> {
        let dir = open_beneath(&root.dir, path, true).map_err(denied)?;
        let (names, truncated) = self.names(&dir, MAX_LISTED)?;
        let mut entries = Vec::with_capacity(names.len());
        for name in names {
            // It may have been removed since we read the directory.
            if let Ok((mode, size)) = entry_at(&dir, &name) {
                entries.push((name, mode, size));
            }
        }
        entries.sort();
        Ok(Listing {
            entries: entries
                .into_iter()
                .map(|(name, mode, size)| (name, kind(mode), size))
                .collect(),
            truncated,
        })
    }

    fn names(&self, dir: &File, limit: usize) -> Outcome<(Vec<OsString>, bool)> {
        let mut names = Vec::new();
        let mut truncated = false;
        let mut stopped = Ok(());
        directory_names(dir, &mut |name| {
            if hidden(&name) {
                return true;
            }
            if names.len() >= limit {
                truncated = true;
                return false;
            }
            names.push(name);
            if names.len().is_multiple_of(1024) {
                stopped = self.alive();
            }
            stopped.is_ok()
        })
        .map_err(denied)?;
        stopped?;
        Ok((names, truncated))
    }

    /// Match a name, or the whole path when the query has a slash. Inside a
    /// repository ignored files are left out, as Git itself reports them.
    pub(crate) fn find(&self, root: &Root, query: &str) -> Outcome<Found> {
        let query = query.to_lowercase();
        let matches = |path: &Path| {
            let text = if query.contains('/') {
                Some(path.as_os_str())
            } else {
                path.file_name()
            };
            text.is_some_and(|t| t.to_string_lossy().to_lowercase().contains(&query))
        };
        let mut paths = BTreeSet::new();
        let mut truncated = false;
        if in_repository(&root.path) {
            let mut rest = Vec::new();
            let mut command = git(&root.path);
            command.args([
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ]);
            let done = self.run(&mut command, &mut |bytes| {
                rest.extend_from_slice(bytes);
                let whole = rest.iter().rposition(|&b| b == 0).map_or(0, |i| i + 1);
                for field in rest[..whole].split(|&b| b == 0).filter(|f| !f.is_empty()) {
                    let path = Path::new(OsStr::from_bytes(field));
                    // The index also names files deleted from the worktree.
                    if !matches(path) || root.path.join(path).symlink_metadata().is_err() {
                        continue;
                    }
                    if paths.len() >= MAX_FOUND {
                        truncated = true;
                        return false;
                    }
                    // Collecting drops the final slash of a nested repository.
                    paths.insert(path.components().collect::<PathBuf>());
                }
                rest.drain(..whole);
                true
            })?;
            if !done {
                return Err("git_failed");
            }
        } else {
            let _slot = self.slot()?;
            let mut pending = vec![PathBuf::new()];
            let mut visited = 0;
            while let Some(path) = pending.pop() {
                self.alive()?;
                // Skip what we may not read, as Git does.
                let Ok(dir) = open_beneath(&root.dir, &path, true) else {
                    continue;
                };
                let (names, cut) = self.names(&dir, MAX_VISITED - visited)?;
                visited += names.len();
                truncated |= cut;
                for name in names {
                    let child = path.join(&name);
                    let Ok((mode, _)) = entry_at(&dir, &name) else {
                        continue;
                    };
                    if kind(mode) == FileKind::Directory {
                        if child.as_os_str().len() < MAX_PATH {
                            pending.push(child);
                        }
                    } else if matches(&child) {
                        if paths.len() >= MAX_FOUND {
                            truncated = true;
                            break;
                        }
                        paths.insert(child);
                    }
                }
                if truncated {
                    break;
                }
            }
        }
        Ok(Found {
            paths: paths.into_iter().collect(),
            truncated,
        })
    }
}

fn kind(mode: u32) -> FileKind {
    match mode & 0o170000 {
        0o100000 => FileKind::File,
        0o040000 => FileKind::Directory,
        0o120000 => FileKind::Symlink,
        _ => FileKind::Other,
    }
}

fn unwritable(error: io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => "storage_full",
        _ => "unwritable_file",
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl Service {
    /// Replace a file that still has `version`, and return the new one.
    pub(crate) fn save(
        &self,
        root: &Root,
        path: &Path,
        version: &str,
        bytes: &[u8],
    ) -> Outcome<String> {
        let _saving = lock(&self.saving);
        let target = Target::open(&root.dir, path).map_err(unwritable)?;
        let now = target.read(MAX_FILE_BYTES as u64 + 1).map_err(unwritable)?;
        let new = digest(bytes);
        let current = digest(&now);
        // The same save again, after an answer that was lost.
        if current == new {
            return Ok(new);
        }
        if current != version || !target.replace(bytes).map_err(unwritable)? {
            return Err("conflict");
        }
        Ok(new)
    }
}

impl Root {
    pub(crate) fn read(&self, path: &Path) -> Outcome<Content> {
        let file = open_beneath(&self.dir, path, false).map_err(denied)?;
        let size = file.metadata().map_err(denied)?.len();
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(denied)?;
        let truncated = bytes.len() > MAX_FILE_BYTES;
        bytes.truncate(MAX_FILE_BYTES);
        Ok(Content {
            // The version names the bytes we send, even if the file moves on.
            version: (!truncated).then(|| digest(&bytes)),
            size: if truncated { size } else { bytes.len() as u64 },
            binary: bytes.contains(&0),
            truncated,
            bytes,
        })
    }
}
