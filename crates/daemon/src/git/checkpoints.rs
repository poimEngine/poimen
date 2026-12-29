//! Checkpoints of a turn (P64, ADR-0022): commits without a branch under
//! `refs/poimen/checkpoints/`, made from a copy of the index. The branch, the
//! index, `HEAD`, the files and the hooks of the user do not change.
pub(crate) mod restore;
use super::git;
use poimen_local::command::run_piped;
use std::fs;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Bigger files are left out and named in the checkpoint.
pub(crate) const MAX_FILE: u64 = 50 << 20;
/// What one Git step may take.
const STEP: Duration = Duration::from_secs(120);
/// The most of a diff that a reply carries.
pub(crate) const MAX_DIFF: usize = 40 * 1024;
/// The most of the summary of a diff.
const MAX_STAT: usize = 8 * 1024;

pub(crate) const ROOT: &str = "refs/poimen/checkpoints";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Capture {
    /// The folder is not in a Git repository: there is nothing to capture.
    NotGit,
    /// The objects of the repository already take more than the limit.
    Full { used: u64 },
    Saved {
        commit: String,
        /// Files over `MAX_FILE`, left out.
        skipped: Vec<String>,
    },
}

fn run(command: &mut Command) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let end = run_piped(
        command,
        false,
        Instant::now() + STEP,
        &mut || false,
        &mut |b| {
            out.extend_from_slice(b);
            true
        },
    )
    .map_err(|e| format!("cannot run Git: {e}"))?;
    if !end.success {
        return Err(format!("Git failed (exit {:?})", end.code));
    }
    Ok(out)
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim_end().to_string()
}

/// The top of the worktree and its Git directory, or `None` outside Git.
pub(crate) fn repository(cwd: &Path) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let mut probe = git(cwd);
    probe.args([
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-dir",
    ]);
    match run(&mut probe) {
        Ok(out) => {
            let out = text(out);
            let mut lines = out.lines();
            match (lines.next(), lines.next()) {
                (Some(top), Some(dir)) => Ok(Some((top.into(), dir.into()))),
                _ => Err("Git did not name the repository".into()),
            }
        }
        // A folder that Git does not see as a checkout has nothing to capture.
        Err(_) if !cwd.ancestors().any(|d| d.join(".git").exists()) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Loose and packed objects of the repository, in bytes.
fn objects(top: &Path) -> Result<u64, String> {
    let out = text(run(git(top).args(["count-objects", "-v"]))?);
    let kib: u64 = out
        .lines()
        .filter_map(|l| l.split_once(": "))
        .filter(|(k, _)| matches!(*k, "size" | "size-pack" | "size-garbage"))
        .filter_map(|(_, v)| v.parse::<u64>().ok())
        .sum();
    Ok(kib * 1024)
}

/// Capture the worktree of `cwd` as `refname`.
pub(crate) fn capture(
    cwd: &Path,
    refname: &str,
    message: &str,
    max_objects: u64,
) -> Result<Capture, String> {
    let Some((top, dir)) = repository(cwd)? else {
        return Ok(Capture::NotGit);
    };
    let used = objects(&top)?;
    if used > max_objects {
        return Ok(Capture::Full { used });
    }
    let (tree, skipped) = snapshot(&top, &dir)?;
    let commit = save_tree(&top, &tree, refname, message)?;
    Ok(Capture::Saved { commit, skipped })
}

fn snapshot(top: &Path, dir: &Path) -> Result<(String, Vec<String>), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let index = dir.join(format!(
        "poimen-checkpoint-{}-{n}.index",
        std::process::id()
    ));
    let result = snapshot_with(top, dir, &index);
    let _ = fs::remove_file(&index);
    result
}

fn copy_index(source: &Path, index: &Path) -> std::io::Result<()> {
    let mut original = match fs::File::open(source) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    // Git rechecks same-size files whose timestamp matches the index. A fresh
    // mtime on the copy could make Git trust stale staged bytes instead.
    // Read metadata and bytes from one handle in case Git replaces the index.
    let modified = original.metadata()?.modified()?;
    let mut copy = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(index)?;
    std::io::copy(&mut original, &mut copy)?;
    copy.set_modified(modified)
}

fn snapshot_with(top: &Path, dir: &Path, index: &Path) -> Result<(String, Vec<String>), String> {
    copy_index(&dir.join("index"), index).map_err(|e| format!("cannot copy the index: {e}"))?;
    let with = |args: &[&str]| {
        let mut command = git(top);
        command.env("GIT_INDEX_FILE", index).args(args);
        command
    };
    // What would be added and is too big.
    let listed = run(&mut with(&[
        "ls-files",
        "-z",
        "-m",
        "-o",
        "--exclude-standard",
    ]))?;
    let mut skipped: Vec<String> = listed
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .filter(|p| {
            fs::symlink_metadata(top.join(p)).is_ok_and(|m| m.is_file() && m.size() > MAX_FILE)
        })
        .collect();
    skipped.sort();
    skipped.dedup();
    run(&mut with(&["add", "-A"]))?;
    if !skipped.is_empty() {
        let mut rm = with(&["rm", "--cached", "-q", "--ignore-unmatch", "--"]);
        rm.args(&skipped);
        run(&mut rm)?;
    }
    let tree = text(run(&mut with(&["write-tree"]))?);
    Ok((tree, skipped))
}

