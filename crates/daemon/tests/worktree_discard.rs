use poimen_daemon::adapters::{
    create_git_worktree_at, discard_unused_worktree, maybe_create_git_worktree,
};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn repo(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("poimen-wt-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a"), "a").unwrap();
    git(&repo, &["add", "a"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    repo
}

fn branches(repo: &Path) -> String {
    git(repo, &["branch", "--list", "poimen/*"])
}

#[test]
fn an_untouched_worktree_and_its_branch_are_removed() {
    let repo = repo("clean");
    let (path, branch) = maybe_create_git_worktree(&repo, "agent-1")
        .unwrap()
        .unwrap();
    assert!(path.exists());
    discard_unused_worktree(&path, &branch).unwrap();
    assert!(!path.exists());
    assert!(branches(&repo).trim().is_empty());
}

#[test]
fn a_worktree_with_changes_is_kept() {
    let repo = repo("dirty");
    let (path, branch) = maybe_create_git_worktree(&repo, "agent-1")
        .unwrap()
        .unwrap();
    std::fs::write(path.join("work.txt"), "unsaved").unwrap();
    let error = discard_unused_worktree(&path, &branch).unwrap_err();
    assert!(error.contains("kept worktree"), "{error}");
    assert!(path.join("work.txt").exists());
    assert!(branches(&repo).contains(&branch));
}

#[test]
fn a_branch_with_its_own_commits_is_kept() {
    let repo = repo("commits");
    let (path, branch) = maybe_create_git_worktree(&repo, "agent-1")
        .unwrap()
        .unwrap();
    std::fs::write(path.join("work.txt"), "done").unwrap();
    git(&path, &["add", "work.txt"]);
    git(&path, &["commit", "-q", "-m", "work"]);
    let error = discard_unused_worktree(&path, &branch).unwrap_err();
    assert!(error.contains("kept branch"), "{error}");
    assert!(branches(&repo).contains(&branch));
}

#[test]
fn worktree_at_revision_starts_from_that_commit() {
    let repo = repo("rev");
    let first = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "second"]);
    let (path, _) = create_git_worktree_at(&repo, "agent-1", first.trim()).unwrap();
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), first);
}

#[test]
fn existing_directory_gets_the_next_suffix() {
    let repo = repo("suffix");
    let taken = repo
        .parent()
        .unwrap()
        .join("_worktrees/poimen-fanout-aaaaaaaa-1");
    std::fs::create_dir_all(taken).unwrap();
    let (path, branch) = create_git_worktree_at(&repo, "fanout-aaaaaaaa-1", "HEAD").unwrap();
    assert!(path.ends_with("poimen-fanout-aaaaaaaa-1-1"), "{path:?}");
    assert_eq!(branch, "poimen/fanout-aaaaaaaa-1-1");
}

#[test]
fn outside_git_is_an_error() {
    let dir = std::env::temp_dir().join(format!("poimen-wt-plain-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    assert!(create_git_worktree_at(&dir, "agent-1", "HEAD").is_err());
}
