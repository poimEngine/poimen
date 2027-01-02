//! Git reads for local clients. A caller opens a directory once and then names
//! worktrees by an ID bound to that caller, so later requests carry no root.
//! IDs live in memory: after a restart the client opens the directory again.
use poimen_local::command::{run_fed, run_piped};
use poimen_protocol::v2::git::{GitCommitState, GitEntry, GitPath, GitSection, GitWorktree};
use poimen_protocol::v2::pulls::PullPublication;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(crate) mod checkpoints;
mod files;
mod jobs;
mod pulls;
mod writes;
pub(crate) use files::{Content, Found, Listing};
pub(crate) use pulls::{
    Asked, Branch, Publish, Suggestion, apply_issue_mutation_via_gh, fetch_issue_via_gh,
    fetch_pr_feedback_via_gh, link, text,
};
pub(crate) use writes::{Changed, Commit};

const BINARY_BYTES: usize = 4096;
const STATUS_BYTES: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_PATH: usize = 4096;
const MAX_WORKTREES: usize = 1024;
const MAX_RUNNING: usize = 4;

type Outcome<T> = Result<T, &'static str>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, PartialEq, Eq)]
struct Known {
    principal: String,
    workspace: String,
    path: PathBuf,
    /// A directory recreated at the same path is a different worktree.
    device: u64,
    inode: u64,
}

#[derive(Default)]
struct Load {
    running: usize,
    /// Worktrees with a change in progress, by device and inode.
    writing: BTreeSet<(u64, u64)>,
}

#[derive(Default)]
pub(crate) struct Service {
    known: Mutex<BTreeMap<Uuid, Known>>,
    load: Mutex<Load>,
    freed: Condvar,
    pub(crate) commits: jobs::Jobs<GitCommitState>,
    pub(crate) publications: jobs::Jobs<PullPublication>,
    // ponytail: one save at a time in the whole daemon. Lock by directory if
    // slow disks make clients wait for each other.
    saving: Mutex<()>,
}

/// Git stops when the client waiting for it leaves, or when the flag is set.
pub(crate) enum Stop<'a> {
    Client(&'a UnixStream),
    Flag(&'a AtomicBool),
}

pub(crate) struct Call<'a> {
    pub service: &'a Service,
    pub stop: Stop<'a>,
    pub until: Instant,
}

pub(crate) struct Status {
    pub branch: String,
    pub detached: bool,
    pub version: String,
    pub truncated: bool,
    pub entries: Vec<GitEntry>,
}

#[derive(Default)]
pub(crate) struct Diff {
    pub binary: bool,
    pub truncated: bool,
    pub bytes: Vec<u8>,
}

struct Slot<'a>(&'a Service);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        lock(&self.0.load).running -= 1;
        self.0.freed.notify_all();
    }
}

impl Service {
    pub(crate) fn locate(&self, principal: &str, workspace: &str, id: Uuid) -> Outcome<PathBuf> {
        let known = lock(&self.known).get(&id).cloned().ok_or("not_found")?;
        if known.principal != principal || known.workspace != workspace {
            return Err("not_found");
        }
        match identity(&known.path) {
            Some(now) if now == (known.device, known.inode) => Ok(known.path),
            _ => Err("not_found"),
        }
    }

    fn register(&self, item: Known) -> Uuid {
        let mut known = lock(&self.known);
        if let Some((id, _)) = known.iter().find(|(_, k)| **k == item) {
            return *id;
        }
        // UUIDv7 keys sort by age. The evicted client opens its directory again.
        while known.len() >= MAX_WORKTREES {
            known.pop_first();
        }
        let id = Uuid::now_v7();
        known.insert(id, item);
        id
    }
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    path.symlink_metadata()
        .ok()
        .filter(|m| m.is_dir())
        .map(|m| (m.dev(), m.ino()))
}

/// Accept only a safe Git revision token that cannot be parsed as an option or range.
pub(crate) fn validate_base_rev(rev: &str) -> Outcome<&str> {
    if rev.is_empty()
        || rev.len() > 128
        || rev.starts_with('-')
        || rev.contains("..")
        || rev.contains("@{")
        || rev.contains("//")
        || !rev.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'~' | b'^')
        })
    {
        return Err("invalid_request");
    }
    Ok(rev)
}