fn save_tree(top: &Path, tree: &str, refname: &str, message: &str) -> Result<String, String> {
    let head = run(git(top).args(["rev-parse", "--verify", "-q", "HEAD^{commit}"]))
        .ok()
        .map(text);
    let mut commit = git(top);
    commit
        .args(["commit-tree", "--no-gpg-sign", tree, "-m", message])
        .env("GIT_AUTHOR_NAME", "Poimen")
        .env("GIT_AUTHOR_EMAIL", "checkpoints@poimen.invalid")
        .env("GIT_COMMITTER_NAME", "Poimen")
        .env("GIT_COMMITTER_EMAIL", "checkpoints@poimen.invalid");
    if let Some(head) = &head {
        commit.args(["-p", head]);
    }
    let commit = text(run(&mut commit)?);
    run(git(top).args(["update-ref", refname, &commit]))?;
    Ok(commit)
}

/// What changed between two checkpoints: the summary and the start of the patch.
pub(crate) fn diff(cwd: &Path, from: &str, to: &str) -> Result<(String, String, bool), String> {
    let mut stat = text(run(git(cwd).args([
        "diff",
        "--no-ext-diff",
        "--no-color",
        "--stat",
        from,
        to,
    ]))?);
    if stat.len() > MAX_STAT {
        stat.truncate(stat.floor_char_boundary(MAX_STAT));
    }
    let patch = run(git(cwd).args([
        "diff",
        "--no-ext-diff",
        "--no-color",
        "--no-textconv",
        from,
        to,
    ]))?;
    let cut = patch.len() > MAX_DIFF;
    let patch = String::from_utf8_lossy(&patch[..patch.len().min(MAX_DIFF)]);
    let patch = patch.trim_end_matches('\u{FFFD}').to_string();
    Ok((stat, patch, cut))
}

