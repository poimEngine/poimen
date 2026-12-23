//! Git through the real daemon: who may ask, for which path, and what happens
//! when Git hangs, the caller leaves or two of them write at once.
use poimen_sdk::{ControlClient, ControlError, control::*, git};
use std::{
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

fn soon(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = soon(8000);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}
fn raw(path: &Path) -> git::GitPath {
    git::GitPath::new(path.as_os_str().as_bytes())
}
fn code<T: std::fmt::Debug>(result: Result<T, ControlError>) -> String {
    match result.unwrap_err() {
        ControlError::Rejected { code, .. } => code,
        other => other.to_string(),
    }
}

struct Lab {
    root: PathBuf,
    repo: PathBuf,
    child: Child,
}
impl Lab {
    fn command(root: &Path) -> Command {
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
    fn daemon(root: &Path) -> Child {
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
    fn start() -> Self {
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
    fn cli(&self, args: &[&str]) {
        let out = Self::command(&self.root).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(&self.repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    fn socket(&self) -> PathBuf {
        self.root.join("run/daemon.sock")
    }
    fn ask(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.repo)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }
    fn hook(&self, name: &str, body: &str) {
        let path = self.repo.join(".git/hooks").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fn client(&self) -> ControlClient {
        ControlClient::connect_until(&self.socket(), soon(5000)).unwrap()
    }
    fn open(&self, client: &mut ControlClient) -> Vec<git::GitWorktree> {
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

fn entry(path: &[u8], section: git::GitSection) -> git::GitEntry {
    git::GitEntry {
        path: git::GitPath::new(path),
        renamed_from: None,
        section,
        letter: 'M',
        binary: false,
    }
}

#[test]
fn paths_and_ids_outside_the_opened_worktree_are_refused() {
    let lab = Lab::start();
    let mut c = lab.client();
    let tree = lab.open(&mut c)[0].worktree;
    fs::write(lab.root.join("secret"), "outside").unwrap();
    symlink("../secret", lab.repo.join("link")).unwrap();
    fs::write(lab.repo.join(".gitignore"), ".env\n").unwrap();
    fs::write(lab.repo.join(".env"), "TOKEN=1").unwrap();
    let marker = lab.root.join("injected");
    let option = format!("--output={}", marker.display());
    use git::GitSection::*;
    let absolute = lab.repo.join("tracked");
    for (path, section, expected) in [
        (&b"../secret"[..], Untracked, "invalid_request"),
        (b"/etc/passwd", Untracked, "invalid_request"),
        (absolute.as_os_str().as_bytes(), Unstaged, "invalid_request"),
        (b".git/config", Untracked, "invalid_request"),
        (b"link", Untracked, "unreadable_file"),
        (b".env", Untracked, "not_found"),
        (b"tracked", Untracked, "not_found"),
    ] {
        let read = git::diff(&mut c, "w1", tree, &entry(path, section), 4096, soon(5000));
        assert_eq!(code(read), expected, "{}", String::from_utf8_lossy(path));
    }
    let injected = git::diff(
        &mut c,
        "w1",
        tree,
        &entry(option.as_bytes(), Unstaged),
        4096,
        soon(5000),
    )
    .unwrap();
    assert!(injected.bytes.is_empty() && !marker.exists());
    assert_eq!(
        code(git::status(&mut c, "w1", Uuid::now_v7(), soon(5000))),
        "not_found"
    );
    assert_eq!(
        code(git::open(
            &mut c,
            "w1",
            Some(git::GitPath::new(b"repo")),
            soon(5000)
        )),
        "invalid_request"
    );
    assert_eq!(
        code(git::open(&mut c, "w1", None, soon(5000))),
        "invalid_request"
    );
}

#[test]
fn large_diffs_and_long_lists_arrive_in_pages_and_stop_at_the_limit() {
    let lab = Lab::start();
    let mut c = lab.client();
    let tree = lab.open(&mut c)[0].worktree;
    let text: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
    fs::write(lab.repo.join("tracked"), &text).unwrap();
    let change = entry(b"tracked", git::GitSection::Unstaged);
    let all = git::diff(&mut c, "w1", tree, &change, 1 << 20, soon(5000)).unwrap();
    let expected = Command::new("git")
        .current_dir(&lab.repo)
        .args(["diff", "--no-color"])
        .output()
        .unwrap();
    assert!(!all.truncated && all.bytes == expected.stdout);
    let part = git::diff(&mut c, "w1", tree, &change, 50_000, soon(5000)).unwrap();
    assert!(part.truncated && part.bytes == expected.stdout[..50_000]);
    // A tracked binary is recognized without sending its bytes.
    fs::write(lab.repo.join("tracked"), [0u8; 4096]).unwrap();
    let binary = git::diff(&mut c, "w1", tree, &change, 4096, soon(5000)).unwrap();
    assert!(binary.binary && binary.bytes.is_empty());

    let long = "n".repeat(180);
    for i in 0..600 {
        fs::write(lab.repo.join(format!("{i:03}-{long}")), "").unwrap();
    }
    fs::write(lab.repo.join(OsStr::from_bytes(b"raw-\xff")), "").unwrap();
    let whole = git::status(&mut c, "w1", tree, soon(5000)).unwrap();
    assert_eq!(whole.entries.len(), 602);
    assert!(!whole.truncated && whole.next.is_none());
    assert!(
        whole
            .entries
            .iter()
            .any(|e| e.path.bytes().unwrap() == b"raw-\xff")
    );
    // A page belongs to the connection that asked for it.
    let status = |page| Operation::GitStatus {
        workspace: "w1".into(),
        worktree: tree,
        page,
    };
    let Reply::GitStatus { status: first } = c.call_until(status(None), soon(5000)).unwrap() else {
        panic!()
    };
    assert!(first.next.is_some());
    let mut other = lab.client();
    assert_eq!(
        code(other.call_until(status(first.next), soon(5000))),
        "cursor_expired"
    );
}

#[test]
fn the_version_follows_the_index_and_not_a_timestamp_refresh() {
    let lab = Lab::start();
    let mut c = lab.client();
    let tree = lab.open(&mut c)[0].worktree;
    let mut version = || git::status(&mut c, "w1", tree, soon(5000)).unwrap().version;
    let first = version();
    fs::write(lab.repo.join("tracked"), "one\n").unwrap();
    let index = fs::read(lab.repo.join(".git/index")).unwrap();
    assert_eq!(version(), first);
    // Reading must leave the repository exactly as it was.
    assert_eq!(fs::read(lab.repo.join(".git/index")).unwrap(), index);
    lab.git(&["update-index", "--refresh"]);
    assert_eq!(version(), first);
    fs::write(lab.repo.join("tracked"), "two\n").unwrap();
    assert_eq!(version(), first);
    lab.git(&["add", "tracked"]);
    let staged = version();
    assert_ne!(staged, first);
    lab.git(&["commit", "-qm", "second"]);
    assert_ne!(version(), staged);
}

#[test]
fn a_hung_git_ends_with_the_deadline_or_the_client() {
    // The test runs itself again as a client it can kill.
    if let Some(socket) = std::env::var_os("POIMEN_GIT_SOCKET") {
        let tree = std::env::var("POIMEN_GIT_TREE").unwrap().parse().unwrap();
        let mut c = ControlClient::connect_until(Path::new(&socket), soon(5000)).unwrap();
        let change = entry(b"tracked", git::GitSection::Unstaged);
        let _ = git::diff(&mut c, "w1", tree, &change, 4096, soon(30_000));
        return;
    }
    let lab = Lab::start();
    let mut c = lab.client();
    let tree = lab.open(&mut c)[0].worktree;
    // Git itself waits for this filter while it compares the file.
    let pid = lab.root.join("pid");
    let filter = format!("echo $$ > '{}'; exec sleep 60", pid.display());
    lab.git(&["config", "filter.slow.clean", &filter]);
    fs::write(lab.repo.join(".gitattributes"), "tracked filter=slow\n").unwrap();
    fs::write(lab.repo.join("tracked"), "two\n").unwrap();
    let change = entry(b"tracked", git::GitSection::Unstaged);
    let gone = |pid: &Path| {
        let id = fs::read_to_string(pid).unwrap();
        let stat = fs::read_to_string(format!("/proc/{}/stat", id.trim()));
        stat.map_or(true, |s| s.contains(") Z "))
    };

    let begin = Instant::now();
    let late = git::diff(&mut c, "w1", tree, &change, 4096, soon(700));
    assert!(matches!(late, Err(ControlError::DeadlineExpired)));
    assert!(begin.elapsed() < Duration::from_secs(5));
    until("filter survived the deadline", || gone(&pid));

    fs::remove_file(&pid).unwrap();
    // Six callers leave. Only four slots exist, so a leak would block below.
    let socket = lab.socket();
    let mut callers: Vec<_> = (0..6)
        .map(|_| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "a_hung_git_ends_with_the_deadline_or_the_client"])
                .env("POIMEN_GIT_SOCKET", &socket)
                .env("POIMEN_GIT_TREE", tree.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    until("no filter started", || {
        fs::read_to_string(&pid).is_ok_and(|s| s.ends_with('\n'))
    });
    for caller in &mut callers {
        caller.kill().unwrap();
        caller.wait().unwrap();
    }
    until("filter survived its client", || gone(&pid));
    lab.git(&["config", "--unset", "filter.slow.clean"]);
    let mut c = lab.client();
    let read = git::diff(&mut c, "w1", tree, &change, 4096, soon(5000)).unwrap();
    assert!(read.bytes.ends_with(b"+two\n"));
}

/// Runs inside a real pane. The kernel session decides who it is.
#[test]
fn an_agent_reads_its_own_worktree_and_a_plain_panel_reads_none() {
    if let Some(socket) = std::env::var_os("POIMEN_GIT_SOCKET") {
        let root = PathBuf::from(std::env::var_os("POIMEN_GIT_ROOT").unwrap());
        let foreign = std::env::var("POIMEN_GIT_TREE").unwrap().parse().unwrap();
        let mut c = ControlClient::connect_until(Path::new(&socket), soon(5000)).unwrap();
        let mut out = String::new();
        let mut note = |line: String| out.push_str(&format!("{line}\n"));
        note(code(git::open(
            &mut c,
            "w1",
            Some(raw(&root.join("other"))),
            soon(5000),
        )));
        note(code(git::status(&mut c, "w1", foreign, soon(5000))));
        note(code(git::open(&mut c, "w2", None, soon(5000))));
        note(
            [
                "git_stage",
                "git_unstage",
                "git_commit",
                "git_commit_status",
                "git_commit_cancel",
            ]
            .iter()
            .any(|m| c.supports(m))
            .to_string(),
        );
        match git::open(&mut c, "w1", None, soon(5000)) {
            Ok(own) => {
                let status = git::status(&mut c, "w1", own[0].worktree, soon(5000)).unwrap();
                note(format!("{} {}", own.len(), status.branch));
            }
            error => note(code(error)),
        }
        let name = std::env::var("POIMEN_GIT_OUT").unwrap();
        fs::write(root.join("temp"), out).unwrap();
        fs::rename(root.join("temp"), root.join(name)).unwrap();
        // Stay alive like a real agent until the test stops the session.
        thread::sleep(Duration::from_secs(20));
        return;
    }
    let lab = Lab::start();
    lab.cli(&["workspace", "new"]);
    let linked = lab.root.join("other");
    lab.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "other",
        linked.to_str().unwrap(),
    ]);
    let mut c = lab.client();
    let trees = lab.open(&mut c);
    assert_eq!(trees.len(), 2);
    let tree = trees[0].worktree.to_string();
    let script = |out: &str| {
        let path = lab.root.join(format!("run-{out}"));
        let body = format!(
            "#!/bin/sh\nexport POIMEN_GIT_SOCKET='{}' POIMEN_GIT_ROOT='{}' POIMEN_GIT_TREE={tree} POIMEN_GIT_OUT={out}\nexec '{}' --exact an_agent_reads_its_own_worktree_and_a_plain_panel_reads_none --nocapture\n",
            lab.socket().display(),
            lab.root.display(),
            std::env::current_exe().unwrap().display(),
        );
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path.to_str().unwrap().to_owned()
    };
    lab.cli(&["start", "--workspace", "w1", "--", &script("panel")]);
    let agent = script("agent");
    lab.cli(&[
        "spawn",
        "reviewer",
        "--vendor",
        "simulator",
        "--command",
        &agent,
        "--name",
        "reader",
        "--workspace",
        "w1",
    ]);
    let read = |name: &str| {
        let path = lab.root.join(name);
        until(name, || path.exists());
        fs::read_to_string(path).unwrap()
    };
    assert_eq!(
        read("panel"),
        "forbidden\nnot_found\nforbidden\nfalse\nforbidden\n"
    );
    assert_eq!(
        read("agent"),
        "forbidden\nnot_found\nforbidden\nfalse\n1 main\n"
    );
}

fn commit(tree: Uuid, version: &str, request_id: Uuid, message: &str) -> Operation {
    Operation::GitCommit {
        workspace: "w1".into(),
        worktree: tree,
        version: version.into(),
        request_id,
        message: message.into(),
        env: Default::default(),
    }
}
fn finish(c: &mut ControlClient, request_id: Uuid) -> git::GitCommitState {
    loop {
        let wait = Operation::GitCommitStatus {
            workspace: "w1".into(),
            request_id,
            wait_ms: 5000,
        };
        let state = git::commit(c, wait, soon(8000)).unwrap();
        if state.phase != git::GitCommitPhase::Running {
            return state;
        }
    }
}
fn version(c: &mut ControlClient, tree: Uuid) -> String {
    git::status(c, "w1", tree, soon(5000)).unwrap().version
}

#[test]
fn writers_take_turns_and_an_outdated_view_changes_nothing() {
    let lab = Lab::start();
    let mut c = lab.client();
    let tree = lab.open(&mut c)[0].worktree;
    for i in 0..6 {
        fs::write(lab.repo.join(format!("new-{i}")), "x").unwrap();
    }
    let seen = version(&mut c, tree);
    // Everyone saw the same index, so exactly one of them can win.
    let writers: Vec<_> = (0..6)
        .map(|i| {
            let (mut c, seen) = (lab.client(), seen.clone());
            thread::spawn(move || {
                let new = entry(format!("new-{i}").as_bytes(), git::GitSection::Untracked);
                git::change(&mut c, "w1", tree, &seen, &new, true, soon(8000))
                    .map_err(|e| code::<()>(Err(e)))
            })
        })
        .collect();
    let ends: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
    assert_eq!(ends.iter().filter(|e| e.is_ok()).count(), 1, "{ends:?}");
    assert!(
        ends.iter()
            .all(|e| e.as_ref().is_ok_and(|_| true) || *e == Err("conflict".into()))
    );
    assert_eq!(
        lab.ask(&["diff", "--cached", "--name-only"])
            .lines()
            .count(),
        1
    );
    let next = ends.into_iter().find_map(Result::ok).unwrap();
    assert_eq!(next, version(&mut c, tree));

    // The reply's version chains, until something outside the daemon moves it.
    let tracked = entry(b"tracked", git::GitSection::Unstaged);
    fs::write(lab.repo.join("tracked"), "two\n").unwrap();
    let next = git::change(&mut c, "w1", tree, &next, &tracked, true, soon(5000)).unwrap();
    lab.git(&["reset", "-q"]);
    let stale = git::change(&mut c, "w1", tree, &next, &tracked, false, soon(5000));
    assert_eq!(code(stale), "conflict");
    let stale = git::commit(
        &mut c,
        commit(tree, &next, Uuid::now_v7(), "no"),
        soon(5000),
    );
    assert_eq!(code(stale), "conflict");

    let now = version(&mut c, tree);
    for (path, expected) in [
        (&b"../repo/tracked"[..], "invalid_request"),
        (b"absent", "git_failed"),
    ] {
        let bad = entry(path, git::GitSection::Untracked);
        let refused = git::change(&mut c, "w1", tree, &now, &bad, true, soon(5000));
        assert_eq!(code(refused), expected);
    }
    assert_eq!(version(&mut c, tree), now);
}

#[test]
fn a_commit_is_recorded_once_and_survives_its_daemon() {
    let mut lab = Lab::start();
    let mut c = lab.client();
    let tree = lab.open(&mut c)[0].worktree;
    fs::write(lab.repo.join("tracked"), "two\n").unwrap();
    lab.git(&["add", "tracked"]);
    let seen = version(&mut c, tree);
    let request = Uuid::now_v7();
    let ask = || commit(tree, &seen, request, "second");
    git::commit(&mut c, ask(), soon(5000)).unwrap();
    let done = finish(&mut c, request);
    assert_eq!(done.phase, git::GitCommitPhase::Committed);
    assert_eq!(
        done.commit.as_deref(),
        Some(lab.ask(&["rev-parse", "HEAD"]).as_str())
    );
    assert_eq!(lab.ask(&["log", "-1", "--format=%an %s"]), "Test second");
    // The view is outdated now, but this is the same request and not a new one.
    let again = git::commit(&mut c, ask(), soon(5000)).unwrap();
    assert_eq!(again, done);
    let other = commit(tree, &seen, request, "another message");
    assert_eq!(
        code(git::commit(&mut c, other, soon(5000))),
        "idempotency_conflict"
    );

    // Stop the daemon while a hook holds the commit open.
    lab.hook("pre-commit", "echo $$ > \"$PWD/../held\"; exec sleep 5");
    fs::write(lab.repo.join("tracked"), "three\n").unwrap();
    lab.git(&["add", "tracked"]);
    let lost = Uuid::now_v7();
    let staged = version(&mut c, tree);
    let held = || commit(tree, &staged, lost, "third");
    git::commit(&mut c, held(), soon(5000)).unwrap();
    until("hook did not start", || lab.root.join("held").exists());
    lab.child.kill().unwrap();
    lab.child.wait().unwrap();
    lab.child = Lab::daemon(&lab.root);
    until("daemon did not return", || {
        ControlClient::connect_until(&lab.socket(), soon(500)).is_ok()
    });
    let mut c = lab.client();
    for again in [held(), commit_status(lost)] {
        let state = git::commit(&mut c, again, soon(5000)).unwrap();
        assert_eq!(state.phase, git::GitCommitPhase::Unknown);
    }
    let known = git::commit(&mut c, ask(), soon(5000)).unwrap();
    assert_eq!((known.phase, known.commit), (done.phase, done.commit));
}
fn commit_status(request_id: Uuid) -> Operation {
    Operation::GitCommitStatus {
        workspace: "w1".into(),
        request_id,
        wait_ms: 0,
    }
}

#[test]
fn hooks_get_the_callers_environment_can_refuse_and_can_be_cancelled() {
    let lab = Lab::start();
    let mut c = lab.client();
    let tree = lab.open(&mut c)[0].worktree;
    fs::write(lab.repo.join("tracked"), "two\n").unwrap();
    lab.git(&["add", "tracked"]);
    let first = lab.ask(&["rev-parse", "HEAD"]);
    let seen = version(&mut c, tree);
    let run = |c: &mut ControlClient, env: &[(&str, &str)]| {
        let request = Uuid::now_v7();
        let mut ask = commit(tree, &seen, request, "second");
        if let Operation::GitCommit { env: e, .. } = &mut ask {
            *e = env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        }
        git::commit(c, ask, soon(5000)).map(|_| request)
    };
    assert_eq!(
        code(run(&mut c, &[("LD_PRELOAD", "/tmp/x.so")])),
        "invalid_request"
    );

    // The end of a long output is kept, and it still fits one frame.
    lab.hook(
        "pre-commit",
        "seq 1 20000; echo \"why $GPG_TTY\" >&2; exit 1",
    );
    let request = run(&mut c, &[("GPG_TTY", "/dev/pts/77")]).unwrap();
    let refused = finish(&mut c, request);
    assert_eq!(refused.phase, git::GitCommitPhase::Failed);
    let said = refused.output.unwrap();
    assert!(
        said.ends_with("why /dev/pts/77") && said.len() <= 8192,
        "{said}"
    );

    lab.hook("pre-commit", "echo $$ > \"$PWD/../pid\"; sleep 60");
    let request = run(&mut c, &[]).unwrap();
    let pid = lab.root.join("pid");
    until("hook did not start", || {
        fs::read_to_string(&pid).is_ok_and(|s| s.ends_with('\n'))
    });
    // Reads go on during a slow hook. Another change waits for its own deadline.
    assert_eq!(version(&mut c, tree), seen);
    let change = entry(b"tracked", git::GitSection::Staged);
    let mut other = lab.client();
    let blocked = git::change(&mut other, "w1", tree, &seen, &change, false, soon(600));
    assert!(matches!(blocked, Err(ControlError::DeadlineExpired)));
    let cancel = Operation::GitCommitCancel {
        workspace: "w1".into(),
        request_id: request,
    };
    git::commit(&mut c, cancel, soon(5000)).unwrap();
    assert_eq!(
        finish(&mut c, request).phase,
        git::GitCommitPhase::Cancelled
    );
    assert_eq!(lab.ask(&["rev-parse", "HEAD"]), first);
    let hook = fs::read_to_string(&pid).unwrap();
    until("the hook survived", || {
        fs::read_to_string(format!("/proc/{}/stat", hook.trim()))
            .map_or(true, |s| s.contains(") Z "))
    });
    // Nothing is left behind: what was staged is still there and can be committed.
    assert!(!lab.repo.join(".git/index.lock").exists());
    assert_eq!(version(&mut c, tree), seen);
    fs::remove_file(lab.repo.join(".git/hooks/pre-commit")).unwrap();
    let request = run(&mut c, &[("GIT_AUTHOR_NAME", "Caller")]).unwrap();
    assert_eq!(
        finish(&mut c, request).phase,
        git::GitCommitPhase::Committed
    );
    assert_eq!(lab.ask(&["log", "-1", "--format=%an"]), "Caller");
}
