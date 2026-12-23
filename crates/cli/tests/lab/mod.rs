//! A repository with its own daemon and one workspace, `w1`.
#![allow(dead_code)]
use poimen_sdk::{ControlClient, ControlError, control::*, git};
use std::{
    fs,
    os::unix::ffi::OsStrExt,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

pub fn soon(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}
pub fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = soon(8000);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}
pub fn raw(path: &Path) -> git::GitPath {
    git::GitPath::new(path.as_os_str().as_bytes())
}
pub fn code<T: std::fmt::Debug>(result: Result<T, ControlError>) -> String {
    match result.unwrap_err() {
        ControlError::Rejected { code, .. } => code,
        other => other.to_string(),
    }
}

pub struct Lab {
    pub root: PathBuf,
    pub repo: PathBuf,
    pub child: Child,
}
impl Lab {
    pub fn command(root: &Path) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("XDG_STATE_HOME", root.join("state"))
            .current_dir(root.join("repo"))
            .arg("--runtime-dir")
            .arg(root.join("run"));
        cmd
    }
    pub fn daemon(root: &Path) -> Child {
        Self::command(root)
            .arg("daemon")
            // A commit must not inherit the identity of whoever started us.
            .env("GIT_AUTHOR_NAME", "Daemon Owner")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }
    pub fn start() -> Self {
        let root = std::env::temp_dir().join(format!("git-v2-{}", Uuid::now_v7()));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let root = root.canonicalize().unwrap();
        let repo = root.join("repo");
        let child = Self::daemon(&root);
        let lab = Self { root, repo, child };
        lab.git(&["init", "-q", "-b", "main"]);
        lab.git(&["config", "user.email", "test@example.com"]);
        lab.git(&["config", "user.name", "Test"]);
        fs::write(lab.repo.join("tracked"), "one\n").unwrap();
        lab.git(&["add", "tracked"]);
        lab.git(&["commit", "-qm", "first"]);
        until("daemon did not start", || {
            ControlClient::connect_until(&lab.socket(), soon(500)).is_ok()
        });
        lab.cli(&["workspace", "new"]);
        lab
    }
    pub fn cli(&self, args: &[&str]) {
        let out = Self::command(&self.root).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    pub fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(&self.repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    pub fn socket(&self) -> PathBuf {
        self.root.join("run/daemon.sock")
    }
    pub fn ask(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.repo)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }
    pub fn hook(&self, name: &str, body: &str) {
        let path = self.repo.join(".git/hooks").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    pub fn client(&self) -> ControlClient {
        ControlClient::connect_until(&self.socket(), soon(5000)).unwrap()
    }
    pub fn open(&self, client: &mut ControlClient) -> Vec<git::GitWorktree> {
        git::open(client, "w1", Some(raw(&self.repo)), soon(5000)).unwrap()
    }
}
impl Drop for Lab {
    fn drop(&mut self) {
        for session in ["s1", "s2"] {
            let _ = Self::command(&self.root).args(["stop", session]).output();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}