/// Remove checkpoints. Their objects go with the next `git gc` of the user.
pub(crate) fn delete(cwd: &Path, refs: &[String]) -> Result<(), String> {
    for name in refs {
        if !name.starts_with(ROOT) {
            return Err("not a checkpoint".into());
        }
        // Missing already is fine: the goal is that it is gone.
        let _ = run(git(cwd).args(["update-ref", "-d", name]));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    #[test]
    fn snapshot_rechecks_same_size_edits_at_the_index_timestamp() {
        let repo = std::env::temp_dir().join(format!("checkpoint-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&repo).unwrap();
        sh(&repo, &["init", "-q"]);
        // Model a filesystem where Git can only distinguish whole seconds.
        sh(&repo, &["config", "core.checkStat", "minimal"]);
        sh(&repo, &["config", "core.trustctime", "false"]);
        let file = repo.join("a");
        let dir = repo.join(".git");
        let index = dir.join("index");
        let tick = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let stamp = |path: &Path| fs::File::open(path).unwrap().set_modified(tick).unwrap();
        fs::write(&file, "staged\n").unwrap();
        stamp(&file);
        sh(&repo, &["add", "a"]);
        stamp(&index);
        let staged = fs::read(&index).unwrap();

        fs::write(&file, "before\n").unwrap();
        stamp(&file);
        let (tree, _) = snapshot(&repo, &dir).unwrap();
        assert_eq!(sh(&repo, &["show", &format!("{tree}:a")]), "before");
        assert_eq!(fs::read(&index).unwrap(), staged);
        assert_eq!(fs::metadata(&index).unwrap().modified().unwrap(), tick);
        fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn a_capture_keeps_everything_of_the_user_and_leaves_out_the_ignored() {
        let base = std::env::temp_dir().join(format!("p64-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        sh(&repo, &["init", "-q", "-b", "main"]);
        sh(&repo, &["config", "user.email", "t@t"]);
        sh(&repo, &["config", "user.name", "t"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
        sh(&repo, &["add", "."]);
        sh(&repo, &["commit", "-qm", "init"]);
        fs::write(repo.join("a.txt"), "a\nstaged\n").unwrap();
        sh(&repo, &["add", "a.txt"]);
        fs::write(repo.join("a.txt"), "a\nstaged\nunstaged\n").unwrap();
        fs::write(repo.join("new.txt"), "new\n").unwrap();
        fs::write(repo.join("x.log"), "ignored\n").unwrap();
        let big = fs::File::create(repo.join("big.bin")).unwrap();
        big.set_len(MAX_FILE + 1).unwrap();
        let before = (
            sh(&repo, &["status", "--porcelain"]),
            sh(&repo, &["write-tree"]),
            sh(&repo, &["rev-parse", "HEAD"]),
            fs::read(repo.join(".git/index")).unwrap(),
        );
        let name = format!("{ROOT}/t/1-start");
        let Capture::Saved { commit, skipped } =
            capture(&repo, &name, "turn 1 start", u64::MAX).unwrap()
        else {
            panic!()
        };
        assert_eq!(skipped, ["big.bin"]);
        let after = (
            sh(&repo, &["status", "--porcelain"]),
            sh(&repo, &["write-tree"]),
            sh(&repo, &["rev-parse", "HEAD"]),
            fs::read(repo.join(".git/index")).unwrap(),
        );
        assert_eq!(before, after, "the user's state changed");
        let files = sh(&repo, &["ls-tree", "--name-only", &commit]);
        assert_eq!(files, ".gitignore\na.txt\nnew.txt");
        assert_eq!(
            sh(&repo, &["show", &format!("{commit}:a.txt")]),
            "a\nstaged\nunstaged"
        );
        assert_eq!(sh(&repo, &["rev-parse", &name]), commit);
        // Nothing of Poimen is left in the Git directory, and no branch was made.
        assert!(
            !fs::read_dir(repo.join(".git"))
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("poimen-"))
        );
        assert_eq!(sh(&repo, &["branch", "--format=%(refname:short)"]), "main");

        // A change during the turn shows between the two checkpoints.
        fs::write(repo.join("new.txt"), "new\nmore\n").unwrap();
        let end = format!("{ROOT}/t/1-end");
        capture(&repo, &end, "turn 1 end", u64::MAX).unwrap();
        let (stat, patch, cut) = diff(&repo, &name, &end).unwrap();
        assert!(
            stat.contains("new.txt") && patch.contains("+more") && !cut,
            "{stat}\n{patch}"
        );

        assert!(matches!(
            capture(&repo, &end, "x", 0).unwrap(),
            Capture::Full { .. }
        ));
        let outside = base.join("plain");
        fs::create_dir_all(&outside).unwrap();
        // Without a `.git` above, there is nothing to capture. With one (something
        // else on this machine can make `/tmp/.git`), the probe failed in what
        // looks like a checkout, and that is an error, never a silent `none`.
        let above = || outside.ancestors().any(|d| d.join(".git").exists());
        let checked = (0..50).any(|_| {
            let before = above();
            let found = capture(&outside, &end, "x", u64::MAX);
            if before != above() {
                return false;
            }
            match before {
                false => assert_eq!(found, Ok(Capture::NotGit)),
                true => assert!(found.is_err(), "{found:?}"),
            }
            true
        });
        assert!(checked);
        delete(&repo, &[name.clone(), end]).unwrap();
        assert!(sh(&repo, &["for-each-ref", ROOT]).is_empty());
        assert!(delete(&repo, &["refs/heads/main".into()]).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    /// `POIMEN_CHECKPOINT_REPO=/path cargo test -p poimen-daemon measure -- --nocapture`
    /// measures a repository. Without it there is nothing to measure: the
    /// baseline refuses ignored tests, so this one passes instead.
    #[test]
    fn measure_a_large_repository() {
        let Some(repo) = std::env::var_os("POIMEN_CHECKPOINT_REPO").map(PathBuf::from) else {
            return;
        };
        let before = objects(&repo).unwrap();
        for edge in ["start", "end"] {
            let name = format!("{ROOT}/measure/{edge}");
            let started = Instant::now();
            let result = capture(&repo, &name, "measure", u64::MAX).unwrap();
            let took = started.elapsed();
            let grew = objects(&repo).unwrap().saturating_sub(before);
            eprintln!("{edge}: {took:?}, objects +{} KiB, {result:?}", grew >> 10);
            if edge == "start" {
                // What an agent might do in a turn.
                for n in 0..100 {
                    let path = repo.join(format!("d{}/f{n}.txt", n % 100));
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                    fs::write(&path, format!("changed {n} {:?}\n", now.unwrap())).unwrap();
                }
            }
        }
        let started = Instant::now();
        let (stat, _, cut) = diff(
            &repo,
            &format!("{ROOT}/measure/start"),
            &format!("{ROOT}/measure/end"),
        )
        .unwrap();
        eprintln!(
            "diff: {:?}, {} lines of stat, cut {cut}",
            started.elapsed(),
            stat.lines().count()
        );
        delete(
            &repo,
            &[
                format!("{ROOT}/measure/start"),
                format!("{ROOT}/measure/end"),
            ],
        )
        .unwrap();
    }
}
