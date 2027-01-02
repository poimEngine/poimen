//! Fan-outs through the daemon with the offline ACP agent (#628).
use poimen_local::write_request;
use poimen_protocol::v2::fanout::{
    AttemptSpec, AttemptState, ChecksState, DiscardItem, FanoutInfo, FanoutState, short_id,
};
use poimen_protocol::v2::git::GitPath;
use poimen_protocol::v2::threads::ThreadInfo;
use poimen_protocol::{HelloResponse, Request, RequestBody, read_frame, v2, write_frame};
use poimen_sdk::{ControlClient, control::*};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

const TOOL_PATH: &str = "/usr/bin:/bin:/run/current-system/sw/bin";
const BIN: &str = env!("CARGO_BIN_EXE_poimen");
const AGENT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/fake-agent/acp"
);

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn config() -> String {
    let mut out = "schema_version = 1\n".to_string();
    for name in ["complete", "cancel", "exit_in_turn", "writes"] {
        out += &format!(
            "[vendors.{name}]\ncommand = {AGENT:?}\nargs = [{name:?}]\nacp_mode = \"ask\"\n"
        );
    }
    out
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env_clear()
        .env("PATH", TOOL_PATH)
        .env("HOME", dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct Daemon {
    root: PathBuf,
    repo: PathBuf,
    child: Child,
}

impl Daemon {
    fn start(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("fanout-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let folder = root.join(".config/poimen");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("config.toml"), config()).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(
            folder.join("config.toml"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("README"), "hello\n").unwrap();
        git(&repo, &["add", "README"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let daemon = Self {
            child: Self::spawn(&root),
            root,
            repo,
        };
        assert!(daemon.run(&["workspace", "new"]).status.success());
        daemon
    }
    fn isolate<'a>(root: &Path, command: &'a mut Command) -> &'a mut Command {
        command
            .env_clear()
            .env("PATH", TOOL_PATH)
            .env("HOME", root)
            .stdin(Stdio::null())
    }
    fn spawn(root: &Path) -> Child {
        let child = Self::isolate(root, &mut Command::new(BIN))
            .arg("--runtime-dir")
            .arg(root.join("run"))
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        until("the daemon did not start", || {
            UnixStream::connect(root.join("run/daemon.sock")).is_ok()
        });
        child
    }
    fn crash(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        self.child = Self::spawn(&self.root);
    }
    fn run(&self, args: &[&str]) -> Output {
        Self::isolate(&self.root, &mut Command::new(BIN))
            .arg("--runtime-dir")
            .arg(self.root.join("run"))
            .args(args)
            .output()
            .unwrap()
    }
    fn socket(&self) -> PathBuf {
        self.root.join("run/daemon.sock")
    }
    fn raw_call(&self, op: Operation) -> Result<Reply, ControlError> {
        let end = Instant::now() + Duration::from_secs(10);
        ControlClient::connect_until(&self.socket(), end)
            .unwrap()
            .call_until(op, end)
    }
    fn try_call(&self, op: Operation) -> Result<Reply, String> {
        self.raw_call(op).map_err(|e| match e {
            ControlError::Rejected { code, .. } => code,
            other => panic!("{other}"),
        })
    }
    fn call(&self, op: Operation) -> Reply {
        self.try_call(op).unwrap()
    }
    fn start_op(&self, id: Uuid, cwd: &Path, task: &str, vendors: &[&str]) -> Operation {
        Operation::FanoutStart {
            workspace: "w1".into(),
            request_id: id,
            cwd: GitPath::new(cwd.as_os_str().as_encoded_bytes()),
            task: task.into(),
            attempts: vendors
                .iter()
                .map(|v| AttemptSpec {
                    vendor: (*v).into(),
                    account: None,
                    role: None,
                    mode: None,
                })
                .collect(),
            checks: vec![],
        }
    }
    fn fanout_start(&self, vendors: &[&str]) -> FanoutInfo {
        let op = self.start_op(Uuid::now_v7(), &self.repo, "do the task", vendors);
        let Reply::Fanout { fanout } = self.call(op) else {
            panic!()
        };
        *fanout
    }
    fn get(&self, fanout: Uuid) -> FanoutInfo {
        let Reply::Fanout { fanout } = self.call(Operation::FanoutGet { fanout }) else {
            panic!()
        };
        *fanout
    }
    fn wait(&self, fanout: Uuid, what: &str, done: impl Fn(&FanoutInfo) -> bool) -> FanoutInfo {
        let mut last = None;
        until(what, || {
            let info = self.get(fanout);
            let ok = done(&info);
            last = Some(info);
            ok
        });
        last.unwrap()
    }
    fn thread(&self, thread: Uuid) -> ThreadInfo {
        let Reply::Thread { thread } = self.call(Operation::ThreadGet { thread }) else {
            panic!()
        };
        thread
    }
    fn threads(&self) -> usize {
        let list = Operation::ThreadList {
            workspace: None,
            before: None,
        };
        let Reply::Threads { page } = self.call(list) else {
            panic!()
        };
        page.threads.len()
    }
    fn worktrees(&self) -> usize {
        fs::read_dir(self.root.join("_worktrees")).map_or(0, |d| d.count())
    }
    /// Interrupt the turn the thread is working on.
    fn interrupt(&self, thread: Uuid) {
        let read = Operation::ThreadRead {
            thread,
            after: 0,
            wait_ms: 0,
        };
        let Reply::ThreadEvents { page } = self.call(read) else {
            panic!()
        };
        let turn = page.events[0].turn;
        self.call(Operation::ThreadInterrupt { thread, turn });
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.run(&["stop", "s1"]);
        let _ = self.child.kill();
        let _ = self.child.wait();
        // `stop s1` ends one session; every conversation has its own holder.
        let holders = format!("holder .*{}/", self.root.display());
        let _ = Command::new("/usr/bin/pkill")
            .args(["-f", &holders])
            .status();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn states(info: &FanoutInfo) -> Vec<AttemptState> {
    info.attempts.iter().map(|a| a.state).collect()
}

fn working(d: &Daemon, info: &FanoutInfo, index: usize) -> bool {
    let a = &info.attempts[index];
    a.state == AttemptState::Running && a.thread.is_some_and(|t| d.thread(t).phase == "working")
}

#[test]
fn three_attempts_end_independently() {
    let d = Daemon::start("three");
    let started = d.fanout_start(&["complete", "cancel", "exit_in_turn"]);
    assert_eq!(started.state, FanoutState::Running);
    let info = d.wait(started.fanout, "attempts did not run", |i| {
        i.attempts[0].state == AttemptState::Finished
            && i.attempts[2].state == AttemptState::Failed
            && working(&d, i, 1)
    });
    assert_eq!(info.state, FanoutState::Running);
    d.interrupt(info.attempts[1].thread.unwrap());
    let info = d.wait(started.fanout, "the fan-out did not end", |i| {
        i.state == FanoutState::Done
    });
    use AttemptState::*;
    assert_eq!(states(&info), [Finished, Stopped, Failed]);
    for a in &info.attempts {
        let worktree = Path::new(a.worktree.as_deref().unwrap());
        assert_eq!(git(worktree, &["rev-parse", "HEAD"]), info.base_rev);
        assert!(a.branch.as_deref().unwrap().starts_with("poimen/fanout-"));
        assert!(a.started_ms.is_some() && a.finished_ms.is_some());
    }
    assert_eq!(info.base_rev, git(&d.repo, &["rev-parse", "HEAD"]));
    assert_eq!(info.base_branch, "main");
}

#[test]
fn same_vendor_twice_runs_both() {
    let d = Daemon::start("twice");
    let started = d.fanout_start(&["complete", "complete"]);
    let info = d.wait(started.fanout, "not done", |i| i.state == FanoutState::Done);
    assert_eq!(states(&info), [AttemptState::Finished; 2]);
    assert_ne!(info.attempts[0].thread, info.attempts[1].thread);
    assert_ne!(info.attempts[0].worktree, info.attempts[1].worktree);
}

#[test]
fn back_to_back_fanouts_have_their_own_names() {
    let d = Daemon::start("names");
    let started = [(); 2].map(|_| d.fanout_start(&["complete", "complete"]));
    let done = started.map(|f| d.wait(f.fanout, "not done", |i| i.state == FanoutState::Done));
    for info in &done {
        assert_eq!(states(info), [AttemptState::Finished; 2]);
        for a in &info.attempts {
            let name = format!("fanout-{}-{}", short_id(info.fanout), a.index);
            assert_eq!(a.branch.as_deref(), Some(&*format!("poimen/{name}")));
            let dir = Path::new(a.worktree.as_deref().unwrap());
            assert!(dir.ends_with(format!("poimen-{name}")) && dir.is_dir());
        }
    }
    assert_eq!(d.worktrees(), 4);
}

#[test]
fn checks_run_on_finished_attempts() {
    let d = Daemon::start("checks");
    let Operation::FanoutStart {
        workspace,
        request_id,
        cwd,
        task,
        attempts,
        ..
    } = d.start_op(Uuid::now_v7(), &d.repo, "write", &["writes", "complete"])
    else {
        panic!()
    };
    let checks = ["sh", "-c", "test -f agent.txt"].map(String::from).to_vec();
    d.call(Operation::FanoutStart {
        workspace,
        request_id,
        cwd,
        task,
        attempts,
        checks,
    });
    let info = d.wait(request_id, "not done", |i| i.state == FanoutState::Done);
    assert_eq!(states(&info), [AttemptState::Finished; 2]);
    let a = &info.attempts;
    assert_eq!(
        (a[0].checks, a[0].checks_exit),
        (ChecksState::Passed, Some(0))
    );
    assert_eq!(
        (a[1].checks, a[1].checks_exit),
        (ChecksState::Failed, Some(1))
    );
    assert!(a.iter().all(|a| a.checks_ms.is_some()));
}

#[test]
fn a_check_cut_by_a_restart_does_not_stay_running() {
    let mut d = Daemon::start("checkrestart");
    let Operation::FanoutStart {
        workspace,
        request_id,
        cwd,
        task,
        attempts,
        ..
    } = d.start_op(Uuid::now_v7(), &d.repo, "write", &["complete", "cancel"])
    else {
        panic!()
    };
    let checks = ["sleep", "20"].map(String::from).to_vec();
    d.call(Operation::FanoutStart {
        workspace,
        request_id,
        cwd,
        task,
        attempts,
        checks,
    });
    d.wait(request_id, "the check did not start", |i| {
        i.attempts[0].checks == ChecksState::Running
    });
    d.call(Operation::FanoutCancel { fanout: request_id });
    d.crash();
    let info = d.get(request_id);
    assert_eq!(info.state, FanoutState::Cancelled);
    assert_eq!(info.attempts[0].checks, ChecksState::None);
}

#[test]
fn start_is_refused_before_anything_is_created() {
    let d = Daemon::start("refused");
    let refused = |cwd: &Path, task: &str, vendors: &[&str]| {
        d.try_call(d.start_op(Uuid::now_v7(), cwd, task, vendors))
            .unwrap_err()
    };
    let repo = &d.repo;
    assert_eq!(refused(repo, "t", &["complete"]), "fanout_attempts");
    assert_eq!(refused(repo, "t", &["complete"; 9]), "fanout_attempts");
    assert_eq!(refused(repo, "", &["complete"; 2]), "invalid_request");
    // Over 64 KiB does not even fit in one control frame.
    let big = "x".repeat(64 * 1024 + 1);
    assert!(
        d.raw_call(d.start_op(Uuid::now_v7(), repo, &big, &["complete"; 2]))
            .is_err()
    );
    assert_eq!(
        refused(repo, "t", &["complete", "nobody"]),
        "unknown_vendor"
    );

    fs::write(repo.join("new"), "").unwrap();
    assert_eq!(refused(repo, "t", &["complete"; 2]), "fanout_base_dirty");
    fs::remove_file(repo.join("new")).unwrap();

    git(repo, &["checkout", "-q", "--detach"]);
    assert_eq!(refused(repo, "t", &["complete"; 2]), "fanout_base_detached");
    git(repo, &["checkout", "-q", "main"]);

    let empty = d.root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    git(&empty, &["init", "-q", "-b", "main"]);
    assert_eq!(refused(&empty, "t", &["complete"; 2]), "fanout_base_unborn");

    let list = Operation::FanoutList { workspace: None };
    assert!(matches!(d.call(list), Reply::Fanouts { fanouts } if fanouts.is_empty()));
    assert_eq!(d.worktrees(), 0);
    assert_eq!(d.threads(), 0);
}

#[test]
fn a_repeated_start_returns_the_same_fanout() {
    let d = Daemon::start("repeated");
    let id = Uuid::now_v7();
    let start = || d.call(d.start_op(id, &d.repo, "t", &["complete"; 2]));
    let Reply::Fanout { fanout } = start() else {
        panic!()
    };
    assert_eq!(fanout.fanout, id);
    d.wait(id, "not done", |i| i.state == FanoutState::Done);
    let Reply::Fanout { fanout } = start() else {
        panic!()
    };
    assert_eq!((fanout.fanout, fanout.state), (id, FanoutState::Done));
    thread::sleep(Duration::from_millis(1500));
    assert_eq!((d.worktrees(), d.threads()), (2, 2));
}

#[test]
fn restart_mid_run_reconciles() {
    let mut d = Daemon::start("restart");
    let started = d.fanout_start(&["complete", "cancel"]);
    // Most likely while the attempts are still starting.
    d.crash();
    let before = d.wait(started.fanout, "attempts did not run", |i| {
        i.attempts[0].state == AttemptState::Finished && working(&d, i, 1)
    });
    // And again while one runs. Its agent outlives the daemon, so it is
    // still followed: stopping it now ends the fan-out.
    d.crash();
    let thread = before.attempts[1].thread.unwrap();
    until("the agent was lost", || d.thread(thread).phase == "working");
    d.interrupt(thread);
    let after = d.wait(started.fanout, "the fan-out did not end", |i| {
        i.state == FanoutState::Done
    });
    let threads = |i: &FanoutInfo| i.attempts.iter().map(|a| a.thread).collect::<Vec<_>>();
    assert_eq!(threads(&after), threads(&before));
    assert_eq!(
        states(&after),
        [AttemptState::Finished, AttemptState::Stopped]
    );
    assert_eq!((d.worktrees(), d.threads()), (2, 2));
}

#[test]
fn cancel_stops_running_attempts() {
    let d = Daemon::start("cancel");
    let started = d.fanout_start(&["complete", "cancel"]);
    d.wait(started.fanout, "attempts did not run", |i| {
        i.attempts[0].state == AttemptState::Finished && working(&d, i, 1)
    });
    let Reply::Fanout { fanout } = d.call(Operation::FanoutCancel {
        fanout: started.fanout,
    }) else {
        panic!()
    };
    assert_eq!(fanout.state, FanoutState::Cancelled);
    assert_eq!(
        states(&fanout),
        [AttemptState::Finished, AttemptState::Stopped]
    );
    let thread = fanout.attempts[1].thread.unwrap();
    until("the turn did not stop", || d.thread(thread).phase == "idle");
    assert_eq!(d.get(started.fanout).state, FanoutState::Cancelled);
    assert!(
        fanout
            .attempts
            .iter()
            .all(|a| Path::new(a.worktree.as_deref().unwrap()).is_dir())
    );
}

#[test]
fn deleted_worktree_fails_only_that_attempt() {
    let d = Daemon::start("deleted");
    let started = d.fanout_start(&["cancel", "complete"]);
    let info = d.wait(started.fanout, "attempts did not run", |i| {
        working(&d, i, 0)
    });
    fs::remove_dir_all(info.attempts[0].worktree.as_deref().unwrap()).unwrap();
    let info = d.wait(started.fanout, "the fan-out did not end", |i| {
        i.state == FanoutState::Done
    });
    assert_eq!(
        states(&info),
        [AttemptState::Failed, AttemptState::Finished]
    );
    assert_eq!(info.attempts[0].reason, "worktree_missing");
}

#[test]
fn continued_attempt_is_followed_again() {
    let d = Daemon::start("continued");
    let started = d.fanout_start(&["complete", "complete"]);
    let done = d.wait(started.fanout, "not done", |i| i.state == FanoutState::Done);
    let first = &done.attempts[0];
    let thread = first.thread.unwrap();
    d.call(Operation::ThreadSend {
        thread,
        request_id: Uuid::now_v7(),
        vendor: None,
        text: "go on".into(),
    });
    // The turn of `complete` is too short to see it running every time.
    let again = d.wait(started.fanout, "not done again", |i| {
        i.state == FanoutState::Done && i.attempts[0].finished_ms > first.finished_ms
    });
    assert_eq!(states(&again), [AttemptState::Finished; 2]);
    assert_eq!(again.attempts[0].started_ms, first.started_ms);
    assert_eq!(again.attempts[1].finished_ms, done.attempts[1].finished_ms);
}

#[test]
fn a_client_clock_ahead_does_not_keep_an_attempt_going() {
    let d = Daemon::start("clock");
    let started = d.fanout_start(&["complete", "complete"]);
    let done = d.wait(started.fanout, "not done", |i| i.state == FanoutState::Done);
    let first = &done.attempts[0];
    // Its turn's id comes from a clock a day ahead of the daemon's.
    let ahead = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 86_400_000;
    d.call(Operation::ThreadSend {
        thread: first.thread.unwrap(),
        request_id: uuid::Builder::from_unix_timestamp_millis(ahead, &[7; 10]).into_uuid(),
        vendor: None,
        text: "go on".into(),
    });
    let again = d.wait(started.fanout, "not done again", |i| {
        i.state == FanoutState::Done && i.attempts[0].finished_ms > first.finished_ms
    });
    // A few passes later it has not moved.
    thread::sleep(Duration::from_secs(3));
    let later = d.get(started.fanout);
    assert_eq!(later.state, FanoutState::Done);
    assert_eq!(states(&later), [AttemptState::Finished; 2]);
    assert_eq!(later.attempts[0].finished_ms, again.attempts[0].finished_ms);
}

#[test]
fn agent_pane_cannot_start() {
    let name = "agent_pane_cannot_start";
    let Some(socket) = std::env::var_os("FANOUT_TEST_SOCKET") else {
        let d = Daemon::start("pane");
        let env = format!("FANOUT_TEST_SOCKET={}", d.socket().display());
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_str().unwrap();
        let shell = ["start", "--workspace", "w1", "--", "/usr/bin/env"];
        d.run(&[&shell[..], &[&env, exe, "--exact", name, "--nocapture"]].concat());
        until("the agent did not finish", || {
            d.root.join("agent-done").exists()
        });
        assert_eq!(
            fs::read_to_string(d.root.join("agent-done")).unwrap(),
            "unsupported_capability"
        );
        assert_eq!(d.worktrees(), 0);
        return;
    };
    let path = Path::new(&socket);
    let root = path.parent().unwrap().parent().unwrap();
    let mut stream = UnixStream::connect(path).unwrap();
    let hello = RequestBody::Hello { versions: vec![2] };
    write_request(&mut stream, &Request { id: 1, body: hello }).unwrap();
    let hello: HelloResponse = read_frame(&mut stream).unwrap();
    assert!(!hello.capabilities.iter().any(|c| c.starts_with("fanout_")));
    let request = v2::Request {
        id: 2,
        deadline_ms: poimen_local::deadline::monotonic_ms().unwrap() + 5000,
        operation: Operation::FanoutStart {
            workspace: "w1".into(),
            request_id: Uuid::now_v7(),
            cwd: GitPath::new(root.join("repo").as_os_str().as_encoded_bytes()),
            task: "t".into(),
            attempts: vec![],
            checks: vec![],
        },
    };
    write_frame(&mut stream, &request).unwrap();
    let response: v2::Response = read_frame(&mut stream).unwrap();
    let code = match response.result {
        Reply::Error { code, .. } => code,
        other => format!("{other:?}"),
    };
    fs::write(root.join("agent-done"), code).unwrap();
}

#[test]
fn comparison_counts_changes_and_usage() {
    let d = Daemon::start("compare");
    let started = d.fanout_start(&["complete", "complete"]);
    let done = d.wait(started.fanout, "not done", |i| i.state == FanoutState::Done);
    let path = |i: usize| PathBuf::from(done.attempts[i].worktree.as_deref().unwrap());

    // One tracked file +2/-1 and one new file of 3 lines.
    fs::write(path(0).join("README"), "one\ntwo\n").unwrap();
    fs::write(path(0).join("new.txt"), "a\nb\nc\n").unwrap();
    // A binary file has no lines, and a link counts as Git would, unfollowed.
    fs::write(path(1).join("blob"), b"\0\n\n").unwrap();
    std::os::unix::fs::symlink("/dev/zero", path(1).join("link")).unwrap();

    // Reading must not run the program a repository names as its monitor.
    let (monitor, marker) = (d.root.join("monitor"), d.root.join("monitor-ran"));
    fs::write(
        &monitor,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&monitor, fs::Permissions::from_mode(0o700)).unwrap();
    git(
        &path(0),
        &["config", "core.fsmonitor", monitor.to_str().unwrap()],
    );

    let info = d.get(started.fanout);
    assert!(!marker.exists(), "the read ran core.fsmonitor");
    let changes = |i: &FanoutInfo, n: usize| {
        let a = &i.attempts[n];
        (a.files, a.added, a.removed)
    };
    assert_eq!(changes(&info, 0), (Some(2), Some(5), Some(1)));
    assert_eq!(changes(&info, 1), (Some(2), Some(1), Some(0)));
    for a in &info.attempts {
        let thread = a.thread.unwrap();
        let Reply::ThreadUsage { usage } = d.call(Operation::ThreadUsage { thread }) else {
            panic!()
        };
        let tokens = usage.totals.iter().filter_map(|t| t.usage.total_tokens);
        assert_eq!(a.tokens, tokens.reduce(|a, b| a + b));
        assert!(a.tokens.is_some());
        assert_eq!(a.cost_micros, None);
    }
    let list = Operation::FanoutList { workspace: None };
    assert!(matches!(d.call(list), Reply::Fanouts { fanouts } if fanouts == [info.clone()]));

    // A deleted worktree takes only its own changes: usage is the thread's.
    fs::remove_dir_all(path(0)).unwrap();
    let gone = d.get(started.fanout);
    assert_eq!(changes(&gone, 0), (None, None, None));
    assert_eq!(gone.attempts[0].tokens, info.attempts[0].tokens);
    assert_eq!(gone.attempts[0].cost_micros, None);
    assert_eq!(gone.attempts[1], info.attempts[1]);
}

/// A pretend `gh` that knows one repository and remembers what it opened.
const GH: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.log"
say() { printf 'HTTP/2.0 %s\r\nServer: x\r\n\r\n%s' "$1" "$2"; }
case "$*" in
  *POST*)
    cat > "$HOME/gh.body"
    head=$(sed -n 's/.*"head":"\([^"]*\)".*/\1/p' "$HOME/gh.body")
    printf '[{"number":9,"head":{"ref":"%s"}}]' "$head" > "$HOME/gh.pulls"
    say '201 Created' '{"number":9}' ;;
  *pulls*) say '200 OK' "$(cat "$HOME/gh.pulls" 2>/dev/null || echo '[]')" ;;
  *repos/old/name*) say '200 OK' '{"full_name":"acme/tool","default_branch":"main"}' ;;
  *) say '422 Unexpected' '{}'; exit 1 ;;
esac
"#;

/// The repository pushes to `remote.git` through a pretend SSH, and `gh` is
/// in `bin`, which only the caller's `PATH` names.
fn github(d: &Daemon) {
    let bin = d.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("gh"), GH).unwrap();
    let remote = d.root.join("remote.git");
    git(&d.root, &["init", "-q", "--bare", remote.to_str().unwrap()]);
    let ssh = bin.join("pretend-ssh");
    let body = format!(
        "#!/bin/sh\nsleep \"$(cat '{}' 2>/dev/null || echo 0)\"\n\
         for last; do :; done\nexec \"${{last%% *}}\" '{}'\n",
        d.root.join("push-delay").display(),
        remote.display()
    );
    fs::write(&ssh, body).unwrap();
    for file in [bin.join("gh"), ssh.clone()] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let repo = &d.repo;
    git(
        repo,
        &["remote", "add", "origin", "git@github.com:old/name.git"],
    );
    git(repo, &["config", "core.sshCommand", ssh.to_str().unwrap()]);
    git(repo, &["config", "ssh.variant", "simple"]);
    git(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
}

fn pick_op(d: &Daemon, fanout: Uuid, attempt: u8, confirm: Option<&str>, gh: bool) -> Operation {
    let bin = d.root.join("bin");
    // Git runs with the daemon's own `PATH`, `gh` with the caller's.
    let path = if gh {
        format!("{}:{TOOL_PATH}", bin.display())
    } else {
        d.root.join("empty").display().to_string()
    };
    let mut env: std::collections::BTreeMap<String, String> = [
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@t"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .into();
    env.insert("PATH".into(), path);
    Operation::FanoutPick {
        fanout,
        attempt,
        confirm: confirm.map(Into::into),
        title: None,
        description: None,
        draft: false,
        env,
    }
}

fn preview(d: &Daemon, fanout: Uuid) -> (v2::pulls::PullDraft, String) {
    preview_of(d, fanout, 1)
}

fn preview_of(d: &Daemon, fanout: Uuid, attempt: u8) -> (v2::pulls::PullDraft, String) {
    match d.call(pick_op(d, fanout, attempt, None, true)) {
        Reply::FanoutPickPreview { draft, confirm } => (*draft, confirm),
        other => panic!("{other:?}"),
    }
}

fn pushed(d: &Daemon) -> String {
    let remote = d.root.join("remote.git");
    git(&remote, &["for-each-ref", "--format=%(refname)"])
}

fn posts(d: &Daemon) -> usize {
    let log = fs::read_to_string(d.root.join("gh.log")).unwrap_or_default();
    log.lines().filter(|l| l.contains("POST")).count()
}

/// A done fan-out whose first attempt wrote a new file and changed another.
fn picking(name: &str) -> (Daemon, FanoutInfo) {
    picking_from(name, &["writes", "complete"])
}

fn picking_from(name: &str, vendors: &[&str]) -> (Daemon, FanoutInfo) {
    let d = Daemon::start(name);
    github(&d);
    let started = d.fanout_start(vendors);
    let done = d.wait(started.fanout, "not done", |i| i.state == FanoutState::Done);
    let winner = Path::new(done.attempts[0].worktree.as_deref().unwrap());
    fs::write(winner.join("README"), "hello\nagain\n").unwrap();
    (d, done)
}

#[test]
fn pick_publishes_exactly_the_preview() {
    let (d, done) = picking("pick");
    let (draft, token) = preview(&d, done.fanout);
    let branch = done.attempts[0].branch.clone().unwrap();
    assert_eq!((&*draft.branch, &*draft.base), (&*branch, "main"));
    assert_eq!(draft.title, "do the task");
    assert!(draft.uncommitted, "{draft:?}");
    for part in [
        "do the task",
        "| 1 | writes | finished | 2 | +2/-0 |",
        "| 2 | complete |",
    ] {
        assert!(
            draft.description.contains(part),
            "{part}: {}",
            draft.description
        );
    }
    // A preview commits and publishes nothing.
    let winner = Path::new(done.attempts[0].worktree.as_deref().unwrap());
    assert_eq!(git(winner, &["rev-parse", "HEAD"]), done.base_rev);
    assert_eq!((pushed(&d), posts(&d)), (String::new(), 0));

    let Reply::FanoutPicked { fanout, url } =
        d.call(pick_op(&d, done.fanout, 1, Some(&token), true))
    else {
        panic!()
    };
    assert_eq!(url, "https://github.com/acme/tool/pull/9");
    assert_eq!(fanout.state, FanoutState::Picked);
    assert_eq!(
        (fanout.winner, fanout.pull_request.as_deref()),
        (Some(1), Some(&*url))
    );
    assert_eq!(d.get(done.fanout).state, FanoutState::Picked);

    let remote = d.root.join("remote.git");
    assert_eq!(pushed(&d), format!("refs/heads/{branch}"));
    let at = |path: &str| git(&remote, &["show", &format!("{branch}:{path}")]);
    assert_eq!(at("agent.txt"), "do the task");
    assert_eq!(at("README"), "hello\nagain");
    let message = git(&remote, &["log", "-1", "--format=%s", &branch]);
    let short = short_id(done.fanout);
    assert_eq!(message, format!("fanout {short}: attempt 1 (writes)"));
    assert_eq!(git(winner, &["status", "--porcelain"]), "");
    assert_eq!(posts(&d), 1);
    let body = fs::read_to_string(d.root.join("gh.body")).unwrap();
    assert!(body.contains(r#""title":"do the task""#), "{body}");
}

#[test]
fn a_stale_token_is_refused() {
    let (d, done) = picking("stale");
    let (_, token) = preview(&d, done.fanout);
    let winner = Path::new(done.attempts[0].worktree.as_deref().unwrap());
    fs::write(winner.join("later"), "not seen\n").unwrap();
    let stale = d.try_call(pick_op(&d, done.fanout, 1, Some(&token), true));
    assert_eq!(stale.unwrap_err(), "conflict");
    assert_eq!(git(winner, &["rev-parse", "HEAD"]), done.base_rev);
    assert_eq!((pushed(&d), posts(&d)), (String::new(), 0));
    assert_eq!(d.get(done.fanout).state, FanoutState::Done);
}

#[test]
fn a_repeated_pick_reuses_the_pull_request() {
    let (d, done) = picking("again");
    let (_, token) = preview(&d, done.fanout);
    let urls: Vec<String> = (0..2)
        .map(
            |_| match d.call(pick_op(&d, done.fanout, 1, Some(&token), true)) {
                Reply::FanoutPicked { url, .. } => url,
                other => panic!("{other:?}"),
            },
        )
        .collect();
    assert_eq!(urls[0], urls[1]);
    assert_eq!(posts(&d), 1);
    // Another attempt cannot be picked any more.
    let other = d.try_call(pick_op(&d, done.fanout, 2, None, true));
    assert_eq!(other.unwrap_err(), "conflict");
}

#[test]
fn pick_without_github_explains() {
    let (d, done) = picking("nogh");
    let refused = d.try_call(pick_op(&d, done.fanout, 1, None, false));
    assert_eq!(refused.unwrap_err(), "gh_missing");
    let winner = Path::new(done.attempts[0].worktree.as_deref().unwrap());
    assert_eq!(git(winner, &["rev-parse", "HEAD"]), done.base_rev);
    assert_ne!(git(winner, &["status", "--porcelain"]), "");
    assert_eq!(pushed(&d), "");
}

#[test]
fn pick_waits_for_every_attempt_to_end() {
    let d = Daemon::start("pickstate");
    github(&d);
    let started = d.fanout_start(&["cancel", "writes"]);
    let running = d.wait(started.fanout, "attempts did not run", |i| {
        i.attempts[1].state == AttemptState::Finished && working(&d, i, 0)
    });
    let pick = |attempt, confirm: Option<&str>| {
        d.try_call(pick_op(&d, started.fanout, attempt, confirm, true))
    };
    // The winner ended, but another attempt still runs.
    assert_eq!(pick(2, None).unwrap_err(), "conflict");
    assert_eq!(pick(2, Some("token")).unwrap_err(), "conflict");
    let winner = Path::new(running.attempts[1].worktree.as_deref().unwrap());
    assert_eq!(git(winner, &["rev-parse", "HEAD"]), running.base_rev);
    assert_eq!((pushed(&d), posts(&d)), (String::new(), 0));

    // Cancel the slow one, then pick.
    d.call(Operation::FanoutCancel {
        fanout: started.fanout,
    });
    assert_eq!(pick(9, None).unwrap_err(), "not_found");
    assert_eq!(pick(1, None).unwrap_err(), "nothing_to_publish");
    let Ok(Reply::FanoutPickPreview { confirm, .. }) = pick(2, None) else {
        panic!()
    };
    let Ok(Reply::FanoutPicked { fanout, .. }) = pick(2, Some(&confirm)) else {
        panic!()
    };
    assert_eq!(
        (fanout.state, fanout.winner),
        (FanoutState::Picked, Some(2))
    );
    let branch = running.attempts[1].branch.clone().unwrap();
    assert_eq!(pushed(&d), format!("refs/heads/{branch}"));
    assert_eq!(posts(&d), 1);
}

#[test]
fn only_one_of_two_concurrent_picks_publishes() {
    let (d, done) = picking_from("concurrent", &["writes", "writes"]);
    let tokens = [1, 2].map(|n| preview_of(&d, done.fanout, n).1);
    // The first push is slow, so the second pick arrives while it runs.
    fs::write(d.root.join("push-delay"), "2").unwrap();
    let results: Vec<_> = thread::scope(|s| {
        let calls: Vec<_> = [1u8, 2]
            .into_iter()
            .zip(&tokens)
            .map(|(n, token)| {
                let d = &d;
                let call = move || d.try_call(pick_op(d, done.fanout, n, Some(token), true));
                let started = s.spawn(call);
                thread::sleep(Duration::from_millis(500));
                started
            })
            .collect();
        calls.into_iter().map(|c| c.join().unwrap()).collect()
    });
    assert!(
        matches!(results[0], Ok(Reply::FanoutPicked { .. })),
        "{results:?}"
    );
    assert_eq!(results[1].as_ref().unwrap_err(), "conflict");
    assert_eq!(posts(&d), 1);
    let branch = done.attempts[0].branch.clone().unwrap();
    assert_eq!(pushed(&d), format!("refs/heads/{branch}"));
    let info = d.get(done.fanout);
    assert_eq!((info.state, info.winner), (FanoutState::Picked, Some(1)));
    // The loser committed nothing either.
    let other = Path::new(done.attempts[1].worktree.as_deref().unwrap());
    assert_eq!(git(other, &["rev-parse", "HEAD"]), done.base_rev);
}

#[test]
fn a_commit_hook_that_changes_the_tree_stops_the_pick() {
    let (d, done) = picking("hook");
    let hook = d.repo.join(".git/hooks/pre-commit");
    fs::write(
        &hook,
        "#!/bin/sh\necho reformatted > README\ngit add README\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let (_, token) = preview(&d, done.fanout);
    let refused = d.try_call(pick_op(&d, done.fanout, 1, Some(&token), true));
    assert_eq!(refused.unwrap_err(), "conflict");
    assert_eq!((pushed(&d), posts(&d)), (String::new(), 0));
    assert_eq!(d.get(done.fanout).state, FanoutState::Done);
}

#[test]
fn a_pick_cut_by_its_deadline_is_finished_by_repeating_it() {
    let (d, done) = picking("deadline");
    let (_, token) = preview(&d, done.fanout);
    fs::write(d.root.join("push-delay"), "6").unwrap();
    let op = pick_op(&d, done.fanout, 1, Some(&token), true);
    let end = Instant::now() + Duration::from_secs(3);
    let cut = ControlClient::connect_until(&d.socket(), end)
        .unwrap()
        .call_until(op, end);
    assert!(cut.is_err(), "{cut:?}");
    assert_eq!(d.get(done.fanout).state, FanoutState::Done);
    // The publication goes on without the client.
    until("the pull request was not created", || posts(&d) == 1);
    fs::write(d.root.join("push-delay"), "0").unwrap();
    let again = pick_op(&d, done.fanout, 1, Some(&token), true);
    let Reply::FanoutPicked { fanout, url } = d.call(again) else {
        panic!()
    };
    assert_eq!(url, "https://github.com/acme/tool/pull/9");
    assert_eq!(
        (fanout.state, fanout.winner),
        (FanoutState::Picked, Some(1))
    );
    assert_eq!(posts(&d), 1);
}

/// Send `op` with a request that ends after 3 s, while the push takes 6.
fn cut(d: &Daemon, op: Operation) {
    fs::write(d.root.join("push-delay"), "6").unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    let cut = ControlClient::connect_until(&d.socket(), end)
        .unwrap()
        .call_until(op, end);
    assert!(cut.is_err(), "{cut:?}");
}

#[test]
fn a_publication_outliving_its_pick_keeps_another_attempt_out() {
    let (d, done) = picking_from("outlive", &["writes", "writes"]);
    let tokens = [1, 2].map(|n| preview_of(&d, done.fanout, n).1);
    cut(&d, pick_op(&d, done.fanout, 1, Some(&tokens[0]), true));
    let other = || d.try_call(pick_op(&d, done.fanout, 2, Some(&tokens[1]), true));
    assert_eq!(other().unwrap_err(), "conflict");
    // Published but not yet recorded: still only the first pick goes on.
    until("the pull request was not created", || posts(&d) == 1);
    assert_eq!(other().unwrap_err(), "conflict");
    fs::write(d.root.join("push-delay"), "0").unwrap();
    let again = pick_op(&d, done.fanout, 1, Some(&tokens[0]), true);
    let Reply::FanoutPicked { fanout, .. } = d.call(again) else {
        panic!()
    };
    assert_eq!(fanout.winner, Some(1));
    assert_eq!(posts(&d), 1);
    let branch = done.attempts[0].branch.clone().unwrap();
    assert_eq!(pushed(&d), format!("refs/heads/{branch}"));
}

#[test]
fn a_publication_outliving_its_pick_is_not_discarded() {
    let (d, done) = picking("outlivediscard");
    let (_, token) = preview(&d, done.fanout);
    cut(&d, pick_op(&d, done.fanout, 1, Some(&token), true));
    for attempts in [&[1][..], &[]] {
        let refused = d.try_call(discard_op(done.fanout, attempts, None));
        assert_eq!(refused.unwrap_err(), "conflict");
    }
    until("the pull request was not created", || posts(&d) == 1);
    assert!(worktree(&done, 0).is_dir() && has_branch(&d, &done, 0));
    assert_eq!(d.get(done.fanout).state, FanoutState::Done);
}

/// `op` with the operator's own text and draft flag.
fn worded(mut op: Operation, words: (&str, &str), as_draft: bool) -> Operation {
    if let Operation::FanoutPick {
        title,
        description,
        draft,
        ..
    } = &mut op
    {
        (*title, *description) = (Some(words.0.into()), Some(words.1.into()));
        *draft = as_draft;
    }
    op
}

#[test]
fn a_pick_token_binds_the_attempt_text_and_draft() {
    let d = Daemon::start("binds");
    github(&d);
    let started = d.fanout_start(&["writes", "writes"]);
    let done = d.wait(started.fanout, "not done", |i| i.state == FanoutState::Done);
    let words = ("mine", "my words");
    let op = |attempt, words, draft, confirm: Option<&str>| {
        let op = pick_op(&d, done.fanout, attempt, confirm, true);
        d.try_call(worded(op, words, draft))
    };
    let Ok(Reply::FanoutPickPreview { confirm: token, .. }) = op(1, words, false, None) else {
        panic!()
    };
    // Both trees are the same; the branch is not.
    assert_eq!(op(2, words, false, Some(&token)).unwrap_err(), "conflict");
    let changed = ("mine", "other words");
    assert_eq!(op(1, changed, false, Some(&token)).unwrap_err(), "conflict");
    assert_eq!(op(1, words, true, Some(&token)).unwrap_err(), "conflict");
    assert_eq!((pushed(&d), posts(&d)), (String::new(), 0));
    let Ok(Reply::FanoutPicked { fanout, .. }) = op(1, words, false, Some(&token)) else {
        panic!()
    };
    assert_eq!(fanout.winner, Some(1));
}

fn discard_op(fanout: Uuid, attempts: &[u8], confirm: Option<&str>) -> Operation {
    Operation::FanoutDiscard {
        fanout,
        attempts: attempts.to_vec(),
        confirm: confirm.map(Into::into),
    }
}

fn listed(d: &Daemon, fanout: Uuid, attempts: &[u8]) -> (Vec<DiscardItem>, String) {
    match d.call(discard_op(fanout, attempts, None)) {
        Reply::FanoutDiscardPreview { items, confirm } => (items, confirm),
        other => panic!("{other:?}"),
    }
}

fn discard(d: &Daemon, fanout: Uuid, attempts: &[u8], confirm: &str) -> FanoutInfo {
    match d.call(discard_op(fanout, attempts, Some(confirm))) {
        Reply::Fanout { fanout } => *fanout,
        other => panic!("{other:?}"),
    }
}

fn worktree(info: &FanoutInfo, index: usize) -> PathBuf {
    PathBuf::from(info.attempts[index].worktree.as_deref().unwrap())
}

fn has_branch(d: &Daemon, info: &FanoutInfo, index: usize) -> bool {
    let branch = info.attempts[index].branch.as_deref().unwrap();
    !git(&d.repo, &["branch", "--list", branch]).is_empty()
}

fn ended(name: &str, vendors: &[&str]) -> (Daemon, FanoutInfo) {
    let d = Daemon::start(name);
    let started = d.fanout_start(vendors);
    let done = d.wait(started.fanout, "not done", |i| i.state == FanoutState::Done);
    (d, done)
}

#[test]
fn discard_removes_only_what_was_listed() {
    let (d, done) = ended("discard", &["complete"; 3]);
    fs::write(worktree(&done, 1).join("new"), "x").unwrap();
    git(
        &worktree(&done, 2),
        &["commit", "-q", "--allow-empty", "-m", "work"],
    );
    let (items, token) = listed(&d, done.fanout, &[3, 2]);
    let seen: Vec<_> = items
        .iter()
        .map(|i| (i.index, i.dirty, i.unmerged, i.missing))
        .collect();
    assert_eq!(seen, [(2, true, false, false), (3, false, true, false)]);
    assert_eq!(items[0].worktree, worktree(&done, 1).to_str().unwrap());
    assert_eq!(items[0].branch, done.attempts[1].branch.clone().unwrap());
    // A preview removes nothing, and another list needs its own token.
    assert!((0..3).all(|i| worktree(&done, i).is_dir() && has_branch(&d, &done, i)));
    let other = d.try_call(discard_op(done.fanout, &[1], Some(&token)));
    assert_eq!(other.unwrap_err(), "conflict");
    let unknown = d.try_call(discard_op(done.fanout, &[9], None));
    assert_eq!(unknown.unwrap_err(), "not_found");

    let info = discard(&d, done.fanout, &[3, 2], &token);
    use AttemptState::*;
    assert_eq!(states(&info), [Finished, Discarded, Discarded]);
    assert_eq!(info.state, FanoutState::Done);
    assert!(worktree(&done, 0).is_dir() && has_branch(&d, &done, 0));
    assert!((1..3).all(|i| !worktree(&done, i).exists() && !has_branch(&d, &done, i)));
    // The threads stay in history.
    assert_eq!(d.threads(), 3);

    // No attempts means every one that was not picked, that is still there.
    let (items, token) = listed(&d, done.fanout, &[]);
    assert_eq!(items.iter().map(|i| i.index).collect::<Vec<_>>(), [1]);
    let info = discard(&d, done.fanout, &[], &token);
    assert_eq!(states(&info), [Discarded; 3]);
    assert_eq!(info.state, FanoutState::Discarded);
}

#[test]
fn discard_keeps_the_winners_branch() {
    let (d, done) = picking("keep");
    let (_, token) = preview(&d, done.fanout);
    d.call(pick_op(&d, done.fanout, 1, Some(&token), true));
    let (items, _) = listed(&d, done.fanout, &[]);
    assert_eq!(items.iter().map(|i| i.index).collect::<Vec<_>>(), [2]);
    let (_, token) = listed(&d, done.fanout, &[1]);
    let info = discard(&d, done.fanout, &[1], &token);
    assert!(!worktree(&done, 0).exists());
    assert!(has_branch(&d, &done, 0));
    let short = short_id(done.fanout);
    let branch = done.attempts[0].branch.as_deref().unwrap();
    assert_eq!(branch, format!("poimen/fanout-{short}-1"));
    assert_eq!((info.state, info.winner), (FanoutState::Picked, Some(1)));
    // Every attempt gone, the pull request still is.
    let (_, rest) = listed(&d, done.fanout, &[]);
    let info = discard(&d, done.fanout, &[], &rest);
    assert_eq!(states(&info), [AttemptState::Discarded; 2]);
    assert_eq!(info.state, FanoutState::Picked);
    let Reply::FanoutPicked { url, .. } = d.call(pick_op(&d, done.fanout, 1, Some(&token), true))
    else {
        panic!()
    };
    assert_eq!(url, "https://github.com/acme/tool/pull/9");
}

#[test]
fn changes_after_preview_are_refused() {
    let (d, done) = ended("changed", &["complete"; 2]);
    let refused = |token: &str| {
        let refused = d.try_call(discard_op(done.fanout, &[], Some(token)));
        assert_eq!(refused.unwrap_err(), "conflict");
        assert!((0..2).all(|i| worktree(&done, i).is_dir() && has_branch(&d, &done, i)));
    };
    let (_, clean) = listed(&d, done.fanout, &[]);
    let file = worktree(&done, 1).join("later");
    fs::write(&file, "one").unwrap();
    refused(&clean);
    // Already dirty, and dirtier now: the flags are the same, the work is not.
    let (_, dirty) = listed(&d, done.fanout, &[]);
    fs::write(&file, "two").unwrap();
    refused(&dirty);
}

#[test]
fn a_missing_worktree_is_skipped() {
    let (d, done) = ended("gone", &["complete"; 2]);
    fs::remove_dir_all(worktree(&done, 0)).unwrap();
    let (items, token) = listed(&d, done.fanout, &[]);
    let seen: Vec<_> = items
        .iter()
        .map(|i| (i.dirty, i.unmerged, i.missing))
        .collect();
    assert_eq!(seen, [(false, false, true), (false, false, false)]);
    let info = discard(&d, done.fanout, &[], &token);
    assert_eq!(info.state, FanoutState::Discarded);
    assert!((0..2).all(|i| !has_branch(&d, &done, i)));
}

#[test]
fn discard_waits_for_a_running_fanout_unless_cancelled() {
    let d = Daemon::start("busy");
    let started = d.fanout_start(&["complete", "cancel"]);
    d.wait(started.fanout, "attempts did not run", |i| {
        i.attempts[0].state == AttemptState::Finished && working(&d, i, 1)
    });
    let refused = d.try_call(discard_op(started.fanout, &[1], None));
    assert_eq!(refused.unwrap_err(), "conflict");
    d.call(Operation::FanoutCancel {
        fanout: started.fanout,
    });
    let (_, token) = listed(&d, started.fanout, &[]);
    let info = discard(&d, started.fanout, &[], &token);
    assert_eq!(info.state, FanoutState::Discarded);
    assert_eq!(d.worktrees(), 0);
    let thread = info.attempts[1].thread.unwrap();
    until("the turn did not stop", || d.thread(thread).phase == "idle");
}

#[test]
fn an_attempt_continued_in_chat_is_not_discarded() {
    let d = Daemon::start("chatting");
    let started = d.fanout_start(&["complete", "cancel"]);
    let info = d.wait(started.fanout, "attempts did not run", |i| {
        working(&d, i, 1)
    });
    let thread = info.attempts[1].thread.unwrap();
    d.interrupt(thread);
    d.wait(started.fanout, "not done", |i| i.state == FanoutState::Done);
    let (_, token) = listed(&d, started.fanout, &[]);
    d.call(Operation::ThreadSend {
        thread,
        request_id: Uuid::now_v7(),
        vendor: None,
        text: "go on".into(),
    });
    let refused = d.try_call(discard_op(started.fanout, &[], Some(&token)));
    assert_eq!(refused.unwrap_err(), "conflict");
    assert!(worktree(&info, 1).is_dir());
}

#[test]
fn discard_is_refused_while_a_pick_runs() {
    let (d, done) = picking("pickdiscard");
    let (_, pick_token) = preview(&d, done.fanout);
    let (_, token) = listed(&d, done.fanout, &[2]);
    fs::write(d.root.join("push-delay"), "2").unwrap();
    thread::scope(|s| {
        let pick = s.spawn(|| d.try_call(pick_op(&d, done.fanout, 1, Some(&pick_token), true)));
        thread::sleep(Duration::from_millis(500));
        let refused = d.try_call(discard_op(done.fanout, &[2], Some(&token)));
        assert_eq!(refused.unwrap_err(), "conflict");
        assert!(pick.join().unwrap().is_ok());
    });
    assert!(worktree(&done, 1).is_dir());
}

/// The CLI as a person runs it inside the repository, with the fake `gh`.
fn cli(d: &Daemon, args: &[&str]) -> Output {
    let path = format!("{}:{TOOL_PATH}", d.root.join("bin").display());
    let mut command = Command::new(BIN);
    Daemon::isolate(&d.root, &mut command)
        .current_dir(&d.repo)
        .env("PATH", path)
        .envs(["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"].map(|k| (k, "t")))
        .envs(["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"].map(|k| (k, "t@t")))
        .arg("--runtime-dir")
        .arg(d.root.join("run"))
        .args(args)
        .output()
        .unwrap()
}

fn json_of(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
}

const START: [&str; 9] = [
    "fanout",
    "start",
    "w1",
    "--attempt",
    "complete",
    "--attempt",
    "complete",
    "--json",
    "--",
];

#[test]
fn cli_start_show_cancel_json() {
    let d = Daemon::start("clijson");
    let started = cli(&d, &[&START[..], &["do", "the task"]].concat());
    assert!(started.status.success(), "{started:?}");
    let started = json_of(&started);
    assert_eq!(started["type"], "fanout", "{started}");
    assert_eq!(started["fanout"]["task"], "do the task");
    let id = started["fanout"]["fanout"].as_str().unwrap().to_owned();
    d.wait(id.parse().unwrap(), "not done", |i| {
        i.state == FanoutState::Done
    });

    let shown = json_of(&cli(&d, &["fanout", "show", &id, "--json"]));
    assert_eq!(shown["fanout"]["attempts"].as_array().unwrap().len(), 2);
    let text = cli(&d, &["fanout", "list", "w1"]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains(&id) && text.contains("#  provider"), "{text}");

    // A finished fan-out has nothing to cancel: the code reaches the caller.
    let refused = cli(&d, &["fanout", "cancel", &id, "--json"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let error: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(error["error"]["code"], "conflict");

    let running = cli(
        &d,
        &[
            "fanout",
            "start",
            "w1",
            "--attempt",
            "cancel",
            "--attempt",
            "cancel",
            "--checks",
            "true",
            "--json",
            "--",
            "wait",
        ],
    );
    assert!(running.status.success(), "{running:?}");
    let running = json_of(&running);
    assert_eq!(
        running["fanout"]["checks"],
        serde_json::json!(["sh", "-c", "true"])
    );
    let id = running["fanout"]["fanout"].as_str().unwrap();
    let cancelled = json_of(&cli(&d, &["fanout", "cancel", id, "--json"]));
    assert_eq!(cancelled["fanout"]["state"], "cancelled");

    fs::write(d.repo.join("untracked"), "").unwrap();
    let dirty = cli(&d, &[&START[..], &["t"]].concat());
    let said = String::from_utf8_lossy(&dirty.stderr).into_owned();
    assert!(
        said.contains("fanout_base_dirty") && said.contains("untracked"),
        "{said}"
    );
    fs::remove_file(d.repo.join("untracked")).unwrap();
    // The mode reaches the daemon: the fake agent has no such mode.
    let moded = cli(
        &d,
        &[
            &["fanout", "start", "w1", "--mode", "ask"],
            &START[3..],
            &["t"],
        ]
        .concat(),
    );
    let said = String::from_utf8_lossy(&moded.stderr).into_owned();
    assert!(said.contains("mode_unavailable"), "{said}");
    assert_eq!(cli(&d, &["fanout", "start", "w1"]).status.code(), Some(2));
}

#[test]
fn cli_pick_requires_confirm_outside_a_terminal() {
    let (d, done) = picking("clipick");
    let id = done.fanout.to_string();
    let preview = cli(&d, &["fanout", "pick", &id, "1", "--title", "mine"]);
    assert_eq!(preview.status.code(), Some(1), "{preview:?}");
    let text = String::from_utf8(preview.stdout).unwrap();
    assert!(text.contains("Title        mine"), "{text}");
    assert!(!text.contains("not included"), "{text}");
    let token = text.split("--confirm ").nth(1).unwrap().trim();
    assert_eq!((pushed(&d), posts(&d)), (String::new(), 0));

    let picked = cli(
        &d,
        &[
            "fanout",
            "pick",
            &id,
            "1",
            "--title",
            "mine",
            "--confirm",
            token,
        ],
    );
    assert!(picked.status.success(), "{picked:?}");
    let text = String::from_utf8(picked.stdout).unwrap();
    assert_eq!(text.trim(), "https://github.com/acme/tool/pull/9");
    assert_eq!(posts(&d), 1);
}

#[test]
fn cli_discard_requires_confirm_outside_a_terminal() {
    let (d, done) = ended("clidiscard", &["complete"; 2]);
    let id = done.fanout.to_string();
    let preview = cli(&d, &["fanout", "discard", &id, "2", "--json"]);
    assert_eq!(preview.status.code(), Some(1), "{preview:?}");
    let token = json_of(&preview)["confirm"].as_str().unwrap().to_owned();
    assert!(worktree(&done, 1).is_dir());
    let stale = cli(&d, &["fanout", "discard", &id, "--confirm", &token]);
    let said = String::from_utf8_lossy(&stale.stderr).into_owned();
    assert!(said.contains("without --confirm"), "{said}");
    let missing = Uuid::now_v7().to_string();
    let missing = cli(&d, &["fanout", "show", &missing]);
    let said = String::from_utf8_lossy(&missing.stderr).into_owned();
    assert!(said.contains("no such fan-out"), "{said}");
    let removed = cli(&d, &["fanout", "discard", &id, "2", "--confirm", &token]);
    assert!(removed.status.success(), "{removed:?}");
    assert!(!worktree(&done, 1).exists() && worktree(&done, 0).is_dir());
}

#[test]
fn cli_pick_waits_for_a_push_longer_than_one_request() {
    let (d, done) = picking("cliwait");
    let (_, token) = preview(&d, done.fanout);
    let id = done.fanout.to_string();
    // One request lasts at most 60 s.
    fs::write(d.root.join("push-delay"), "65").unwrap();
    let picked = thread::scope(|s| {
        let pick = s.spawn(|| cli(&d, &["fanout", "pick", &id, "1", "--confirm", &token]));
        // Only the push under way is slow: a later one has nothing to send.
        thread::sleep(Duration::from_secs(20));
        fs::write(d.root.join("push-delay"), "0").unwrap();
        pick.join().unwrap()
    });
    assert!(picked.status.success(), "{picked:?}");
    let url = String::from_utf8(picked.stdout).unwrap();
    assert_eq!(url.trim(), "https://github.com/acme/tool/pull/9");
    let said = String::from_utf8(picked.stderr).unwrap();
    assert_eq!(said.matches("Still publishing").count(), 1, "{said}");
    assert_eq!(posts(&d), 1);
    assert_eq!(d.get(done.fanout).state, FanoutState::Picked);
}