/// Accept only a plain relative path that cannot reach Git's own directory.
pub(crate) fn relative(path: &GitPath) -> Outcome<PathBuf> {
    let bytes = path.bytes().ok_or("invalid_request")?;
    if bytes.is_empty() || bytes.len() > MAX_PATH || bytes.contains(&0) {
        return Err("invalid_request");
    }
    let path = PathBuf::from(OsStr::from_bytes(&bytes));
    let plain = path.components().all(|c| match c {
        Component::Normal(name) => !name.eq_ignore_ascii_case(".git"),
        _ => false,
    });
    if plain {
        Ok(path)
    } else {
        Err("invalid_request")
    }
}

pub(crate) fn git(worktree: &Path) -> Command {
    let mut command = plain(worktree);
    command
        // Reading must not run the program a repository names as its monitor.
        .args(["--literal-pathspecs", "-c", "core.fsmonitor=false"])
        .env("LC_ALL", "C")
        // `status` would otherwise rewrite the index to refresh its cache.
        .env("GIT_OPTIONAL_LOCKS", "0");
    command
}

fn plain(worktree: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(worktree);
    // The daemon may have been started from a hook of some other repository.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    command
}

fn printable(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

impl Call<'_> {
    fn gone(&self) -> bool {
        match self.stop {
            Stop::Client(conn) => poimen_local::disconnected(conn).unwrap_or(true),
            Stop::Flag(flag) => flag.load(Ordering::SeqCst),
        }
    }

    fn slot(&self) -> Outcome<Slot<'_>> {
        let mut load = self.wait(|load| load.running < MAX_RUNNING)?;
        load.running += 1;
        Ok(Slot(self.service))
    }

    fn wait(&self, mut ready: impl FnMut(&mut Load) -> bool) -> Outcome<MutexGuard<'_, Load>> {
        let mut load = lock(&self.service.load);
        while !ready(&mut load) {
            if self.gone() {
                return Err("cancelled");
            }
            let left = self.until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("deadline_expired");
            }
            (load, _) = self
                .service
                .freed
                .wait_timeout(load, left.min(Duration::from_millis(100)))
                .unwrap_or_else(|e| e.into_inner());
        }
        Ok(load)
    }

    /// `Ok(false)` when Git ran and reported a failure.
    fn run(&self, command: &mut Command, sink: &mut dyn FnMut(&[u8]) -> bool) -> Outcome<bool> {
        self.run_with(command, None, false, sink)
    }

    fn run_with(
        &self,
        command: &mut Command,
        input: Option<Vec<u8>>,
        errors: bool,
        sink: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Outcome<bool> {
        let _slot = self.slot()?;
        let mut gone = || self.gone();
        run_fed(command, input, errors, self.until, &mut gone, sink)
            .map(|f| f.success || f.stopped)
            .map_err(|e| match e.kind() {
                io::ErrorKind::TimedOut => "deadline_expired",
                io::ErrorKind::ConnectionAborted => "cancelled",
                io::ErrorKind::NotFound => "git_unavailable",
                _ => "git_failed",
            })
    }

    /// Bound the pipe itself: a diff can be one line of many megabytes.
    fn output(&self, command: &mut Command, limit: usize) -> Outcome<Option<(Vec<u8>, bool)>> {
        let mut bytes = Vec::new();
        let ok = self.run(command, &mut |chunk| {
            let room = (limit + 1).saturating_sub(bytes.len());
            bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
            bytes.len() <= limit
        })?;
        let truncated = bytes.len() > limit;
        bytes.truncate(limit);
        Ok(ok.then_some((bytes, truncated)))
    }

    /// Every worktree of the repository around `root`, or only the one that
    /// contains it when `own` is set. Outside a repository the list is empty.
    pub(crate) fn open(
        &self,
        principal: &str,
        workspace: &str,
        root: &Path,
        own: bool,
    ) -> Outcome<Vec<GitWorktree>> {
        if !root.is_absolute() || !root.is_dir() {
            return Err("invalid_request");
        }
        let top = self
            .output(
                git(root).args(["rev-parse", "--show-toplevel"]),
                STATUS_BYTES,
            )?
            .and_then(|(out, _)| {
                let path = out.strip_suffix(b"\n")?;
                (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path)))
            });
        // Older Git lacks `worktree list -z`. Fall back to the one we are in.
        let listed = self
            .output(
                git(root).args(["worktree", "list", "--porcelain", "-z"]),
                STATUS_BYTES,
            )?
            .map(|(out, _)| out)
            .unwrap_or_default();
        let mut paths: Vec<(PathBuf, bool)> = Vec::new();
        for field in listed
            .split_inclusive(|&b| b == 0)
            .filter_map(|f| f.strip_suffix(&[0]))
        {
            if let Some(path) = field.strip_prefix(b"worktree ") {
                paths.push((PathBuf::from(OsStr::from_bytes(path)), false));
            } else if field == b"bare"
                && let Some(last) = paths.last_mut()
            {
                last.1 = true;
            }
        }
        if paths.is_empty() {
            paths.extend(top.clone().map(|p| (p, false)));
        }
        let repository = paths
            .first()
            .and_then(|(p, _)| p.file_name())
            .map(|name| printable(&name.to_string_lossy()))
            .unwrap_or_else(|| "repo".into());
        Ok(paths
            .into_iter()
            .filter(|(path, bare)| !bare && (!own || Some(path) == top.as_ref()))
            .filter_map(|(path, _)| {
                let (device, inode) = identity(&path)?;
                Some(GitWorktree {
                    path: GitPath::new(path.as_os_str().as_bytes()),
                    repository: repository.clone(),
                    worktree: self.service.register(Known {
                        principal: principal.into(),
                        workspace: workspace.into(),
                        path,
                        device,
                        inode,
                    }),
                })
            })
            .collect())
    }

    /// Hash what a commit would record. The index file itself also changes
    /// when Git only refreshes timestamps, so its bytes are not a version.
    fn version(&self, worktree: &Path) -> Outcome<String> {
        let mut hash = Sha256::new();
        for args in [
            &["symbolic-ref", "-q", "HEAD"][..],
            &["rev-parse", "-q", "--verify", "HEAD"][..],
        ] {
            // Both fail legitimately: detached HEAD and a branch without commits.
            let out = self.output(git(worktree).args(args), STATUS_BYTES)?;
            hash.update(out.map(|(bytes, _)| bytes).unwrap_or_default());
            hash.update([0]);
        }
        let listed = self.run(
            git(worktree).args(["ls-files", "--stage", "-z"]),
            &mut |b| {
                hash.update(b);
                true
            },
        )?;
        if !listed {
            return Err("git_failed");
        }
        Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
    }

    fn resolve_base_commit(&self, worktree: &Path, rev: &str) -> Outcome<String> {
        let rev = validate_base_rev(rev)?;
        let spec = format!("{rev}^{{commit}}");
        let (out, truncated) = self
            .output(
                git(worktree).args(["rev-parse", "--verify", "--end-of-options", &spec]),
                128,
            )?
            .ok_or("invalid_request")?;
        if truncated {
            return Err("invalid_request");
        }
        let oid = String::from_utf8_lossy(&out).trim().to_string();
        if oid.len() < 4 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid_request");
        }
        Ok(oid)
    }

    fn branch_head(&self, worktree: &Path) -> Outcome<(String, bool)> {
        if let Some((out, _)) = self.output(
            git(worktree).args(["symbolic-ref", "--short", "-q", "HEAD"]),
            1024,
        )? {
            let name = String::from_utf8_lossy(&out).trim().to_string();
            if !name.is_empty() {
                return Ok((printable(&name), false));
            }
        }
        Ok(("HEAD (detached)".into(), true))
    }

    pub(crate) fn status_since(&self, worktree: &Path, base_rev: Option<&str>) -> Outcome<Status> {
        let Some(rev) = base_rev else {
            return self.status(worktree);
        };
        let commit = self.resolve_base_commit(worktree, rev)?;
        let version = self.version(worktree)?;
        let (branch, detached) = self.branch_head(worktree)?;
        let (out, mut truncated) = self
            .output(
                git(worktree).args([
                    "diff",
                    "--name-status",
                    "-z",
                    "-M",
                    "--no-ext-diff",
                    &commit,
                    "--",
                ]),
                STATUS_BYTES,
            )?
            .ok_or("git_failed")?;
        let mut entries: Vec<(GitSection, Vec<u8>, GitEntry)> = Vec::new();
        let mut fields = out
            .split_inclusive(|&b| b == 0)
            .filter_map(|f| f.strip_suffix(&[0]));
        while let Some(code) = fields.next() {
            let Some(&first) = code.first() else {
                continue;
            };
            let letter = first as char;
            let (old_path, path) = if matches!(letter, 'R' | 'C') {
                let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
                    truncated = true;
                    break;
                };
                (Some(old), new)
            } else {
                let Some(path) = fields.next() else {
                    truncated = true;
                    break;
                };
                (None, path)
            };
            if path.is_empty() {
                continue;
            }
            if path.len() > MAX_PATH || old_path.is_some_and(|p| p.len() > MAX_PATH) {
                truncated = true;
                continue;
            }
            if entries.len() >= MAX_ENTRIES {
                truncated = true;
                break;
            }
            entries.push((
                GitSection::Unstaged,
                path.to_vec(),
                GitEntry {
                    path: GitPath::new(path),
                    renamed_from: old_path.filter(|_| letter == 'R').map(GitPath::new),
                    section: GitSection::Unstaged,
                    letter,
                    binary: false,
                },
            ));
        }

        // Include untracked non-ignored files created in the worktree too.
        if !truncated {
            let (others, others_cut) = self
                .output(
                    git(worktree).args(["ls-files", "--others", "--exclude-standard", "-z"]),
                    STATUS_BYTES,
                )?
                .ok_or("git_failed")?;
            truncated |= others_cut;
            for path in others
                .split_inclusive(|&b| b == 0)
                .filter_map(|f| f.strip_suffix(&[0]))
            {
                if path.is_empty() {
                    continue;
                }
                if path.len() > MAX_PATH {
                    truncated = true;
                    continue;
                }
                if entries.len() >= MAX_ENTRIES {
                    truncated = true;
                    break;
                }
                let binary = prefix(worktree, Path::new(OsStr::from_bytes(path)), BINARY_BYTES)
                    .is_ok_and(|(bytes, _)| bytes.contains(&0));
                entries.push((
                    GitSection::Untracked,
                    path.to_vec(),
                    GitEntry {
                        path: GitPath::new(path),
                        renamed_from: None,
                        section: GitSection::Untracked,
                        letter: 'U',
                        binary,
                    },
                ));
            }
        }
        entries.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        Ok(Status {
            branch,
            detached,
            version,
            truncated,
            entries: entries.into_iter().map(|(_, _, e)| e).collect(),
        })
    }

    pub(crate) fn status(&self, worktree: &Path) -> Outcome<Status> {
        // Read first: a change in between makes a later write conflict.
        let version = self.version(worktree)?;
        let (out, mut truncated) = self
            .output(
                git(worktree).args([
                    "status",
                    "--porcelain=v1",
                    "-b",
                    "-z",
                    "--untracked-files=all",
                ]),
                STATUS_BYTES,
            )?
            .ok_or("git_failed")?;
        let mut branch = "HEAD".to_string();
        let mut detached = false;
        let mut entries = Vec::new();
        // In -z mode Git emits the destination first and the source as a
        // separate field. Only accept complete NUL-terminated fields.
        let mut fields = out
            .split_inclusive(|&b| b == 0)
            .filter_map(|f| f.strip_suffix(&[0]));
        while let Some(record) = fields.next() {
            if let Some(header) = record.strip_prefix(b"## ") {
                let header = String::from_utf8_lossy(header);
                let name = header.split("...").next().unwrap_or(&header);
                detached = name.starts_with("HEAD (no branch)");
                branch = if detached {
                    "HEAD (detached)".into()
                } else {
                    printable(name.strip_prefix("No commits yet on ").unwrap_or(name))
                };
                continue;
            }
            let [x, y, b' ', path @ ..] = record else {
                continue;
            };
            let (x, y) = (*x as char, *y as char);
            let source = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
                let Some(name) = fields.next() else {
                    truncated = true;
                    break;
                };
                Some(name)
            } else {
                None
            };
            if path.is_empty() {
                continue;
            }
            if path.len() > MAX_PATH || source.is_some_and(|s| s.len() > MAX_PATH) {
                truncated = true;
                continue;
            }
            if entries.len() >= MAX_ENTRIES {
                truncated = true;
                break;
            }
            let mut add = |section, letter| {
                let entry = GitEntry {
                    path: GitPath::new(path),
                    renamed_from: source.filter(|_| letter == 'R').map(GitPath::new),
                    section,
                    letter,
                    binary: section == GitSection::Untracked
                        && prefix(worktree, Path::new(OsStr::from_bytes(path)), BINARY_BYTES)
                            .is_ok_and(|(bytes, _)| bytes.contains(&0)),
                };
                entries.push((section, path, entry));
            };
            match (x, y) {
                ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => add(GitSection::Conflicts, '!'),
                ('?', '?') => add(GitSection::Untracked, 'U'),
                _ => {
                    if x != ' ' {
                        add(GitSection::Staged, x);
                    }
                    if y != ' ' {
                        add(GitSection::Unstaged, y);
                    }
                }
            }
        }
        // A single status record may add both staged and unstaged rows.
        if entries.len() > MAX_ENTRIES {
            truncated = true;
            entries.truncate(MAX_ENTRIES);
        }
        entries.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        Ok(Status {
            branch,
            detached,
            version,
            truncated,
            entries: entries.into_iter().map(|(_, _, e)| e).collect(),
        })
    }

    pub(crate) fn diff(
        &self,
        worktree: &Path,
        path: &Path,
        renamed_from: Option<&Path>,
        section: GitSection,
        base_rev: Option<&str>,
        limit: usize,
    ) -> Outcome<Diff> {
        let binary = || Diff {
            binary: true,
            ..Default::default()
        };
        if section == GitSection::Untracked {
            // Never turn a diff into a way to read ignored files such as .env.
            let (listed, _) = self
                .output(
                    git(worktree)
                        .args(["ls-files", "--others", "--exclude-standard", "-z", "--"])
                        .arg(path),
                    STATUS_BYTES,
                )?
                .ok_or("git_failed")?;
            if listed.strip_suffix(&[0]) != Some(path.as_os_str().as_bytes()) {
                return Err("not_found");
            }
            // Re-open beneath the worktree even if it looked regular before.
            let (bytes, truncated) =
                prefix(worktree, path, limit).map_err(|_| "unreadable_file")?;
            return Ok(if bytes.contains(&0) {
                binary()
            } else {
                Diff {
                    binary: false,
                    truncated,
                    bytes,
                }
            });
        }
        let mut command = git(worktree);
        command.args([
            "-c",
            "core.bigFileThreshold=1m",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
        ]);
        if let Some(rev) = base_rev {
            let commit = self.resolve_base_commit(worktree, rev)?;
            command.arg(commit);
        } else if section == GitSection::Staged {
            command.arg("--cached");
        }
        command.arg("--").arg(path).args(renamed_from);
        let (bytes, truncated) = self.output(&mut command, limit)?.ok_or("git_failed")?;
        let no_text = bytes.contains(&0)
            || bytes
                .split(|&b| b == b'\n')
                .any(|l| l.starts_with(b"Binary files ") && l.ends_with(b" differ"));
        Ok(if no_text {
            binary()
        } else {
            Diff {
                binary: false,
                truncated,
                bytes,
            }
        })
    }
}

fn prefix(root: &Path, path: &Path, max: usize) -> io::Result<(Vec<u8>, bool)> {
    let file = poimen_local::open_regular_beneath(root, path)?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    let truncated = bytes.len() > max;
    bytes.truncate(max);
    Ok((bytes, truncated))
}

/// Fingerprint index and dirty paths locally. Only selected paths enter the
/// manifest. Inode/ctime catches another edit to an already dirty file.
impl Call<'_> {
    pub(crate) fn context_base(
        &self,
        root: &Path,
        selected: &[String],
    ) -> Outcome<poimen_protocol::v2::context::Manifest> {
        use poimen_protocol::v2::context::Manifest;
        let mut m = Manifest {
            commit: None,
            worktree: None,
            dirty: vec![],
            entries: vec![],
            deferred: vec![],
        };
        let Some((raw, false)) =
            self.output(git(root).args(["rev-parse", "--show-toplevel"]), MAX_PATH)?
        else {
            if !selected.is_empty() {
                return Err("git_failed");
            }
            return Ok(m);
        };
        let top = Path::new(OsStr::from_bytes(
            raw.strip_suffix(b"\n").ok_or("git_failed")?,
        ));
        m.commit = self
            .output(git(top).args(["rev-parse", "--verify", "HEAD"]), 128)?
            .map(|(b, _)| String::from_utf8_lossy(&b).trim().to_string());
        let status = self.status(top)?;
        if status.truncated {
            return Err("quota_exceeded");
        }
        let mut hash = Sha256::new();
        hash.update(status.version);
        for entry in status.entries {
            hash.update(serde_json::to_vec(&entry).map_err(|_| "git_failed")?);
            let path = top.join(relative(&entry.path)?);
            if let Ok(meta) = path.symlink_metadata() {
                for value in [
                    meta.ino(),
                    meta.len(),
                    meta.ctime() as u64,
                    meta.ctime_nsec() as u64,
                ] {
                    hash.update(value.to_be_bytes());
                }
            }
            for file in selected {
                if root.join(file) == path && !m.dirty.contains(file) {
                    m.dirty.push(file.clone());
                }
            }
        }
        m.worktree = Some(format!("{:x}", hash.finalize()));
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_relative_paths_are_accepted() {
        for bad in [
            &b""[..],
            b"/etc/passwd",
            b"../x",
            b"a/../../x",
            b"./a",
            b".git/config",
            b"sub/.GIT/config",
            b"a\0b",
        ] {
            assert!(relative(&GitPath::new(bad)).is_err(), "{bad:?}");
        }
        for good in [
            &b"--output=x"[..],
            b"a b/\xff\xfe",
            b":(glob)*",
            b".gitignore",
        ] {
            let path = relative(&GitPath::new(good)).unwrap();
            assert_eq!(path.as_os_str().as_bytes(), good);
        }
    }

    #[test]
    fn ids_belong_to_one_caller_and_one_directory() {
        let root = std::env::temp_dir().join(format!("git-id-{}", Uuid::now_v7()));
        let (path, moved) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&path).unwrap();
        let (device, inode) = identity(&path).unwrap();
        let known = Known {
            principal: "operator".into(),
            workspace: "w1".into(),
            path: path.clone(),
            device,
            inode,
        };
        let service = Service::default();
        let id = service.register(known.clone());
        assert_eq!(service.register(known), id);
        assert_eq!(service.locate("operator", "w1", id), Ok(path.clone()));
        assert_eq!(service.locate("pane", "w1", id), Err("not_found"));
        assert_eq!(service.locate("operator", "w2", id), Err("not_found"));
        // Keep the old inode alive so the new directory cannot reuse it.
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(service.locate("operator", "w1", id), Err("not_found"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn base_rev_rejects_flags_ranges_and_control_bytes() {
        for bad in [
            "",
            "-a",
            "--all",
            "HEAD..main",
            "HEAD@{1}",
            "a//b",
            "HEAD\n",
            "HEAD main",
            &"a".repeat(129),
        ] {
            assert!(validate_base_rev(bad).is_err(), "{bad:?}");
        }
        for good in [
            "HEAD",
            "main",
            "origin/main",
            "3f2c1a0",
            "HEAD~1",
            "v1.0-beta.1",
        ] {
            assert_eq!(validate_base_rev(good), Ok(good));
        }
    }
}
