//! Turns with an offline ACP agent through the daemon and its real holder.
use poimen_domain::thread::{Ending, ItemKind, ThreadChange};
use poimen_protocol::v2::git::GitPath;
use poimen_protocol::v2::threads::{
    Ask, PermissionMode, RequestAnswer, RequestDecision, ThreadAccess, ThreadInfo, ThreadQueue,
    ThreadRequest,
};
use poimen_sdk::{ControlClient, MachineId, control::*};
use serde_json::Value;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

#[path = "agent_turns/restore.rs"]
mod restore;
mod support;
use support::{MiniVtScreen, wait_screen_contains};

#[path = "agent_turns/accounts.rs"]
mod accounts;
#[path = "agent_turns/handoff.rs"]
mod handoff;

const TOOL_PATH: &str = "/usr/bin:/bin:/run/current-system/sw/bin";
const BIN: &str = env!("CARGO_BIN_EXE_poimen");
const AGENT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/fake-agent/acp"
);
const LOST: &str =
    "The agent ended during its turn. Check what it did before you send the message again.";
const SIGN_IN: &str = "The agent has no account to work with. Sign in with its own command or give it an API key, and send the message again.";
const SECRET: &str = "sk-synthetic-0123456789abcdef";

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Every process with its arguments.
fn command_lines() -> Vec<(u32, String)> {
    let out = Command::new("ps")
        .args(["-axww", "-o", "pid=,args="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().split_once(' '))
        .map(|(pid, args)| (pid.parse().unwrap(), args.trim().to_owned()))
        .collect()
}

/// One vendor for each thing that the agent can do.
fn config() -> String {
    let mut out = "schema_version = 1\n".to_string();
    for name in [
        "complete",
        "limited",
        "attachments",
        "resumable",
        "writes",
        "limit",
        "files",
        "permission",
        "two_permissions",
        "only_allow",
        "quiet_after",
        "goes_on",
        "question",
        "steer_asks",
        "withdraws",
        "self_approve",
        "cancel",
        "wait",
        "counts",
        "deaf",
        "steps",
        "steer",
        "slow_start",
        "stubborn",
        "stubborn_too",
        "exit_later",
        "secret",
        "version",
        "mode_refused",
        "garbage",
        "unknown",
        "changes_mode",
        "too_large",
        "exit_in_initialize",
        "exit_in_turn",
        "old",
        "signed_out",
        "missing",
        "terminal",
    ] {
        let program = match name {
            "missing" => "/nonexistent/agent",
            _ => AGENT,
        };
        out += &format!("[vendors.{name}]\ncommand = {program:?}\nargs = [{name:?}]\n");
        if name != "terminal" {
            out += "acp_mode = \"ask\"\n";
        }
    }
    let modes =
        "acp_mode = \"ask\"\nacp_modes = { deny = \"plan\", ask = \"ask\", edit = \"write\"";
    out += &format!("[vendors.modes]\ncommand = {AGENT:?}\nargs = [\"modes\"]\n{modes} }}\n");
    out += &format!(
        "[vendors.modes_slow]\ncommand = {AGENT:?}\nargs = [\"modes_slow\"]\n{modes} }}\n"
    );
    // This agent does not have the mode that its user gave to `deny`.
    out +=
        &format!("[vendors.modes_few]\ncommand = {AGENT:?}\nargs = [\"modes_few\"]\n{modes} }}\n");
    out += "[vendors.modes_ask]\ncommand = \"/bin/false\"\nacp_mode = \"ask\"\nacp_modes = { ask = \"ask\" }\n";
    out
}

struct Daemon {
    root: PathBuf,
    child: Child,
}
impl Daemon {
    fn start(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("turns-{name}-{}", std::process::id()));
        let folder = root.join(".config/poimen");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("config.toml"), config()).unwrap();
        for path in [&folder, &folder.join("config.toml")] {
            let mode = if path.is_dir() { 0o700 } else { 0o600 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
        let daemon = Self {
            child: Self::spawn(&root),
            root,
        };
        assert!(daemon.run(&["workspace", "new"]).status.success());
        daemon
    }
    /// The user's file with `more` in front of its tables.
    fn configure(&self, more: &str) {
        let config = config().replacen('\n', &format!("\n{more}\n"), 1);
        fs::write(self.root.join(".config/poimen/config.toml"), config).unwrap();
    }
    fn isolate<'a>(root: &Path, command: &'a mut Command) -> &'a mut Command {
        command
            .env_clear()
            .env("PATH", TOOL_PATH)
            .env("HOME", root)
            .stdin(Stdio::null())
    }
    fn spawn(root: &Path) -> Child {
        Self::spawn_with_path(root, TOOL_PATH)
    }
    fn spawn_with_path(root: &Path, path: &str) -> Child {
        let child = Self::isolate(root, &mut Command::new(BIN))
            .env("PATH", path)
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
    fn state(&self) -> PathBuf {
        fn find(dir: &Path) -> Option<PathBuf> {
            let mut all = fs::read_dir(dir).unwrap().flatten().map(|e| e.path());
            all.find_map(|path| match path.is_dir() {
                true => find(&path),
                false => path.ends_with("state.db").then_some(path),
            })
        }
        find(&self.root.join(".local/state")).unwrap()
    }
    fn crash(&mut self, down: Duration) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        thread::sleep(down);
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
    fn try_call(&self, op: Operation) -> Result<Reply, String> {
        self.raw_call(op).map_err(|e| match e {
            ControlError::Rejected { code, .. } => code,
            other => panic!("{other}"),
        })
    }
    fn raw_call(&self, op: Operation) -> Result<Reply, ControlError> {
        let end = Instant::now() + Duration::from_secs(10);
        ControlClient::connect_until(&self.root.join("run/daemon.sock"), end)
            .unwrap()
            .call_until(op, end)
    }
    fn call(&self, op: Operation) -> Reply {
        self.try_call(op).unwrap()
    }
    /// The new state of the message, or the code of the refusal.
    fn message(&self, op: Operation) -> String {
        match self.try_call(op) {
            Ok(Reply::ThreadMessage { message }) => message.state,
            Err(code) => code,
            other => panic!("{other:?}"),
        }
    }
    fn send_as(&self, thread: Uuid, request_id: Uuid, vendor: Option<&str>, text: &str) -> String {
        self.message(Operation::ThreadSend {
            thread,
            request_id,
            vendor: vendor.map(str::to_owned),
            text: text.into(),
        })
    }
    fn send(&self, thread: Uuid, scenario: &str, text: &str) -> String {
        self.send_as(thread, Uuid::now_v7(), Some(scenario), text)
    }
    fn steer(&self, thread: Uuid, turn: Uuid, request_id: Uuid, text: &str) -> String {
        self.message(Operation::ThreadSteer {
            thread,
            turn,
            request_id,
            text: text.into(),
        })
    }
    /// Every request of the thread after waiting for `count` without an answer.
    fn asked(&self, thread: Uuid, count: usize) -> Vec<ThreadRequest> {
        let read = |thread, resolved| {
            let (after, wait_ms) = (0, 0);
            let Reply::ThreadRequests { page } = self.call(Operation::ThreadRequests {
                thread,
                resolved,
                after,
                wait_ms,
            }) else {
                panic!()
            };
            page.requests
        };
        until("not asked", || {
            let pending = read(None, false);
            pending.iter().filter(|r| r.thread == thread).count() == count
                && self.info(thread).requests == count as u32
        });
        read(Some(thread), true)
    }
    fn answer(
        &self,
        request: &ThreadRequest,
        request_id: Uuid,
        answer: RequestAnswer,
    ) -> Result<RequestDecision, ControlError> {
        let answer = Operation::ThreadAnswer {
            thread: request.thread,
            request: request.request,
            request_id,
            answer,
        };
        match self.raw_call(answer)? {
            Reply::ThreadRequest { request } => Ok(request.decision.unwrap()),
            other => panic!("{other:?}"),
        }
    }
    fn interrupt(&self, thread: Uuid, turn: Uuid) -> String {
        self.message(Operation::ThreadInterrupt { thread, turn })
    }
    fn queue(&self, thread: Uuid) -> ThreadQueue {
        let read = Operation::ThreadQueue {
            thread,
            after: 0,
            seen: None,
            wait_ms: 0,
        };
        let Reply::ThreadQueue { queue } = self.call(read) else {
            panic!()
        };
        queue
    }
    fn waiting(&self, thread: Uuid) -> Vec<String> {
        let queue = self.queue(thread).messages.into_iter();
        queue.map(|m| m.text).collect()
    }
    fn resume(&self, thread: Uuid) {
        let version = self.queue(thread).version;
        self.call(Operation::ThreadQueueResume { thread, version });
    }
    fn info(&self, thread: Uuid) -> ThreadInfo {
        let Reply::Thread { thread } = self.call(Operation::ThreadGet { thread }) else {
            panic!()
        };
        thread
    }
    /// Let the agent of `steps` finish this message.
    fn step(&self, text: &str) {
        fs::write(self.root.join(text), "").unwrap();
    }
    /// The agents of this daemon, by the folder where they work.
    fn agents(&self, scenario: &str) -> usize {
        self.pids(scenario).len()
    }
    fn pids(&self, scenario: &str) -> Vec<u32> {
        let end = format!("fake-agent/acp {scenario}");
        command_lines()
            .iter()
            .filter(|(_, c)| c.ends_with(&end) && !c.contains("holder"))
            .filter(|(pid, _)| {
                poimen_local::process::working_dir(*pid).is_some_and(|d| d == self.root)
            })
            .map(|(pid, _)| *pid)
            .collect()
    }
    fn thread(&self) -> Uuid {
        self.thread_with(None, None).unwrap()
    }
    fn thread_with(
        &self,
        role: Option<&str>,
        mode: Option<PermissionMode>,
    ) -> Result<Uuid, String> {
        self.thread_in(&self.root, role, mode)
    }
    fn thread_in(
        &self,
        cwd: &Path,
        role: Option<&str>,
        mode: Option<PermissionMode>,
    ) -> Result<Uuid, String> {
        let request_id = Uuid::now_v7();
        self.try_call(Operation::ThreadCreate {
            workspace: "w1".into(),
            request_id,
            title: "talk".into(),
            cwd: GitPath::new(cwd.as_os_str().as_encoded_bytes()),
            role: role.map(str::to_owned),
            mode,
            account: None,
        })?;
        Ok(request_id)
    }
    fn access(&self, thread: Uuid) -> ThreadAccess {
        let vendor = None;
        let Reply::ThreadAccess { access } = self.call(Operation::ThreadAccess { thread, vendor })
        else {
            panic!()
        };
        *access
    }
    /// What changed, or the code of the refusal.
    fn set_mode(&self, thread: Uuid, mode: PermissionMode) -> Result<ThreadAccess, String> {
        match self.try_call(Operation::ThreadSetMode { thread, mode })? {
            Reply::ThreadAccess { access } => Ok(*access),
            other => panic!("{other:?}"),
        }
    }
    /// The processes with this daemon's folder in their arguments, and the agent.
    fn processes(&self) -> usize {
        let run = self.root.join("run/").display().to_string();
        let all = command_lines();
        all.iter().filter(|(_, c)| c.contains(&run)).count()
    }
    fn changes(&self, thread: Uuid) -> Vec<ThreadChange> {
        let (mut out, mut after) = (vec![], 0);
        loop {
            let read = Operation::ThreadRead {
                thread,
                after,
                wait_ms: 0,
            };
            let Reply::ThreadEvents { page } = self.call(read) else {
                panic!()
            };
            let Some(last) = page.events.last() else {
                return out;
            };
            after = last.seq;
            out.extend(page.events.into_iter().map(|e| e.change));
        }
    }
    fn endings(&self, thread: Uuid) -> Vec<Ending> {
        let changes = self.changes(thread).into_iter();
        changes
            .filter_map(|c| match c {
                ThreadChange::TurnEnded { ending } => Some(ending),
                _ => None,
            })
            .collect()
    }
    fn text(&self, thread: Uuid, wanted: ItemKind) -> String {
        let mut open = vec![];
        let mut out = String::new();
        for change in self.changes(thread) {
            match change {
                ThreadChange::ItemOpened { item, kind, .. } if kind == wanted => open.push(item),
                ThreadChange::ItemText { item, text } if open.contains(&item) => {
                    out.push_str(&text)
                }
                _ => {}
            }
        }
        out
    }
    /// Run one turn to its end in a new thread.
    fn turn(&self, scenario: &str) -> (Uuid, Ending) {
        let thread = self.thread();
        assert_eq!(
            self.send(thread, scenario, "world"),
            "working",
            "{scenario}"
        );
        until(&format!("{scenario} did not end"), || {
            !self.endings(thread).is_empty()
        });
        (thread, self.endings(thread)[0])
    }
    fn says(&self, thread: Uuid, text: &str) {
        until("nothing said", || {
            self.text(thread, ItemKind::AgentMessage) == text
        });
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        for n in 1..=30 {
            if self.processes() == 0 {
                break;
            }
            let _ = self.run(&["stop", &format!("s{n}")]);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn holds(dir: &Path, word: &str) -> bool {
    fs::read_dir(dir).unwrap().flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            return holds(&path, word);
        }
        let bytes = fs::read(&path).unwrap_or_default();
        bytes.windows(word.len()).any(|w| w == word.as_bytes())
    })
}

#[test]
fn two_turns_use_the_same_agent() {
    let d = Daemon::start("complete");
    let (thread, ending) = d.turn("complete");
    assert_eq!(ending, Ending::Done);
    assert_eq!(d.text(thread, ItemKind::AgentMessage), "Hello worldDone.");
    assert_eq!(d.text(thread, ItemKind::ToolCall), "echo hi");
    assert_eq!(d.text(thread, ItemKind::ToolResult), "hi\n");
    let agents = d.processes();
    assert!(agents > 0);
    // Another program cannot take over a conversation that is in use.
    assert_eq!(d.send(thread, "limit", "x"), "conflict");
    assert_eq!(d.send(thread, "complete", "again"), "working");
    until("no second turn", || d.endings(thread).len() == 2);
    assert_eq!(d.endings(thread), [Ending::Done, Ending::Done]);
    let said = d.text(thread, ItemKind::AgentMessage);
    assert_eq!(said, "Hello worldDone.Hello againDone.");
    assert_eq!(d.processes(), agents);
    // Both turns reported their tokens; nobody named a model or a cost.
    let out = d.run(&["thread", "usage", &thread.to_string()]);
    assert!(out.status.success(), "{out:?}");
    let usage: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let usage = &usage["usage"];
    assert_eq!(usage["turns"].as_array().unwrap().len(), 2);
    let total = &usage["totals"][0];
    assert_eq!(
        (total["turns"].as_u64(), total["total_tokens"].as_u64()),
        (Some(2), Some(20))
    );
    assert!(total.get("model").is_none() && total.get("session_cost").is_none());
    // Closing the agent leaves the conversation ready for another one.
    assert!(d.run(&["stop", "s1"]).status.success());
    until("the agent stayed", || !d.info(thread).agent);
    assert_eq!(d.processes(), 0);
    assert_eq!(d.send(thread, "complete", "third"), "working");
    until("the third turn did not end", || {
        d.endings(thread).len() == 3
    });
}

#[test]
fn a_failed_agent_ends_its_turn_and_its_processes_without_leaking_a_secret() {
    let d = Daemon::start("failed");
    let message = "The agent sent a message that Poimen does not understand.";
    let mode = "The agent did not confirm or did not keep its permission mode.";
    let ended = "The agent ended before its turn.";
    for (scenario, error) in [
        ("version", "The agent does not speak ACP version 1."),
        ("mode_refused", mode),
        ("garbage", message),
        ("unknown", message),
        ("changes_mode", mode),
        ("too_large", "The agent sent more than Poimen accepts."),
        ("exit_in_initialize", ended),
        ("exit_in_turn", LOST),
        (
            "old",
            "This agent is too old. Install codex-acp 2.18.0 or later.",
        ),
        ("signed_out", SIGN_IN),
    ] {
        let (thread, ending) = d.turn(scenario);
        assert_eq!(ending, Ending::Failed, "{scenario}");
        assert_eq!(d.text(thread, ItemKind::Error), error, "{scenario}");
        until(&format!("{scenario} left a process"), || d.processes() == 0);
        assert!(!holds(&d.root, SECRET), "{scenario}");
    }
    // The agent goes on after an error of the provider.
    let (thread, ending) = d.turn("secret");
    assert_eq!(ending, Ending::Failed);
    let error = d.text(thread, ItemKind::Error);
    assert_eq!(error, SIGN_IN);
    assert!(d.processes() > 0);
    until("the secret stayed", || !holds(&d.root, SECRET));
}

#[test]
fn refusals_and_cancellation_reach_the_agent() {
    let d = Daemon::start("refused");
    let (thread, ending) = d.turn("files");
    assert_eq!(ending, Ending::Done);
    let refused = "fs/read_text_fileterminal/create";
    assert_eq!(d.text(thread, ItemKind::Request), refused);
    let thread = d.thread();
    let turn = Uuid::now_v7();
    assert_eq!(d.interrupt(thread, turn), "not_found");
    assert_eq!(d.send_as(thread, turn, Some("cancel"), "x"), "working");
    d.says(thread, "working");
    assert_eq!(d.interrupt(thread, turn), "cancel_pending");
    until("not cancelled", || d.endings(thread) == [Ending::Cancelled]);
    assert_eq!(d.interrupt(thread, turn), "cancelled");
}

/// Saves the start of a turn as a daemon that dies before it sends the message.
/// Alone, it does nothing.
#[test]
fn turn_seeder() {
    let Some(run) = std::env::var_os("POIMEN_TEST_SEED") else {
        return;
    };
    let thread = std::env::var("POIMEN_TEST_THREAD").unwrap();
    let mut store = poimen_daemon::Store::open(Path::new(&run)).unwrap();
    let (thread, turn) = (thread.parse().unwrap(), Uuid::now_v7());
    let owner = std::env::var("POIMEN_TEST_OWNER").unwrap();
    let owner = MachineId::parse(&owner).unwrap();
    let sent = store.send_to_thread(&owner, thread, turn, "c", None, true, 1 << 30);
    assert!(sent.unwrap().1);
}

#[test]
fn a_turn_goes_on_after_a_crash_at_any_point_and_happens_once() {
    let mut d = Daemon::start("crash");
    let lines = |d: &Daemon, name: &str| fs::read_to_string(d.root.join(name)).unwrap_or_default();
    let heard = |d: &Daemon, text: &str| {
        until("not heard", || {
            lines(d, "heard").contains(&format!("prompt {text}\n"))
        });
    };
    let done = |d: &Daemon, thread, count| {
        until("not ended", || {
            let ends = d.endings(thread);
            assert!(ends.iter().all(|e| *e == Ending::Done), "{ends:?}");
            ends.len() == count
        });
    };
    // The agent has the message. Its tool and its turn end without a daemon.
    let (thread, turn) = (d.thread(), Uuid::now_v7());
    assert_eq!(d.send_as(thread, turn, Some("counts"), "a"), "working");
    heard(&d, "a");
    let agent = d.pids("counts");
    d.child.kill().unwrap();
    d.step("a");
    until("no effect", || lines(&d, "effects") == "a\n");
    d.crash(Duration::from_millis(200));
    done(&d, thread, 1);
    assert_eq!(d.send_as(thread, turn, None, "a"), "done");
    // Without a turn the agent also stays. Then it is in the middle of a tool.
    d.crash(Duration::ZERO);
    d.send(thread, "counts", "b");
    heard(&d, "b");
    assert_eq!(d.send(thread, "counts", "later"), "queued");
    for _ in 0..2 {
        d.crash(Duration::ZERO);
        assert_eq!(d.endings(thread).len(), 1);
    }
    d.step("b");
    done(&d, thread, 2);
    // What waits needs the user after a restart.
    assert_eq!(d.waiting(thread), ["later"]);
    assert!(d.info(thread).paused);
    // The message did not leave.
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    let db = rusqlite::Connection::open(d.state()).unwrap();
    let find = "SELECT owner_machine FROM resources WHERE uid=?1";
    let owner: String = db
        .query_row(find, [thread.to_string()], |r| r.get(0))
        .unwrap();
    drop(db);
    let mut seed = Command::new(std::env::current_exe().unwrap());
    let seeded = Daemon::isolate(&d.root, &mut seed)
        .args(["--exact", "turn_seeder"])
        .env("POIMEN_TEST_SEED", d.root.join("run"))
        .env("POIMEN_TEST_THREAD", thread.to_string())
        .env("POIMEN_TEST_OWNER", owner)
        .output()
        .unwrap();
    assert!(seeded.status.success(), "{seeded:?}");
    d.crash(Duration::ZERO);
    heard(&d, "c");
    d.crash(Duration::ZERO);
    d.step("c");
    done(&d, thread, 3);
    d.says(thread, "<a><b><c>");
    assert_eq!(lines(&d, "effects"), "a\nb\nc\n");
    let all = "initialize \nsession/new \nsession/set_mode \n\
               session/prompt a\nsession/prompt b\nsession/prompt c\n";
    assert_eq!(lines(&d, "heard"), all);
    assert_eq!(d.pids("counts"), agent);
    // An agent that is still starting gets its first message later.
    let early = d.thread();
    d.send(early, "slow_start", "x");
    until("no agent", || d.agents("slow_start") == 1);
    d.crash(Duration::ZERO);
    d.step("start");
    done(&d, early, 1);
    d.says(early, "Hello xDone.");
}

#[test]
fn a_lost_holder_ends_the_turn_and_an_answer_without_a_proof_says_so() {
    let mut d = Daemon::start("holder");
    let kill_holder = |d: &Daemon| {
        let run = d.root.join("run/").display().to_string();
        let all = command_lines().into_iter();
        let holders: Vec<_> = all
            .filter(|(_, c)| c.contains(&run) && c.ends_with(" quiet_after"))
            .map(|(pid, _)| pid.to_string())
            .collect();
        assert_eq!(holders.len(), 1);
        let killed = Command::new("kill").arg("-9").args(&holders).status();
        assert!(killed.unwrap().success());
    };
    for (answered, down, state) in [
        (false, false, "cancelled"),
        (true, false, "unconfirmed"),
        (true, true, "unconfirmed"),
    ] {
        let (thread, turn) = (d.thread(), Uuid::now_v7());
        d.send_as(thread, turn, Some("quiet_after"), "x");
        let asked = d.asked(thread, 1).remove(0);
        let id = Uuid::now_v7();
        if answered {
            d.answer(&asked, id, option("yes")).unwrap();
        }
        if down {
            d.child.kill().unwrap();
        }
        kill_holder(&d);
        if down {
            d.crash(Duration::ZERO);
        }
        until("not failed", || d.endings(thread) == [Ending::Failed]);
        assert_eq!(d.asked(thread, 0)[0].state, state);
        assert_eq!(d.text(thread, ItemKind::Error), LOST);
        // Nothing is sent again.
        assert_eq!(d.answer(&asked, id, option("yes")).is_ok(), answered);
        assert_eq!(d.send_as(thread, turn, None, "x"), "failed");
        assert_eq!(d.text(thread, ItemKind::UserMessage), "x");
        // Without a holder the agent ends when it wants to say something.
        d.step("go");
        until("the agent stayed", || d.agents("quiet_after") == 0);
        fs::remove_file(d.root.join("go")).unwrap();
    }
}

#[test]
fn a_second_daemon_cannot_use_the_conversations_of_the_first() {
    let mut d = Daemon::start("second");
    let thread = d.thread();
    d.send(thread, "counts", "a");
    until("not heard", || d.agents("counts") == 1);
    let agent = d.pids("counts");
    let mut other = Command::new(BIN);
    let mut other = Daemon::isolate(&d.root, &mut other)
        .arg("--runtime-dir")
        .arg(d.root.join("run"))
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("the second daemon stayed", || {
        other.try_wait().unwrap().is_some()
    });
    assert!(!other.wait().unwrap().success());
    // Nor does one that gets past the socket: the state has its own lock.
    let mut seed = Command::new(std::env::current_exe().unwrap());
    let seeded = Daemon::isolate(&d.root, &mut seed)
        .args(["--exact", "turn_seeder"])
        .env("POIMEN_TEST_SEED", d.root.join("run"))
        .env("POIMEN_TEST_THREAD", thread.to_string())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&seeded.stdout);
    assert!(said.contains("state writer unavailable"), "{said}");
    assert!(d.child.try_wait().unwrap().is_none());
    d.step("a");
    until("not ended", || d.endings(thread) == [Ending::Done]);
    assert_eq!(d.pids("counts"), agent);
    let effects = fs::read_to_string(d.root.join("effects")).unwrap();
    assert_eq!(effects, "a\n");
}

#[test]
fn an_agent_whose_state_cannot_be_read_is_stopped() {
    let mut d = Daemon::start("unreadable");
    let (thread, turn) = (d.thread(), Uuid::now_v7());
    d.send_as(thread, turn, Some("steps"), "one");
    d.says(thread, "<one>");
    assert_eq!(d.send(thread, "steps", "two"), "queued");
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    let db = rusqlite::Connection::open(d.state()).unwrap();
    db.execute("UPDATE thread_connections SET state='{}'", [])
        .unwrap();
    drop(db);
    d.crash(Duration::ZERO);
    until("not failed", || d.endings(thread) == [Ending::Failed]);
    let why = "Poimen restarted and could not go on with this turn. \
        Check what the agent did before you send the message again.";
    assert_eq!(d.text(thread, ItemKind::Error), why);
    until("an agent stayed", || d.processes() == 0);
    // The same request does not send it again, and another agent goes on.
    assert_eq!(d.send_as(thread, turn, None, "one"), "failed");
    assert_eq!(d.waiting(thread), ["two"]);
    d.step("two");
    d.resume(thread);
    until("not resumed", || d.endings(thread).len() == 2);
    assert_eq!(d.text(thread, ItemKind::AgentMessage), "<one><two>");
}

#[test]
fn an_agent_from_before_a_crash_is_gone_before_the_next_one_starts() {
    let mut d = Daemon::start("before");
    // This one ends on its own while nobody reads it.
    let alone = d.thread();
    assert_eq!(d.send(alone, "exit_later", "x"), "working");
    d.says(alone, "working");
    // This one takes its time to stop, also when the user closes it.
    let (slow, _) = d.turn("stubborn");
    // On a slow machine it can be gone before the message arrives. The checks below still hold.
    let send_slow = |d: &Daemon| {
        let sent = d.send(slow, "stubborn", "x");
        assert!(
            sent == "queued" || cfg!(target_os = "macos") && sent == "working",
            "{sent}"
        );
    };
    // Whether a new daemon would go on with the agent.
    let db = rusqlite::Connection::open(d.state()).unwrap();
    let saved = |thread: Uuid| -> u32 {
        let find = "SELECT count(*) FROM thread_connections JOIN thread_attempts
             ON uid=attempt_uid WHERE thread_uid=?1";
        db.query_row(find, [thread.to_string()], |r| r.get(0))
            .unwrap()
    };
    d.call(Operation::ThreadClose { thread: slow });
    assert_eq!(saved(slow), 0);
    send_slow(&d);
    until("not sent after closing", || {
        assert!(d.agents("stubborn") <= 1);
        d.endings(slow).len() == 2
    });
    // What waited for a new agent also stops at a restart.
    let (closed, _) = d.turn("stubborn_too");
    // It talks until the end, and that does not save its state again.
    assert_eq!(saved(closed), 1);
    d.call(Operation::ThreadClose { thread: closed });
    // It is stopped by force soon, so a slow machine has no time to lose here.
    assert_eq!(d.send(closed, "stubborn_too", "x"), "queued");
    // Freeze the crash boundary while the acknowledged message is still queued.
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    assert_eq!(saved(closed), 0);
    let queue: (bool, u32) = db.query_row(
        "SELECT paused, (SELECT count(*) FROM thread_messages WHERE thread_uid=?1 AND state='queued')
         FROM thread_queues WHERE thread_uid=?1",
        [closed.to_string()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap();
    assert_eq!(queue, (false, 1));
    thread::sleep(Duration::from_millis(1500));
    d.child = Daemon::spawn(&d.root);
    assert!(d.info(closed).paused);
    // The one without a turn is still there.
    assert_eq!(d.send(slow, "stubborn", "x"), "working");
    until("no new turn", || {
        assert!(d.agents("stubborn") <= 1);
        d.endings(slow) == [Ending::Done; 3]
    });
    // Closing it is not forgotten, and what the other one said is not lost.
    until("a closed agent stayed", || d.agents("stubborn_too") == 0);
    until("not failed", || d.endings(alone) == [Ending::Failed]);
    d.says(alone, "workingnobody reads this");
    assert_eq!(d.waiting(closed), ["x"]);
}

fn option(id: &str) -> RequestAnswer {
    RequestAnswer::Option { id: id.into() }
}
/// The code of the refusal, without anybody who answered before.
fn code(answer: Result<RequestDecision, ControlError>) -> String {
    match answer {
        Err(ControlError::Rejected { code, .. }) => code,
        other => panic!("{other:?}"),
    }
}

#[test]
fn of_many_answers_at_once_the_agent_gets_one_and_the_others_see_it() {
    let d = Daemon::start("answers");
    let thread = d.thread();
    // Whoever waits for requests is told.
    let follow = Operation::ThreadRequests {
        thread: None,
        resolved: false,
        after: 0,
        wait_ms: 10_000,
    };
    let page = thread::scope(|s| {
        let watcher = s.spawn(|| d.call(follow));
        assert_eq!(d.send(thread, "permission", "touch file"), "working");
        watcher.join().unwrap()
    });
    let Reply::ThreadRequests { page } = page else {
        panic!()
    };
    let request = &page.requests[0];
    let Ask::Permission {
        title,
        detail,
        options,
        ..
    } = &request.ask
    else {
        panic!()
    };
    assert_eq!(title, "Terminal");
    assert!(detail.contains("touch file"), "{detail}");
    let names: Vec<_> = options.iter().map(|o| (&*o.id, &*o.name)).collect();
    let offered = [("yes", "Allow"), ("always", "Allow all"), ("no", "Reject")];
    assert_eq!(names, offered);
    let other = d.answer(request, Uuid::now_v7(), option("Allow"));
    assert_eq!(code(other), "invalid_option");
    assert_eq!(d.text(thread, ItemKind::AgentMessage), "");

    let start = std::sync::Barrier::new(9);
    let answers: Vec<_> = thread::scope(|s| {
        let clients: Vec<_> = (0..9)
            .map(|n| {
                let (d, start) = (&d, &start);
                s.spawn(move || {
                    let answer = match n % 3 {
                        0 => option("yes"),
                        1 => option("always"),
                        _ => RequestAnswer::Reject,
                    };
                    let id = Uuid::now_v7();
                    start.wait();
                    (id, answer.clone(), d.answer(request, id, answer))
                })
            })
            .collect();
        clients.into_iter().map(|c| c.join().unwrap()).collect()
    });
    let won: Vec<_> = answers.iter().filter(|a| a.2.is_ok()).collect();
    let [(id, answer, Ok(decision))] = &won[..] else {
        panic!("{answers:?}")
    };
    assert_eq!(decision.request_id, *id);
    assert!(decision.by.ends_with("/operator") && decision.at_ms >= request.asked_at_ms);
    for (_, _, other) in answers.iter().filter(|a| a.0 != *id) {
        assert!(matches!(other, Err(ControlError::Answered(first)) if first == decision));
    }
    until("not ended", || d.endings(thread) == [Ending::Done]);
    let chosen = decision.option.as_deref().unwrap();
    let said = format!("<{chosen}>Hello touch fileDone.");
    assert_eq!(d.text(thread, ItemKind::AgentMessage), said);
    // Only the same order is the same answer, also after the turn.
    let again = d.answer(request, *id, answer.clone()).unwrap();
    assert_eq!(again, *decision);
    let last = &d.asked(thread, 0)[0];
    assert_eq!((&*last.state, &last.decision), ("answered", &Some(again)));
}

#[test]
fn a_request_can_always_be_rejected_and_several_can_wait() {
    let d = Daemon::start("reject");
    let new = Uuid::now_v7;
    let two = d.thread();
    d.send(two, "two_permissions", "x");
    let asked = d.asked(two, 2);
    // In another order than they came.
    let no = d.answer(&asked[1], new(), RequestAnswer::Reject).unwrap();
    assert_eq!(no.option.as_deref(), Some("no"));
    d.says(two, "second<no>");
    assert_eq!(d.asked(two, 1).len(), 2);
    d.answer(&asked[0], new(), option("yes")).unwrap();
    until("not ended", || d.endings(two) == [Ending::Done]);
    let ends = |thread, wanted: &str| {
        let changes = d.changes(thread);
        changes.into_iter().find_map(|c| match c {
            ThreadChange::ItemClosed { item, ending } if item == wanted => Some(ending),
            _ => None,
        })
    };
    assert_eq!(ends(two, &asked[0].item), Some(Ending::Done));
    assert_eq!(ends(two, &asked[1].item), Some(Ending::Failed));

    // Without an option for it, the agent only hears that there is no answer.
    let only = d.thread();
    d.send(only, "only_allow", "x");
    let asked = d.asked(only, 1);
    let no = d.answer(&asked[0], new(), RequestAnswer::Reject).unwrap();
    assert_eq!(no.option, None);
    until("not ended", || d.endings(only) == [Ending::Done]);
    let said = d.text(only, ItemKind::AgentMessage);
    assert!(said.starts_with("<cancelled>"), "{said}");
    // A request is only of its own conversation.
    let mut foreign = asked[0].clone();
    foreign.thread = two;
    assert_eq!(code(d.answer(&foreign, new(), option("yes"))), "not_found");
}

#[test]
fn a_request_that_nobody_needs_any_more_cannot_be_approved() {
    let mut d = Daemon::start("withdrawn");
    let refused = |d: &Daemon, asked: &ThreadRequest| {
        let now = d.asked(asked.thread, 0);
        let now = now.iter().find(|r| r.request == asked.request).unwrap();
        assert_eq!((&*now.state, &now.decision), ("cancelled", &None));
        for answer in [option("yes"), RequestAnswer::Reject] {
            assert_eq!(code(d.answer(asked, Uuid::now_v7(), answer)), "conflict");
        }
    };
    // The user stops the turn.
    let (thread, turn) = (d.thread(), Uuid::now_v7());
    d.send_as(thread, turn, Some("permission"), "x");
    let asked = d.asked(thread, 1);
    assert_eq!(asked[0].turn, turn);
    d.interrupt(thread, turn);
    refused(&d, &asked[0]);
    until("not cancelled", || d.endings(thread) == [Ending::Cancelled]);
    d.says(thread, "stopping <cancelled>");
    // The user closes the agent.
    d.send(thread, "permission", "x");
    let asked = d.asked(thread, 1);
    d.call(Operation::ThreadClose { thread });
    refused(&d, asked.last().unwrap());
    // The agent withdraws one, and ends its turn without waiting for another.
    let thread = d.thread();
    d.send(thread, "withdraws", "x");
    let first = d.asked(thread, 1);
    d.step("withdraw");
    until("the second", || {
        d.asked(thread, 1).last().unwrap().request != first[0].request
    });
    let all = d.asked(thread, 1);
    assert_eq!((all.len(), &*all[0].state), (2, "cancelled"));
    d.step("leave");
    until("not ended", || d.endings(thread) == [Ending::Done]);
    all.iter().for_each(|r| refused(&d, r));
    // Its process is gone, with the daemon looking and without it.
    for crash in [false, true] {
        let thread = d.thread();
        d.send(thread, "permission", "x");
        let asked = d.asked(thread, 1);
        let agent = d.pids("permission");
        assert_eq!(agent.len(), 1);
        if crash {
            d.child.kill().unwrap();
        }
        assert!(
            Command::new("kill")
                .arg("-9")
                .arg(agent[0].to_string())
                .status()
                .unwrap()
                .success()
        );
        if crash {
            d.crash(Duration::ZERO);
        }
        until("not failed", || d.endings(thread) == [Ending::Failed]);
        refused(&d, &asked[0]);
        until("the agent stayed", || d.pids("permission").is_empty());
    }
}

#[test]
fn a_request_and_its_agent_survive_a_restart_and_the_answer_arrives_once() {
    let mut d = Daemon::start("survives");
    let new = Uuid::now_v7;
    let started = |d: &Daemon| {
        let thread = d.thread();
        d.send(thread, "quiet_after", "x");
        let asked = d.asked(thread, 1).remove(0);
        (thread, asked, d.pids("quiet_after"))
    };
    // Twice without an answer, and with another message that waits.
    let (thread, asked, agent) = started(&d);
    d.send(thread, "quiet_after", "later");
    for _ in 0..2 {
        d.crash(Duration::from_millis(200));
        assert_eq!(d.asked(thread, 1), std::slice::from_ref(&asked));
        assert_eq!(d.pids("quiet_after"), agent);
    }
    // The daemon dies when the agent already has the answer.
    let answer = d.answer(&asked, new(), option("yes")).unwrap();
    d.crash(Duration::ZERO);
    let other = d.answer(&asked, new(), RequestAnswer::Reject);
    assert!(matches!(other, Err(ControlError::Answered(first)) if first == answer));
    assert_eq!(d.pids("quiet_after"), agent);
    d.step("go");
    d.says(thread, "<yes>");
    until("not ended", || d.endings(thread) == [Ending::Done]);
    assert_eq!(d.waiting(thread), ["later"]);
    // The lines after the answer are not taken for repeated ones.
    d.resume(thread);
    let later = d.asked(thread, 1).remove(1);
    d.answer(&later, new(), RequestAnswer::Reject).unwrap();
    d.says(thread, "<yes><no>");
    assert_eq!(d.pids("quiet_after"), agent);
    fs::remove_file(d.root.join("go")).unwrap();

    // It dies after saving the answer and before sending it.
    d.call(Operation::ThreadClose { thread });
    until("the agent stayed", || !d.info(thread).agent);
    let (thread, asked, _) = started(&d);
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    let db = rusqlite::Connection::open(d.state()).unwrap();
    let state: String = db
        .query_row("SELECT state FROM thread_connections", [], |r| r.get(0))
        .unwrap();
    let mut state: serde_json::Value = serde_json::from_str(&state).unwrap();
    state["acp"]["asked"] = serde_json::json!({});
    let chosen = r#"{"jsonrpc":"2.0","id":"ask-1","result":{"outcome":{"outcome":"selected","optionId":"always"}}}"#;
    state["lines"] = serde_json::json!([chosen]);
    let decision = serde_json::json!({"request_id": new(), "accepted": true, "option": "always", "by": "me", "at_ms": 1});
    db.execute(
        "UPDATE thread_connections SET state=?1",
        [state.to_string()],
    )
    .unwrap();
    db.execute(
        "UPDATE thread_requests SET state='answered',decision=?1 WHERE uid=?2",
        [decision.to_string(), asked.request.to_string()],
    )
    .unwrap();
    drop(db);
    d.crash(Duration::ZERO);
    d.step("go");
    d.says(thread, "<always>");
    until("not ended", || d.endings(thread) == [Ending::Done]);
    // The next turn uses the same agent, with its numbers in order.
    let agent = d.pids("quiet_after");
    d.send(thread, "quiet_after", "again");
    let again = d.asked(thread, 1).remove(1);
    d.answer(&again, new(), RequestAnswer::Reject).unwrap();
    d.says(thread, "<always><no>");
    assert_eq!(d.pids("quiet_after"), agent);
}

#[test]
fn a_question_takes_only_the_form_of_the_agent_and_the_words_are_not_kept_twice() {
    let mut d = Daemon::start("question");
    let new = Uuid::now_v7;
    let form = |content: serde_json::Value| RequestAnswer::Form {
        content: content.as_object().unwrap().clone(),
    };
    let thread = d.thread();
    d.send(thread, "question", "x");
    let asked = d.asked(thread, 1).remove(0);
    let Ask::Question { message, schema } = &asked.ask else {
        panic!()
    };
    assert_eq!(message, "Which?");
    let offered = &schema["properties"]["color"]["oneOf"];
    assert_eq!(offered[1]["title"], "Blue");
    for bad in [
        form(serde_json::json!({"color": "green"})),
        form(serde_json::json!({"other": "x"})),
        option("blue"),
    ] {
        assert_eq!(code(d.answer(&asked, new(), bad)), "invalid_answer");
    }
    d.crash(Duration::ZERO);
    let id = new();
    let good = form(serde_json::json!({"color": "blue", "other": SECRET}));
    let decision = d.answer(&asked, id, good.clone()).unwrap();
    assert!(decision.accepted && decision.option.is_none());
    until("not ended", || d.endings(thread) == [Ending::Done]);
    d.says(
        thread,
        &format!("{{\"color\": \"blue\", \"other\": \"{SECRET}\"}}"),
    );
    assert_eq!(d.answer(&asked, id, good).unwrap(), decision);
    let changed = d.answer(&asked, id, form(serde_json::json!({"color": "red"})));
    assert!(matches!(changed, Err(ControlError::Answered(_))));
    let last = d.asked(thread, 0);
    assert!(!format!("{last:?}").contains(SECRET));
    // The user does not want to answer.
    d.send(thread, "question", "x");
    let asked = d.asked(thread, 1).remove(1);
    let no = d.answer(&asked, new(), RequestAnswer::Reject).unwrap();
    assert!(!no.accepted);
    until("not ended", || d.endings(thread).len() == 2);
    let said = d.text(thread, ItemKind::AgentMessage);
    assert!(said.ends_with("\"decline\""), "{said}");
    // And a form is not an answer to a permission.
    let other = d.thread();
    d.send(other, "permission", "x");
    let asked = d.asked(other, 1).remove(0);
    let wrong = d.answer(&asked, new(), form(serde_json::json!({})));
    assert_eq!(code(wrong), "invalid_answer");
}

#[test]
fn what_happens_while_a_request_waits_also_survives_a_restart() {
    let mut d = Daemon::start("meanwhile");
    let (two, new) = (d.thread(), Uuid::now_v7);
    d.send(two, "two_permissions", "x");
    let asked = d.asked(two, 2);
    d.answer(&asked[1], new(), RequestAnswer::Reject).unwrap();
    d.says(two, "second<no>");
    // This agent got a correction and did not confirm it yet.
    let (corrected, turn, id) = (d.thread(), new(), new());
    d.send_as(corrected, turn, Some("steer_asks"), "x");
    let request = d.asked(corrected, 1).remove(0);
    assert_eq!(d.steer(corrected, turn, id, "left"), "delivering");
    d.crash(Duration::ZERO);
    d.answer(&asked[0], new(), option("yes")).unwrap();
    until("not ended", || d.endings(two) == [Ending::Done]);
    d.step("go");
    until("not delivered", || {
        d.steer(corrected, turn, id, "left") == "delivered"
    });
    d.answer(&request, new(), option("yes")).unwrap();
    until("not ended", || d.endings(corrected) == [Ending::Done]);
    d.says(corrected, "<yes>");
}

#[test]
fn a_turn_can_be_interrupted_before_and_after_a_restart() {
    let mut d = Daemon::start("after");
    let (thread, turn) = (d.thread(), Uuid::now_v7());
    d.send_as(thread, turn, Some("permission"), "x");
    let asked = d.asked(thread, 1);
    d.crash(Duration::ZERO);
    d.interrupt(thread, turn);
    until("not cancelled", || d.endings(thread) == [Ending::Cancelled]);
    let late = d.answer(&asked[0], Uuid::now_v7(), option("yes"));
    assert_eq!(code(late), "conflict");
    // The agent goes on after the answer.
    let (thread, turn) = (d.thread(), Uuid::now_v7());
    d.send_as(thread, turn, Some("goes_on"), "x");
    let asked = d.asked(thread, 1);
    d.answer(&asked[0], Uuid::now_v7(), option("yes")).unwrap();
    d.says(thread, "<yes>");
    d.crash(Duration::ZERO);
    assert_eq!(d.interrupt(thread, turn), "cancel_pending");
    until("not ended", || d.endings(thread).len() == 1);
    // This one does not listen. It is still being stopped, until it is closed.
    let (thread, turn) = (d.thread(), Uuid::now_v7());
    d.send_as(thread, turn, Some("deaf"), "x");
    d.says(thread, "working");
    d.interrupt(thread, turn);
    d.crash(Duration::from_millis(300));
    assert_eq!((d.endings(thread), d.agents("deaf")), (vec![], 1));
    // It cannot ask for anything either.
    d.step("ask");
    d.says(thread, "working<cancelled>");
    assert_eq!(d.interrupt(thread, turn), "cancel_pending");
    d.call(Operation::ThreadClose { thread });
    until("not cancelled", || d.endings(thread) == [Ending::Cancelled]);
}

#[test]
fn an_agent_cannot_answer_for_the_user() {
    let d = Daemon::start("self");
    let thread = d.thread();
    d.send(thread, "self_approve", "x");
    let asked = d.asked(thread, 1);
    let (request, new) = (asked[0].request, Uuid::now_v7());
    // Written whole before the agent can see it.
    fs::write(d.root.join("part"), format!("{thread} {request} {new}")).unwrap();
    fs::rename(d.root.join("part"), d.root.join("asked")).unwrap();
    until("no verdict", || {
        !d.text(thread, ItemKind::AgentMessage).is_empty()
    });
    assert_eq!(
        d.text(thread, ItemKind::AgentMessage),
        "permission_denied\n"
    );
    assert_eq!(d.asked(thread, 1)[0].state, "pending");
    d.answer(&asked[0], new, RequestAnswer::Reject).unwrap();
    d.says(thread, "permission_denied\n<no>");
}

#[test]
fn what_cannot_be_sent_starts_nothing() {
    let d = Daemon::start("invalid");
    let thread = d.thread();
    assert_eq!(d.send(thread, "terminal", "x"), "not_structured");
    assert_eq!(d.send(thread, "nobody", "x"), "unknown_vendor");
    assert_eq!(d.send(thread, "missing", "x"), "agent_not_found");
    let vendor = Some("missing".into());
    let Reply::ThreadAccess { access } = d.call(Operation::ThreadAccess { thread, vendor }) else {
        panic!()
    };
    let problem = access.problem;
    assert_eq!(problem.as_deref(), Some("agent_not_found"));
    let new = Uuid::now_v7;
    assert_eq!(d.send_as(thread, new(), None, "x"), "vendor_required");
    assert_eq!(
        d.send_as(thread, Uuid::nil(), Some("complete"), "x"),
        "invalid_request"
    );
    assert_eq!(d.send(thread, "complete", ""), "invalid_request");
    let long = "\"".repeat(31 * 1024);
    assert_eq!(d.send(thread, "complete", &long), "message_too_large");
    assert_eq!(d.send(new(), "complete", "x"), "not_found");
    assert!(d.changes(thread).is_empty() && d.processes() == 0);
}

#[test]
fn the_same_order_never_sends_a_message_twice() {
    let d = Daemon::start("twice");
    let (thread, one, two) = (d.thread(), Uuid::now_v7(), Uuid::now_v7());
    let send = |uid, text| d.send_as(thread, uid, Some("steps"), text);
    for _ in 0..3 {
        assert_eq!(send(one, "one"), "working");
        assert_eq!(send(two, "two"), "queued");
    }
    assert_eq!(send(one, "other"), "conflict");
    assert_eq!(send(two, "other"), "conflict");
    // In another conversation it is not a new message either.
    assert_eq!(d.send_as(d.thread(), two, Some("steps"), "two"), "conflict");
    d.step("one");
    d.step("two");
    until("not both", || d.endings(thread).len() == 2);
    assert_eq!(
        (send(one, "one"), send(two, "two")),
        ("done".into(), "done".into())
    );
    assert_eq!(d.text(thread, ItemKind::AgentMessage), "<one><two>");
    assert_eq!(d.text(thread, ItemKind::UserMessage), "onetwo");
}

#[test]
fn two_clients_get_one_order_that_both_can_see() {
    let d = Daemon::start("clients");
    let thread = d.thread();
    assert_eq!(d.send(thread, "steps", "first"), "working");
    let seen = d.queue(thread).version;
    // Whoever follows the queue is told.
    let follow = Operation::ThreadQueue {
        thread,
        after: 0,
        seen: Some(seen),
        wait_ms: 10_000,
    };
    thread::scope(|s| {
        let watcher = s.spawn(|| d.call(follow));
        for client in ["a", "b"] {
            let d = &d;
            s.spawn(move || {
                for n in 0..8 {
                    let text = format!("{client}{n}");
                    d.step(&text);
                    assert_eq!(d.send(thread, "steps", &text), "queued");
                }
            });
        }
        let Reply::ThreadQueue { queue } = watcher.join().unwrap() else {
            panic!()
        };
        assert!(queue.version != seen && !queue.messages.is_empty());
    });
    let order = d.waiting(thread);
    assert_eq!(order.len(), 16);
    assert_eq!(order, d.waiting(thread));
    for client in ["a", "b"] {
        let own: Vec<_> = order.iter().filter(|t| t.starts_with(client)).collect();
        assert!(own.is_sorted());
    }
    d.step("first");
    until("not all", || d.endings(thread).len() == 17);
    let said = d.text(thread, ItemKind::UserMessage);
    assert_eq!(said, format!("first{}", order.concat()));
    assert!(d.waiting(thread).is_empty());
}

#[test]
fn an_interruption_keeps_the_queue_and_sends_none_of_it() {
    let d = Daemon::start("interrupt");
    // The agent never confirms this one, so it stays pending until it is closed.
    let (thread, turn) = (d.thread(), Uuid::now_v7());
    assert_eq!(d.send_as(thread, turn, Some("deaf"), "x"), "working");
    d.says(thread, "working");
    let next = Uuid::now_v7();
    assert_eq!(d.send_as(thread, next, None, "later"), "queued");
    assert_eq!(d.interrupt(thread, next), "conflict");
    for _ in 0..3 {
        assert_eq!(d.interrupt(thread, turn), "cancel_pending");
        thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(d.info(thread).phase, "cancel_pending");
    assert!(d.endings(thread).is_empty());
    let delete = || d.try_call(Operation::ThreadDelete { thread });
    assert_eq!(delete().unwrap_err(), "conflict");
    d.call(Operation::ThreadClose { thread });
    until("not closed", || !d.info(thread).agent);
    assert_eq!(d.endings(thread), [Ending::Cancelled]);
    assert_eq!(d.processes(), 0);
    thread::sleep(Duration::from_millis(300));
    let info = d.info(thread);
    assert_eq!((info.queued, info.paused, &*info.phase), (1, true, "idle"));
    // A new message goes now. The old one still waits after it.
    let now = Uuid::now_v7();
    assert_eq!(d.send_as(thread, now, None, "now"), "working");
    assert_eq!(d.send_as(thread, now, None, "now"), "working");
    assert_eq!(d.waiting(thread), ["later"]);
    d.call(Operation::ThreadClose { thread });
    until("not closed", || !d.info(thread).agent);
    assert_eq!(d.text(thread, ItemKind::UserMessage), "xnow");
    delete().unwrap();
}

#[test]
fn a_message_that_did_not_leave_yet_is_not_sent_after_an_interruption() {
    let d = Daemon::start("early");
    let (thread, turn) = (d.thread(), Uuid::now_v7());
    assert_eq!(
        d.send_as(thread, turn, Some("slow_start"), "early"),
        "working"
    );
    assert!(d.info(thread).agent);
    assert_eq!(d.interrupt(thread, turn), "cancelled");
    assert_eq!(d.send(thread, "slow_start", "second"), "working");
    d.step("start");
    until("no second turn", || d.endings(thread).len() == 2);
    assert_eq!(d.endings(thread), [Ending::Cancelled, Ending::Done]);
    let said = d.text(thread, ItemKind::AgentMessage);
    assert_eq!(said, "Hello secondDone.");
    // Nor when the agent gets ready with nothing else to do.
    fs::remove_file(d.root.join("start")).unwrap();
    let (alone, turn) = (d.thread(), Uuid::now_v7());
    d.send_as(alone, turn, Some("slow_start"), "early");
    assert_eq!(d.interrupt(alone, turn), "cancelled");
    d.step("start");
    thread::sleep(Duration::from_millis(500));
    assert!(d.info(alone).agent);
    assert_eq!(d.send(alone, "slow_start", "third"), "working");
    until("no third turn", || d.endings(alone).len() == 2);
    let said = d.text(alone, ItemKind::AgentMessage);
    assert_eq!(said, "Hello thirdDone.");
    // Closing it while it starts also works.
    let other = d.thread();
    fs::remove_file(d.root.join("start")).unwrap();
    assert_eq!(d.send(other, "slow_start", "x"), "working");
    d.call(Operation::ThreadClose { thread: other });
    until("not closed", || {
        d.endings(other) == [Ending::Cancelled] && !d.info(other).agent
    });
    assert_eq!(d.agents("slow_start"), 2);
}

#[test]
fn a_failed_turn_pauses_the_queue_and_its_vendor_is_read_again() {
    let d = Daemon::start("pause");
    let thread = d.thread();
    assert_eq!(d.send(thread, "steps", "bad"), "working");
    for text in ["two", "three"] {
        d.step(text);
        assert_eq!(d.send(thread, "steps", text), "queued");
    }
    d.step("bad");
    until("not failed", || d.endings(thread) == [Ending::Failed]);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(d.waiting(thread), ["two", "three"]);
    // An order that was given before the pause does not undo it.
    let version = d.queue(thread).version - 1;
    let old = d.try_call(Operation::ThreadQueueResume { thread, version });
    assert_eq!(old.unwrap_err(), "conflict");
    d.resume(thread);
    until("not resumed", || d.endings(thread).len() == 3);
    // Without its vendor, a message that is already in the queue fails.
    assert_eq!(d.send(thread, "steps", "bad2"), "working");
    assert_eq!(d.send(thread, "steps", "four"), "queued");
    d.call(Operation::ThreadClose { thread });
    until("not closed", || !d.info(thread).agent);
    fs::write(
        d.root.join(".config/poimen/config.toml"),
        "schema_version = 1\n",
    )
    .unwrap();
    assert_eq!(
        d.send_as(thread, Uuid::now_v7(), None, "x"),
        "unknown_vendor"
    );
    d.resume(thread);
    until("not failed", || d.endings(thread).len() == 5);
    let error = d.text(thread, ItemKind::Error);
    assert!(
        error
            .ends_with("The vendor of this conversation cannot be used. Check your configuration.")
    );
    assert_eq!(d.processes(), 0);
}

#[test]
fn a_correction_reaches_its_turn_once_or_says_that_it_did_not() {
    let mut d = Daemon::start("steer");
    let (thread, turn) = (d.thread(), Uuid::now_v7());
    let ids = [(); 5].map(|_| Uuid::now_v7());
    assert_eq!(d.steer(thread, turn, ids[0], "x"), "conflict");
    d.send_as(thread, turn, Some("steer"), "x");
    d.says(thread, "working");
    assert!(d.info(thread).steering);
    for _ in 0..3 {
        let state = d.steer(thread, turn, ids[0], "left");
        assert!(["delivering", "delivered"].contains(&&*state), "{state}");
    }
    d.says(thread, "working<left>");
    let state = |d: &Daemon, id, text| d.steer(thread, turn, id, text);
    assert_eq!(state(&d, ids[0], "left"), "delivered");
    // The same request cannot say something else, nor become a message.
    assert_eq!(state(&d, ids[0], "right"), "conflict");
    assert_eq!(d.send_as(thread, ids[0], None, "left"), "conflict");
    state(&d, ids[1], "refuse");
    until("not refused", || state(&d, ids[1], "refuse") == "failed");
    // An order for another turn, or for one that ended, is not sent.
    let next = Uuid::now_v7();
    assert_eq!(d.send_as(thread, next, None, "y"), "queued");
    assert_eq!(d.steer(thread, next, ids[2], "z"), "conflict");
    state(&d, ids[2], "late");
    until("no next turn", || {
        d.text(thread, ItemKind::AgentMessage) == "working<left>working"
    });
    assert_eq!(state(&d, ids[2], "late"), "failed");
    assert_eq!(state(&d, ids[3], "after"), "conflict");
    assert!(d.waiting(thread).is_empty());
    assert_eq!(d.endings(thread), [Ending::Done]);
    // The answer to this one never comes.
    assert_eq!(d.steer(thread, next, ids[3], "silent"), "delivering");
    d.crash(Duration::ZERO);
    assert_eq!(d.steer(thread, next, ids[3], "silent"), "delivering");
    d.interrupt(thread, next);
    until("not cancelled", || d.endings(thread).len() == 2);
    assert_eq!(d.steer(thread, next, ids[3], "silent"), "cancelled");
    assert_eq!(
        d.text(thread, ItemKind::UserMessage),
        "xleftrefuselateysilent"
    );
    until("the secret stayed", || !holds(&d.root, SECRET));
    // After an interruption there is nothing to correct.
    let (other, turn) = (d.thread(), Uuid::now_v7());
    d.send_as(other, turn, Some("deaf"), "x");
    d.says(other, "working");
    assert!(!d.info(other).steering);
    assert_eq!(d.steer(other, turn, ids[4], "x"), "steering_unsupported");
    assert!(d.waiting(other).is_empty());
    assert_eq!(d.text(other, ItemKind::UserMessage), "x");
    let (early, turn) = (d.thread(), Uuid::now_v7());
    d.send_as(early, turn, Some("slow_start"), "x");
    assert_eq!(d.steer(early, turn, ids[4], "x"), "not_ready");
}

impl Daemon {
    /// The lines that `poimen thread` prints, with `input` in stdin.
    fn talk(&self, args: &[&str], input: &str) -> Result<Vec<Value>, (i32, String)> {
        let mut child = Self::isolate(&self.root, &mut Command::new(BIN))
            .current_dir(&self.root)
            .args(["thread", "--runtime-dir"])
            .arg(self.root.join("run"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // One that does not read it may be gone already.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        if !out.status.success() {
            let error = String::from_utf8(out.stderr).unwrap();
            return Err((out.status.code().unwrap(), error));
        }
        let text = String::from_utf8(out.stdout).unwrap();
        let obeyed = |c: char| c != '\n' && (c.is_control() || c == '\u{202e}');
        assert!(!text.contains(obeyed), "{text:?}");
        Ok(text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect())
    }
    fn one(&self, args: &[&str]) -> Value {
        self.talk(args, "").unwrap().remove(0)
    }
    /// The code of the error of a command.
    fn refused(&self, args: &[&str]) -> String {
        let (status, error) = self.talk(args, "").unwrap_err();
        assert_eq!(status, 1, "{error}");
        let error: Value = serde_json::from_str(&error).unwrap();
        error["error"]["code"].as_str().unwrap().to_owned()
    }
}

#[test]
fn the_commands_lead_a_conversation_from_start_to_end() {
    let mut d = Daemon::start("commands");
    let id = Uuid::now_v7().to_string();
    let create = ["create", "w1", "--title", "talk", "--request-id", &id];
    let new = d.one(&create);
    assert_eq!(new["thread"]["thread"], *id);
    assert_eq!(d.one(&create), new);
    let root = d.root.canonicalize().unwrap();
    assert_eq!(new["thread"]["cwd"], root.to_str().unwrap());
    assert_eq!(
        d.one(&["list", "w1"])["page"]["threads"][0]["cwd"],
        new["thread"]["cwd"]
    );
    // Several lines from stdin, with what a terminal would obey.
    let text = "rm\n\u{1b}[2J\u{7f}\u{9b}2J\u{202e}x";
    let turn = Uuid::now_v7().to_string();
    let send = ["send", &id, "--vendor", "permission", "--request-id", &turn];
    let sent = d.talk(&send, text).unwrap().remove(0);
    assert_eq!(sent["message"]["state"], "working");
    until("not asked", || {
        d.one(&["show", &id])["thread"]["requests"] == 1
    });
    assert_eq!(d.talk(&send, text).unwrap()[0]["message"]["message"], *turn);
    let asked = d.one(&["requests", &id])["page"]["requests"][0].clone();
    assert!(
        asked["ask"]["detail"]
            .as_str()
            .unwrap()
            .contains("\u{9b}2J")
    );
    let request = asked["request"].as_str().unwrap();
    // `follow` goes on through a restart, until the answer ends the turn.
    let after = d.one(&["show", &id])["thread"]["last"].to_string();
    let all = thread::scope(|s| {
        let args = ["follow", &id];
        let command = Daemon::isolate(&d.root, &mut Command::new(BIN))
            .args(["thread", "--runtime-dir"])
            .arg(d.root.join("run"))
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = s.spawn(move || command.wait_with_output().unwrap());
        thread::sleep(Duration::from_millis(300));
        assert!(!output.is_finished());
        d.crash(Duration::from_millis(500));
        let answer = ["answer", &id, request, "--option", "yes"];
        let first = d.one(&answer);
        assert_eq!(first["request"]["decision"]["accepted"], true);
        assert_eq!(d.refused(&["answer", &id, request, "--reject"]), "conflict");
        let output = output.join().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    });
    let events: Vec<Value> = all
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let numbers: Vec<_> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(numbers.iter().copied().eq(1..=numbers.len() as u64));
    assert_eq!(events.last().unwrap()["change"]["op"], "turn_ended");
    let rest = d.talk(&["follow", &id, "--after", &after], "").unwrap();
    assert_eq!(rest, events[after.parse().unwrap()..]);
    let page = d.one(&["read", &id])["page"].clone();
    assert_eq!(page["events"], Value::from(events));
    // Nothing is going on, so there is nothing to wait for.
    let last = page["last"].to_string();
    assert!(
        d.talk(&["follow", &id, "--after", &last], "")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        d.one(&["requests", &id, "--all"])["page"]["requests"][0]["state"],
        "answered"
    );
    assert_eq!(d.one(&["rename", &id, "new"])["thread"]["title"], "new");
    d.one(&["close", &id]);
    until("not closed", || {
        d.one(&["show", &id])["thread"]["agent"] == false
    });
    assert!(matches!(d.talk(&["delete", &id], ""), Err((2, _))));
    d.one(&["delete", &id, "--yes"]);
    assert_eq!(d.refused(&["show", &id]), "not_found");
}

#[test]
fn the_commands_handle_the_queue_a_correction_and_a_form() {
    let d = Daemon::start("commands-queue");
    let id = d.thread().to_string();
    assert_eq!(d.refused(&["stop", &id]), "conflict");
    d.one(&["send", &id, "--vendor", "steer", "--", "one"]);
    d.says(id.parse().unwrap(), "working");
    d.one(&["steer", &id, "--", "to", "the", "left"]);
    d.says(id.parse().unwrap(), "working<to the left>");
    for text in ["two", "three"] {
        assert_eq!(
            d.one(&["send", &id, "--", text])["message"]["state"],
            "queued"
        );
    }
    let queue = || d.one(&["queue", "list", &id])["queue"].clone();
    let texts = || {
        let all = queue()["messages"].as_array().unwrap().clone();
        all.iter().map(|m| m["text"].clone()).collect::<Vec<_>>()
    };
    let message = queue()["messages"][0].clone();
    let uid = message["message"].as_str().unwrap();
    let edit = |version: &str, text: &str| {
        let args = ["queue", "edit", &id, uid, "--version", version, "--", text];
        d.talk(&args, "")
    };
    let version = message["version"].to_string();
    edit(&version, "2").unwrap();
    assert!(edit(&version, "II").unwrap_err().1.contains("conflict"));
    assert_eq!(texts(), ["2", "three"]);
    d.one(&["queue", "remove", &id, uid]);
    assert_eq!(texts(), ["three"]);
    d.one(&["stop", &id]);
    until("not stopped", || {
        d.one(&["show", &id])["thread"]["phase"] == "idle"
    });
    // The queue is paused, so nothing else is coming.
    d.talk(&["follow", &id], "").unwrap();
    assert_eq!(queue()["paused"], true);
    let version = || queue()["version"].to_string();
    d.one(&["queue", "resume", &id, "--version", &version()]);
    until("not resumed", || texts().is_empty());
    d.one(&["send", &id, "--", "four"]);
    d.one(&["queue", "clear", &id, "--version", &version()]);
    assert!(texts().is_empty());

    let other = d.thread().to_string();
    d.one(&["send", &other, "--vendor", "question", "--", "x"]);
    let asked = d.asked(other.parse().unwrap(), 1).remove(0);
    let request = asked.request.to_string();
    let answer = ["answer", &other, &request, "--form"];
    let wrong = [&answer[..], &["{\"color\":\"green\"}"]].concat();
    assert_eq!(d.refused(&wrong), "invalid_answer");
    let form = [&answer[..], &["-"]].concat();
    d.talk(&form, "{\"color\":\"blue\"}").unwrap();
    d.says(other.parse().unwrap(), "{\"color\": \"blue\"}");
}

#[test]
fn a_command_that_is_not_right_does_nothing() {
    let d = Daemon::start("commands-usage");
    let id = d.thread().to_string();
    for args in [
        &[][..],
        &["talk"],
        &["show"],
        &["show", "x"],
        &["show", &id, "--", "text"],
        &["send", &id, "--vendor"],
        &["send", &id, "--vendor", "steer", "--", " "],
        &["send", &id, "--vendor", "steer"],
        &["send", &id, "--vendor", "steer", "--other", "--", "x"],
        &["send", &id, "--request-id", "x", "--", "x"],
        &["read", &id, "--after", "1", "--after", "2"],
        &["queue", "clear", &id],
        &["queue", "clear"],
        &["answer", &id, &id],
        &["answer", &id, &id, "--reject", "--option", "yes"],
        &["answer", &id, &id, "--form", "[]"],
        &["requests", "--reject"],
    ] {
        let (status, error) = d.talk(args, "").unwrap_err();
        assert_eq!(status, 2, "{args:?}: {error}");
        assert!(serde_json::from_str::<Value>(&error).is_ok(), "{error}");
    }
    assert_eq!(d.info(id.parse().unwrap()).last, 0);
}

/// `poimen tui` in a terminal of 80x24 with nothing but a keyboard.
struct Tui {
    pty: poimen_holder::pty::Pty,
    input: poimen_holder::pty::Input,
    output: std::sync::mpsc::Receiver<Vec<u8>>,
    screen: MiniVtScreen,
}
impl Tui {
    fn open(d: &Daemon, flags: &[&str]) -> Self {
        Self::with_width(d, flags, 80)
    }
    fn with_width(d: &Daemon, flags: &[&str], cols: u16) -> Self {
        let root = d.root.display();
        let mut args = vec!["-i".into(), format!("HOME={root}"), "SHELL=/bin/sh".into()];
        args.extend([format!("PATH={TOOL_PATH}"), "TERM=xterm-256color".into()]);
        args.extend([BIN.into(), "--runtime-dir".into(), format!("{root}/run")]);
        args.push("tui".into());
        args.extend(flags.iter().map(|f| f.to_string()));
        let size = poimen_holder::pty::Size { rows: 24, cols };
        let spawned = poimen_holder::pty::Pty::spawn("/usr/bin/env", &args, Some(&d.root), size);
        let (pty, mut reader, input) = spawned.unwrap();
        let (tx, output) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = std::io::Read::read(&mut reader, &mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let screen = MiniVtScreen::new(24, cols);
        Self {
            pty,
            input,
            output,
            screen,
        }
    }
    fn press(&mut self, keys: &str) {
        self.input.write_all(keys.as_bytes()).unwrap();
        self.input.flush().unwrap();
    }
    /// Esc alone. With another key right behind it would be Alt and that key.
    fn escape(&mut self, then: &str) {
        self.press("\u{1b}");
        self.see(then);
    }
    fn see(&mut self, text: &str) {
        wait_screen_contains(&self.output, &mut self.screen, text);
    }
    fn see_gone(&mut self, text: &str) {
        support::wait_screen_without(&self.output, &mut self.screen, text);
    }
}

#[test]
fn a_conversation_goes_from_the_terminal_to_the_commands_and_back() {
    for flags in [&["--ascii"][..], &[]] {
        let mut d = Daemon::start(&format!("tui{}", flags.len()));
        let vendor = |name| format!("[vendors.{name}]\ncommand = {AGENT:?}\nargs = [{name:?}]\n");
        let mut config = "schema_version = 1\n".to_owned();
        for name in ["permission", "steps"] {
            config += &(vendor(name) + "acp_mode = \"ask\"\n");
        }
        fs::write(d.root.join(".config/poimen/config.toml"), config).unwrap();
        // In a terminal, Esc and Ctrl-C are still for its program.
        let program = "stty raw -echo; echo ready; exec cat -v";
        assert!(
            d.run(&["start", "--", "/bin/sh", "-c", program])
                .status
                .success()
        );
        let mut tui = Tui::open(&d, flags);
        tui.see("ready");
        tui.press("\u{1b}");
        tui.see("^[");
        tui.press("\u{3}");
        tui.see("^C");
        tui.press("\u{1c}C");
        tui.see("No conversations in this workspace");
        tui.press("n");
        tui.see("> permission");
        tui.press("\r");
        tui.see("Enter send");
        // Before it loads, Enter only says so.
        tui.see("| ready |");
        // Two lines from the keyboard, and more from the clipboard.
        tui.press("rm\u{1b}\r-rf \u{1b}[200~x\ry\u{1b}[2Jz\u{1b}[201~");
        tui.see("y [2Jz");
        tui.press("\r");
        tui.see("! The agent asks: Terminal");
        let list = d.one(&["list", "w1"])["page"]["threads"].clone();
        assert_eq!(list.as_array().unwrap().len(), 1);
        let id: Uuid = list[0]["thread"].as_str().unwrap().parse().unwrap();
        assert_eq!(d.text(id, ItemKind::UserMessage), "rm\n-rf x\ny [2Jz");
        let agent = d.pids("permission");
        assert_eq!(agent.len(), 1);
        tui.escape("i write");
        tui.press("a");
        tui.see("2 Allow all (the agent may remember it, even later)");
        tui.press("1");
        tui.see("> 1 Allow");
        tui.press("\r");
        tui.see("<yes>Hello rm");
        tui.see("Tool: echo hi");
        tui.see("| ready |");
        // The commands go on with it, and what they do appears here.
        let name = id.to_string();
        d.one(&["send", &name, "--", "from the commands"]);
        tui.see("! The agent asks");
        let asked = d.asked(id, 1).pop().unwrap().request.to_string();
        d.one(&["answer", &name, &asked, "--reject"]);
        tui.see("<no>Hello from the commands");
        // A restart in the middle of a request changes nothing.
        tui.press("ithird\r");
        tui.see("! The agent asks");
        d.crash(Duration::from_secs(1));
        tui.escape("i write");
        tui.press("a1\r");
        tui.see("<yes>Hello third");
        until("not ended", || d.endings(id).len() == 3);
        assert_eq!(d.pids("permission"), agent);
        assert_eq!(d.endings(id), [Ending::Done; 3]);
        // Leaving the screen or the TUI does not stop the agent.
        tui.press("\u{1c}");
        tui.see("NAV:");
        if flags == ["--ascii"] {
            let text = tui.screen.text();
            assert!(text.is_ascii(), "{text}");
        }
        tui.press("q");
        until("the TUI goes on", || tui.pty.try_wait().unwrap().is_some());
        assert_eq!(d.pids("permission"), agent);
        // And it opens where it was.
        let mut tui = Tui::open(&d, flags);
        tui.see("^C");
        tui.press("\u{1c}:chat w1\r");
        tui.see("[ready]");
        tui.press("\r");
        tui.see("<yes>Hello third");
        tui.pty.kill().unwrap();
        d.one(&["close", &name]);
    }
}

#[test]
fn a_turn_is_stopped_from_the_terminal_and_the_message_stays() {
    let d = Daemon::start("tui-stop");
    let id = d.thread().to_string();
    d.one(&["send", &id, "--vendor", "cancel", "--", "x"]);
    let mut tui = Tui::open(&d, &["--ascii"]);
    tui.see("[RW]");
    tui.press("\u{1c}C");
    tui.see("[working]");
    tui.press("\ridraft");
    tui.see("draft");
    // Typing is local. Wait for the open conversation to receive the active
    // turn before interrupting it, even when the list already said "working".
    tui.see("Enter queue");
    tui.press("\u{3}");
    tui.see("-- The turn ended (stopped) --");
    tui.escape("i write");
    tui.escape("[ready]");
    tui.press("\r");
    tui.see("draft");
    assert_eq!(d.endings(id.parse().unwrap()), [Ending::Cancelled]);
    // The conversation goes away under it.
    d.one(&["close", &id]);
    until("not deleted", || {
        d.talk(&["delete", &id, "--yes"], "").is_ok()
    });
    tui.see("Not available: not_found");
    tui.pty.kill().unwrap();
}

#[test]
fn the_queue_a_correction_and_a_form_from_the_terminal() {
    let d = Daemon::start("tui-queue");
    let id = d.thread();
    d.send(id, "steer", "one");
    d.says(id, "working");
    let mut tui = Tui::open(&d, &["--ascii"]);
    tui.see("[RW]");
    tui.press("\u{1c}C");
    tui.see("[working]");
    tui.press("\ri");
    tui.see("Ctrl-T correct now");
    tui.press("left\u{14}");
    tui.see("working<left>");
    tui.see("You, during the turn");
    tui.press("two\r");
    tui.see("queue 1 |");
    tui.press("three\r");
    tui.see("queue 2 |");
    tui.escape("i write");
    tui.press("Q");
    tui.see("> two");
    tui.press("e!\r");
    tui.see("Changed");
    until("not changed", || d.waiting(id) == ["two!", "three"]);
    tui.press("\u{3}");
    tui.see("The queue is paused with 2 | Q to see it");
    tui.press("Qjd");
    tui.see("Remove this message for good?");
    tui.press("y");
    until("not removed", || d.waiting(id) == ["two!"]);
    tui.see("> two!");
    tui.press("r");
    until("not resumed", || d.waiting(id).is_empty());
    d.says(id, "working<left>working");
    assert_eq!(d.text(id, ItemKind::UserMessage), "onelefttwo!");

    let other = d.thread();
    d.send(other, "question", "x");
    tui.see("The queue is empty");
    tui.escape("n new");
    tui.see("[asks you]");
    tui.press("k");
    tui.see("> talk (question)");
    tui.press("\r");
    tui.see("! The agent asks: Which?");
    tui.press("a");
    tui.see("( ) Red");
    tui.press("\t \tlight\t\r");
    d.says(other, "{\"color\": \"blue\", \"other\": \"light\"}");
    tui.see("| ready |");
    tui.pty.kill().unwrap();
}

#[test]
fn the_mode_of_a_conversation_is_the_least_that_anyone_allows() {
    use PermissionMode::{Ask, Deny, Edit, Full};
    let d = Daemon::start("mode");
    let refused = |thread, mode| d.set_mode(thread, mode).unwrap_err();
    // Nobody limits it, and the agent has no mode for everything.
    let free = d.thread();
    assert_eq!(d.access(free).limited_by, "none");
    assert_eq!(d.send(free, "modes", "one"), "working");
    d.says(free, "one in ask. ");
    let access = d.access(free);
    assert_eq!(access.available, [Deny, Ask, Edit]);
    assert_eq!(
        (access.mode, access.current.as_deref()),
        (Some(Ask), Some("ask"))
    );
    assert_eq!(refused(free, Full), "mode_unavailable");
    // An agent without `deny` in the table never gets another mode instead.
    let few = d.thread();
    d.set_mode(few, Deny).unwrap();
    assert_eq!(d.send(few, "modes_ask", "x"), "mode_unavailable");
    assert_eq!(d.info(few).vendor, None);
    // One that says that it has it but does not, does not start.
    assert_eq!(d.send(few, "modes_few", "x"), "working");
    until("not failed", || d.endings(few) == [Ending::Failed]);
    // A role that only reads.
    let reader = d.thread_with(Some("reviewer"), None).unwrap();
    assert_eq!(d.info(reader).role.as_deref(), Some("reviewer"));
    assert_eq!(refused(reader, Ask), "mode_above_ceiling");
    assert_eq!(d.send(reader, "modes_ask", "x"), "mode_unavailable");
    assert_eq!(d.send(reader, "modes", "two"), "working");
    d.says(reader, "two in plan. ");
    assert_eq!(d.access(reader).limited_by, "role");
    let wrong = d.thread_with(Some("nobody"), None).unwrap_err();
    assert_eq!(wrong, "unknown_role");
    let wrong = d.thread_with(Some("coder"), Some(Full)).unwrap_err();
    assert_eq!(wrong, "mode_above_ceiling");
    // A project can only lower it.
    let coder = d.thread_with(Some("coder"), Some(Edit)).unwrap();
    let project = d.root.join(".poimen");
    fs::create_dir(&project).unwrap();
    let limit = |level: &str| {
        let text = format!("schema_version = 1\n[roles.coder]\npermission_ceiling = {level:?}\n");
        fs::write(project.join("config.toml"), text).unwrap();
    };
    limit("ask");
    // Without a vendor nobody knows its modes yet.
    let access = d.access(coder);
    assert_eq!((access.ceiling, access.mode), (Ask, None));
    assert_eq!(d.send(coder, "modes", "three"), "working");
    d.says(coder, "three in ask. ");
    limit("full");
    assert_eq!(d.send(coder, "modes", "four"), "invalid_config");
    fs::remove_dir_all(&project).unwrap();
    // The machine limits also the conversations that are open.
    d.configure("[threads]\npermission_ceiling = \"deny\"");
    assert_eq!(refused(free, Ask), "mode_above_ceiling");
    let access = d.access(free);
    assert_eq!(
        (access.mode, access.current.as_deref()),
        (Some(Deny), Some("ask"))
    );
    assert_eq!((access.ceiling, &*access.limited_by), (Deny, "machine"));
    assert_eq!(d.send(d.thread(), "complete", "x"), "mode_unclassified");
}

#[test]
fn a_change_of_mode_starts_with_the_next_turn_also_after_a_restart() {
    use PermissionMode::{Ask, Deny, Edit};
    let mut d = Daemon::start("modes");
    let thread = d.thread();
    let said = |d: &Daemon, text: &str| d.says(thread, text);
    assert_eq!(d.send(thread, "modes", "one"), "working");
    said(&d, "one in ask. ");
    let agent = d.pids("modes");
    // The turn in progress keeps its mode. What waits takes the new one.
    let access = d.set_mode(thread, Deny).unwrap();
    assert_eq!(access.applies, "next_turn");
    assert_eq!(
        (access.mode, access.current.as_deref()),
        (Some(Deny), Some("ask"))
    );
    assert_eq!(d.send(thread, "modes", "two"), "queued");
    assert_eq!(d.access(thread).current.as_deref(), Some("ask"));
    d.step("one");
    let mut all = "one in ask. two in plan. ".to_string();
    said(&d, &all);
    assert_eq!(d.access(thread).current.as_deref(), Some("plan"));
    // The choice and the mode of the agent are the same after a restart.
    d.set_mode(thread, Edit).unwrap();
    d.crash(Duration::ZERO);
    let access = d.access(thread);
    assert_eq!(
        (access.chosen, access.current.as_deref()),
        (Some(Edit), Some("plan"))
    );
    d.step("two");
    until("not done", || d.endings(thread).len() == 2);
    assert_eq!(d.send(thread, "modes", "three"), "working");
    all += "three in write. ";
    said(&d, &all);
    // The machine lowers it while a message waits: it stays there, and says why.
    assert_eq!(d.send(thread, "modes", "four"), "queued");
    d.configure("[threads]\npermission_ceiling = \"ask\"");
    let path = d.root.join(".config/poimen/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    let less = "deny = \"plan\", ask = \"ask\", edit";
    fs::write(&path, config.replace(less, "edit")).unwrap();
    d.step("three");
    until("not paused", || d.info(thread).paused);
    assert_eq!(d.info(thread).reason, "mode_unavailable");
    assert_eq!(
        d.access(thread).problem.as_deref(),
        Some("mode_unavailable")
    );
    let version = d.queue(thread).version;
    let resume = Operation::ThreadQueueResume { thread, version };
    assert_eq!(d.try_call(resume).unwrap_err(), "mode_unavailable");
    assert_eq!(d.waiting(thread), ["four"]);
    d.configure("[threads]\npermission_ceiling = \"ask\"");
    d.resume(thread);
    all += "four in ask. ";
    said(&d, &all);
    d.step("four");
    until("not done", || d.endings(thread).len() == 4);
    assert_eq!(d.endings(thread), [Ending::Done; 4]);
    assert_eq!(d.pids("modes"), agent);
    assert_eq!(d.set_mode(thread, Ask).unwrap().mode, Some(Ask));
}

#[test]
fn a_plan_that_the_user_accepts_changes_the_mode_of_its_turn_within_the_limits() {
    let mut d = Daemon::start("plan");
    d.configure("[threads]\npermission_ceiling = \"ask\"");
    let yes = || RequestAnswer::Option { id: "yes".into() };
    let accept = |d: &Daemon, thread| {
        let all = d.asked(thread, 1);
        let request = all.iter().find(|r| r.decision.is_none()).unwrap();
        d.answer(request, Uuid::now_v7(), yes()).unwrap();
    };
    let thread = d.thread();
    d.set_mode(thread, PermissionMode::Deny).unwrap();
    assert_eq!(d.send(thread, "modes", "to-ask"), "working");
    // What the user accepted and the limits are still there after a restart.
    d.asked(thread, 1);
    d.crash(Duration::ZERO);
    accept(&d, thread);
    d.says(thread, "<yes>to-ask in ask. ");
    let access = d.access(thread);
    assert_eq!(access.current.as_deref(), Some("ask"));
    assert_eq!(access.mode, Some(PermissionMode::Deny));
    d.step("to-ask");
    until("not done", || d.endings(thread) == [Ending::Done]);
    // It was only for that turn.
    assert_eq!(d.send(thread, "modes", "next"), "working");
    d.says(thread, "<yes>to-ask in ask. next in plan. ");
    d.step("next");
    until("not done", || d.endings(thread).len() == 2);
    // The agent has `write`, but this machine does not allow it.
    assert_eq!(d.send(thread, "modes", "to-write"), "working");
    accept(&d, thread);
    until("it went on", || {
        d.endings(thread).last() == Some(&Ending::Failed)
    });
}

#[test]
fn a_turn_that_has_started_keeps_its_mode_until_the_agent_can_take_it() {
    let mut d = Daemon::start("slowmode");
    let thread = d.thread();
    // The agent is not ready, but this turn already has its mode.
    assert_eq!(d.send(thread, "modes_slow", "one"), "working");
    let access = d.set_mode(thread, PermissionMode::Deny).unwrap();
    assert_eq!(access.current, None);
    assert_eq!(d.send(thread, "modes_slow", "two"), "queued");
    d.step("start");
    d.says(thread, "one in ask. ");
    // The daemon ends after it asked for the mode and before the agent has it.
    d.step("one");
    until("not started", || d.waiting(thread).is_empty());
    d.crash(Duration::ZERO);
    assert_eq!(d.access(thread).current, None);
    d.step("plan");
    d.says(thread, "one in ask. two in plan. ");
    d.step("two");
    until("not done", || d.endings(thread) == [Ending::Done; 2]);
}

#[test]
fn the_mode_changes_from_the_terminal_and_from_the_commands() {
    for flags in [&["--ascii"][..], &[]] {
        let d = Daemon::start(&format!("tui-mode{}", flags.len()));
        let made = d.one(&["create", "w1", "--role", "coder", "--mode", "edit"]);
        let name = made["thread"]["thread"].as_str().unwrap().to_owned();
        let id: Uuid = name.parse().unwrap();
        // Before the first message the vendor can be tried out.
        let access =
            |args: &[&str]| d.one(&[&["mode", &name][..], args].concat())["access"].clone();
        assert_eq!(access(&[])["available"], serde_json::json!([]));
        assert_eq!(access(&["--vendor", "modes"])["native"], "write");
        assert_eq!(
            access(&["--vendor", "modes_ask"])["problem"],
            "mode_unavailable"
        );
        d.one(&["send", &name, "--vendor", "modes", "--", "one"]);
        d.says(id, "one in write. ");
        let mut tui = Tui::open(&d, flags);
        tui.see("[RW]");
        tui.press("\u{1c}C");
        tui.see("[working]");
        tui.press("\r");
        tui.see("| modes | edit |");
        tui.press("M");
        tui.see("> * edit");
        tui.see("The role coder of this conversation allows edit at most");
        tui.see("does not isolate your files");
        tui.press("kk\r");
        tui.see("From the next turn on: read-only");
        tui.press("i");
        tui.see("read-only next, now write");
        assert_eq!(access(&[])["mode"], "deny");
        d.step("one");
        tui.see("| ready |");
        tui.press("two\r");
        tui.see("two in plan.");
        // The commands change it too, and the screen follows.
        assert_eq!(access(&["ask"])["applies"], "next_turn");
        tui.see("ask next, now plan");
        for (wrong, code) in [("full", "mode_above_ceiling"), ("all", "usage_error")] {
            let failed = d.talk(&["mode", &name, wrong], "").unwrap_err();
            assert!(failed.1.contains(code), "{failed:?}");
        }
        if flags == ["--ascii"] {
            let text = tui.screen.text();
            assert!(text.is_ascii(), "{text}");
        }
        tui.pty.kill().unwrap();
        d.step("two");
        until("not done", || d.endings(id).len() == 2);
    }
}

#[test]
fn an_agent_that_was_uninstalled_goes_on_and_the_next_one_waits_for_it() {
    let d = Daemon::start("uninstalled");
    let program = d.root.join("agent");
    std::os::unix::fs::symlink(AGENT, &program).unwrap();
    let vendor = "acp_mode = \"ask\"\nargs = [\"steps\"]\n";
    let vendor = format!("[vendors.local]\ncommand = {program:?}\n{vendor}");
    d.configure(&vendor);
    let thread = d.thread();
    assert_eq!(d.send(thread, "local", "one"), "working");
    d.says(thread, "<one>");
    fs::remove_file(&program).unwrap();
    // The one that runs does not need it.
    assert_eq!(d.send(thread, "local", "two"), "queued");
    d.step("one");
    d.step("two");
    until("not done", || d.endings(thread) == [Ending::Done; 2]);
    assert_eq!(d.access(thread).problem, None);
    // What waited for a new one stays, with the reason.
    assert_eq!(d.send(thread, "local", "three"), "working");
    assert_eq!(d.send(thread, "local", "four"), "queued");
    d.call(Operation::ThreadClose { thread });
    until("not closed", || !d.info(thread).agent);
    let version = d.queue(thread).version;
    let resume = Operation::ThreadQueueResume { thread, version };
    assert_eq!(d.try_call(resume).unwrap_err(), "agent_not_found");
    assert_eq!(d.waiting(thread), ["four"]);
    assert_eq!(d.access(thread).problem.as_deref(), Some("agent_not_found"));
    std::os::unix::fs::symlink(AGENT, &program).unwrap();
    d.step("four");
    d.resume(thread);
    until("not resumed", || d.endings(thread).len() == 4);
}

#[test]
fn a_thread_goes_on_with_its_session_and_a_fork_copies_it_or_reads_a_summary() {
    let d = Daemon::start("resumable");
    let (thread, ending) = d.turn("resumable");
    assert_eq!(ending, Ending::Done);
    assert!(
        d.text(thread, ItemKind::AgentMessage)
            .starts_with("[new] Hello world")
    );
    let Reply::ThreadEvents { page } = d.call(Operation::ThreadRead {
        thread,
        after: 0,
        wait_ms: 0,
    }) else {
        panic!()
    };
    let first_turn = page.events[0].turn;

    // A new process of the same thread resumes the provider session.
    assert!(d.run(&["stop", "s1"]).status.success());
    until("the agent stayed", || !d.info(thread).agent);
    assert_eq!(d.send(thread, "resumable", "again"), "working");
    until("no second turn", || d.endings(thread).len() == 2);
    let said = d.text(thread, ItemKind::AgentMessage);
    assert!(said.contains("[resumed] Hello again"), "{said}");
    // A Git probe can fail independently of provider session resumption,
    // for example when an ancestor of the temporary folder has an empty .git.
    for change in d.changes(thread) {
        if let ThreadChange::ItemOpened {
            item,
            kind: ItemKind::Notice,
            ..
        } = change
        {
            assert_eq!(item, "checkpoint", "unexpected notice after resume");
        }
    }

    // A fork at the end copies the session; the source does not change.
    let before = d.changes(thread);
    let out = d.run(&["thread", "fork", &thread.to_string(), "--title", "copy"]);
    assert!(out.status.success(), "{out:?}");
    let fork: Value = serde_json::from_slice(&out.stdout).unwrap();
    let fork: Uuid = fork["thread"]["thread"].as_str().unwrap().parse().unwrap();
    assert_eq!(d.info(fork).forked_from.unwrap().thread, thread);
    assert_eq!(d.info(fork).vendor.as_deref(), Some("resumable"));
    assert_eq!(d.send(fork, "resumable", "branch"), "working");
    until("the fork did not answer", || d.endings(fork).len() == 1);
    assert!(
        d.text(fork, ItemKind::AgentMessage)
            .contains("[forked] Hello branch")
    );
    assert_eq!(d.changes(thread), before);

    // From an earlier turn there is no session to copy: a summary, and a notice.
    let first = first_turn.to_string();
    let out = d.run(&["thread", "fork", &thread.to_string(), "--turn", &first]);
    assert!(out.status.success(), "{out:?}");
    let early: Value = serde_json::from_slice(&out.stdout).unwrap();
    let early: Uuid = early["thread"]["thread"].as_str().unwrap().parse().unwrap();
    assert_eq!(d.send(early, "resumable", "earlier"), "working");
    until("the early fork did not answer", || {
        d.endings(early).len() == 1
    });
    let said = d.text(early, ItemKind::AgentMessage);
    assert!(said.starts_with("[new] Hello [Poimen]"), "{said}");
    assert!(
        said.contains("User: world") && !said.contains("again"),
        "{said}"
    );
    assert!(d.text(early, ItemKind::Notice).contains("not the same"));

    // A turn of another thread is refused.
    let other = d.run(&["thread", "fork", &fork.to_string(), "--turn", &first]);
    assert!(!other.status.success());
}

#[test]
fn each_turn_has_a_checkpoint_at_its_start_and_its_end_and_a_diff() {
    let d = Daemon::start("writes");
    let repo = d.root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "t@t"]);
    git(&["config", "user.name", "t"]);
    fs::write(repo.join("readme"), "hi\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    let head = git(&["rev-parse", "HEAD"]);
    let request_id = Uuid::now_v7();
    d.call(Operation::ThreadCreate {
        workspace: "w1".into(),
        request_id,
        title: "edits".into(),
        cwd: GitPath::new(repo.as_os_str().as_encoded_bytes()),
        role: None,
        mode: None,
        account: None,
    });
    let thread = request_id;
    assert_eq!(d.send(thread, "writes", "hello"), "working");
    until("no ending", || d.endings(thread).len() == 1);
    let points = || {
        let Reply::ThreadCheckpoints { checkpoints } =
            d.call(Operation::ThreadCheckpoints { thread })
        else {
            panic!()
        };
        checkpoints.checkpoints
    };
    until("no end checkpoint", || points().len() == 2);
    let all = points();
    assert!(all.iter().all(|p| p.state == "saved"), "{all:?}");
    assert_eq!(
        (all[0].edge.as_str(), all[1].edge.as_str()),
        ("start", "end")
    );
    let turn = all[0].turn;
    let out = d.run(&["thread", "diff", &thread.to_string(), &turn.to_string()]);
    assert!(out.status.success(), "{out:?}");
    let diff: Value = serde_json::from_slice(&out.stdout).unwrap();
    let diff = &diff["diff"];
    assert!(
        diff["stat"].as_str().unwrap().contains("agent.txt"),
        "{diff}"
    );
    assert!(diff["patch"].as_str().unwrap().contains("+hello"), "{diff}");
    // The user's branch and index are as they were; the agent's file is untracked.
    assert_eq!(git(&["rev-parse", "HEAD"]), head);
    assert_eq!(git(&["status", "--porcelain"]), "?? agent.txt");
    assert_eq!(git(&["branch", "--format=%(refname:short)"]), "main");
    let refs = git(&[
        "for-each-ref",
        "--format=%(refname)",
        "refs/poimen/checkpoints",
    ]);
    assert_eq!(refs.lines().count(), 2, "{refs}");

    // A folder outside Git has none, and that is not an error.
    let plain = d.thread();
    assert_eq!(d.send(plain, "writes", "x"), "working");
    until("no plain ending", || d.endings(plain).len() == 1);

    // Deleting the thread deletes its checkpoints.
    d.call(Operation::ThreadClose { thread });
    until("the agent stayed", || !d.info(thread).agent);
    d.call(Operation::ThreadDelete { thread });
    let refs = git(&["for-each-ref", "refs/poimen/checkpoints"]);
    assert!(refs.is_empty(), "{refs}");
}

#[test]
fn after_a_usage_limit_the_thread_goes_on_once_and_only_if_allowed() {
    let mut d = Daemon::start("limited");
    let thread = d.thread();
    assert_eq!(d.send(thread, "limited", "first"), "working");
    until("the limited turn did not end", || {
        d.endings(thread).len() == 1
    });
    assert_eq!(d.endings(thread), [Ending::Failed]);
    let limit = d.info(thread).limit.expect("the limit is shown");
    assert_eq!(limit.state, "waiting");
    let resets = limit.resets_at_ms.expect("the agent said when");
    // Nothing goes on without the operator.
    thread::sleep(Duration::from_millis(500));
    assert_eq!(d.endings(thread).len(), 1);

    let out = d.run(&[
        "thread",
        "continue",
        &thread.to_string(),
        "--",
        "go on please",
    ]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(d.info(thread).limit.unwrap().state, "scheduled");
    // Asking twice is the same; a restart in between does not send it twice.
    assert!(
        d.run(&[
            "thread",
            "continue",
            &thread.to_string(),
            "--",
            "go on please"
        ])
        .status
        .success()
    );
    d.crash(Duration::from_millis(200));
    until("not continued", || d.endings(thread).len() == 2);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!(now >= resets, "it went on before the limit ended");
    assert_eq!(d.endings(thread), [Ending::Failed, Ending::Done]);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(d.endings(thread).len(), 2, "it went on twice");
    assert!(
        d.text(thread, ItemKind::AgentMessage)
            .contains("Hello go on please")
    );
    assert!(d.info(thread).limit.is_none());
}

#[test]
fn a_message_of_the_user_cancels_the_continuation_and_a_limit_without_time_is_never_scheduled() {
    let d = Daemon::start("limited_cancel");
    d.configure(&format!(
        "[vendors.limited2]\ncommand = {AGENT:?}\nargs = [\"limited\"]\nacp_mode = \"ask\"\n"
    ));
    let thread = d.thread();
    assert_eq!(d.send(thread, "limited2", "first"), "working");
    until("the limited turn did not end", || {
        d.endings(thread).len() == 1
    });
    assert!(
        d.run(&["thread", "continue", &thread.to_string()])
            .status
            .success()
    );
    assert_eq!(d.send(thread, "limited2", "mine"), "working");
    until("the user's turn did not end", || {
        d.endings(thread).len() == 2
    });
    thread::sleep(Duration::from_secs(5));
    assert_eq!(d.endings(thread).len(), 2, "the cancelled continuation ran");
    // Without a limit there is nothing to continue.
    let out = d.run(&["thread", "continue", &thread.to_string()]);
    assert!(!out.status.success());
}

fn gif() -> Vec<u8> {
    poimen_protocol::v2::artifacts::ArtifactChunk::decode(
        "R0lGODdhAQABAIEAAH9/fwAAAAAAAAAAACwAAAAAAQABAAAIBAABBAQAOw==",
    )
    .unwrap()
}

#[test]
fn attachments_resume_after_restart_wait_in_order_and_survive_a_fork() {
    use poimen_protocol::v2::artifacts::ArtifactChunk;
    let mut d = Daemon::start("attachments");
    let thread = d.thread();
    // Fixed SDK upload key for position zero of this request and these bytes.
    let uid: Uuid = "97deaf91-9f39-dd6e-f5c4-9259a7a755e5".parse().unwrap();
    let request_id: Uuid = "01990402-0000-7000-8000-000000000022".parse().unwrap();
    let begin = || Operation::AttachmentBegin {
        uid,
        message_uid: request_id,
        size: 32769,
        sha256: [
            205, 114, 199, 100, 134, 201, 28, 64, 50, 160, 179, 87, 82, 47, 224, 52, 19, 56, 13,
            55, 173, 125, 134, 97, 189, 152, 254, 181, 32, 159, 27, 246,
        ],
    };
    let confirmed = |reply| match reply {
        Reply::AttachmentOffset { uid: id, confirmed } if id == uid => confirmed,
        _ => panic!("missing offset"),
    };
    assert_eq!(confirmed(d.call(begin())), 0);
    let bytes = vec![b'x'; 32769];
    assert_eq!(
        confirmed(d.call(Operation::AttachmentAppend {
            uid,
            offset: 0,
            data: ArtifactChunk::encode(&bytes[..32768])
        })),
        32768
    );
    d.crash(Duration::from_millis(100));
    assert_eq!(confirmed(d.call(begin())), 32768);
    let attached = |attachments| Operation::ThreadSendAttached {
        thread,
        request_id,
        vendor: Some("attachments".into()),
        text: "read".into(),
        attachments,
    };
    assert_eq!(d.message(attached(vec![uid])), "invalid_request");
    assert_eq!(d.send(thread, "attachments", "hold"), "working");
    let file = d.root.join("data");
    let image = d.root.join("no-extension");
    fs::write(&file, bytes).unwrap();
    fs::write(&image, gif()).unwrap();
    let submit = || {
        d.run(&[
            "thread",
            "send",
            &thread.to_string(),
            "--request-id",
            &request_id.to_string(),
            "--attach",
            file.to_str().unwrap(),
            "--attach",
            image.to_str().unwrap(),
            "--",
            "read",
        ])
    };
    for _ in 0..2 {
        let out = submit();
        assert!(out.status.success(), "{out:?}");
    }
    assert_eq!(d.waiting(thread), ["read"]);
    assert_eq!(d.message(attached(vec![uid])), "conflict");
    assert_eq!(d.send_as(thread, request_id, None, "read"), "conflict");
    d.says(thread, "holding");
    // Accepted attachments no longer expire, even when the queue is paused
    // by a restart. No client file is needed to dispatch the stored message.
    fs::remove_file(file).unwrap();
    fs::remove_file(image).unwrap();
    rusqlite::Connection::open(d.state())
        .unwrap()
        .execute("UPDATE pending_attachments SET expires_ms=0", [])
        .unwrap();
    d.crash(Duration::ZERO);
    d.step("release");
    until("hold never ended", || d.endings(thread).len() == 1);
    assert_eq!(d.waiting(thread), ["read"]);
    d.resume(thread);
    until("missing delivery", || d.endings(thread).len() == 2);
    assert_eq!(d.endings(thread), [Ending::Done, Ending::Done]);
    d.says(thread, "holdingreceived both");
    let fork = Uuid::now_v7();
    d.call(Operation::ThreadFork {
        thread,
        request_id: fork,
        turn: None,
        title: "fork".into(),
        worktree: false,
    });
    d.call(Operation::ThreadClose { thread });
    until("agent stayed", || !d.info(thread).agent);
    let count = || {
        rusqlite::Connection::open(d.state())
            .unwrap()
            .query_row("SELECT count(*) FROM attachment_blocks", [], |row| {
                row.get::<_, usize>(0)
            })
            .unwrap()
    };
    d.call(Operation::ThreadDelete { thread });
    assert_eq!(count(), 3);
    d.call(Operation::ThreadDelete { thread: fork });
    assert_eq!(count(), 0);
}

#[test]
fn attachments_never_send_text_alone_to_an_agent_without_image_support() {
    let d = Daemon::start("noimage");
    d.step("forbidden");
    let thread = d.thread();
    let image = d.root.join("not-a-text-file.txt");
    fs::write(&image, gif()).unwrap();
    let submit = |thread: Uuid| {
        d.run(&[
            "thread",
            "send",
            &thread.to_string(),
            "--vendor",
            "counts",
            "--attach",
            image.to_str().unwrap(),
            "--",
            "forbidden",
        ])
    };
    let out = submit(thread);
    assert!(out.status.success(), "{out:?}");
    until("missing warning", || !d.endings(thread).is_empty());
    assert_eq!(d.endings(thread), [Ending::Failed]);
    assert!(
        d.text(thread, ItemKind::Error)
            .contains("does not accept images")
    );
    let heard = fs::read_to_string(d.root.join("heard")).unwrap();
    assert!(
        heard.contains("initialize") && !heard.contains("session/prompt"),
        "{heard}"
    );
    // A rejection on a warm agent leaves its existing session usable.
    until("cold agent stayed", || !d.info(thread).agent);
    let thread = d.thread();
    d.step("ok");
    assert_eq!(d.send(thread, "counts", "ok"), "working");
    until("plain turn did not end", || d.endings(thread).len() == 1);
    let agent = d.pids("counts");
    assert_eq!(agent.len(), 1);
    assert!(submit(thread).status.success());
    until("no warning from warm agent", || {
        d.endings(thread).len() == 2
    });
    assert_eq!(d.endings(thread), [Ending::Done, Ending::Failed]);
    assert_eq!(d.pids("counts"), agent);
    assert_eq!(
        d.text(thread, ItemKind::Error)
            .matches("does not accept images")
            .count(),
        1
    );
    assert!(
        !fs::read_to_string(d.root.join("heard"))
            .unwrap()
            .contains("forbidden")
    );
}

/// The notices of `w1`, as a client lists them, and the cursor to follow them.
fn attention(d: &Daemon) -> (Vec<Resource>, String) {
    let selector = Selector {
        workspace: "w1".into(),
        kind: Some("Attention".into()),
        ..Default::default()
    };
    let list = Operation::ListResources {
        selector,
        continuation: None,
    };
    let Reply::Resources { page } = d.call(list) else {
        panic!()
    };
    let Next::Watch(cursor) = page.next else {
        panic!()
    };
    (page.items, cursor)
}

#[test]
fn every_client_sees_one_notice_read_once_and_withdrawn_by_the_answer() {
    let mut d = Daemon::start("attention");
    let thread = d.thread();
    d.send(thread, "quiet_after", "x");
    let asked = d.asked(thread, 1).remove(0);
    let (items, _) = attention(&d);
    assert_eq!(items.len(), 1);
    let notice = &items[0];
    assert_eq!(notice.spec["reason"], "permission");
    assert_eq!(notice.spec["request"], asked.request.to_string());
    assert_eq!(notice.status.phase, "unread");
    // A restart keeps it, and does not add another.
    d.crash(Duration::from_millis(200));
    d.asked(thread, 1);
    let (items, cursor) = attention(&d);
    assert_eq!(items.len(), 1);
    // Another client follows the list while this one reads it.
    let socket = d.root.join("run/daemon.sock");
    let end = Instant::now() + Duration::from_secs(10);
    let mut other = ControlClient::connect_until(&socket, end).unwrap();
    let mut follow = |cursor: &mut String| loop {
        let watch = Operation::Watch {
            selector: Selector {
                workspace: "w1".into(),
                kind: Some("Attention".into()),
                ..Default::default()
            },
            cursor: cursor.clone(),
            watch_id: Uuid::now_v7(),
            wait_ms: 2_000,
        };
        let end = Instant::now() + Duration::from_secs(10);
        if let Reply::Watched { frame: Some(frame) } = other.call_until(watch, end).unwrap() {
            *cursor = frame.cursor;
            // A removal is told as "deleting" first, as for any resource.
            let deleting = matches!(&frame.change,
                Change::Modified { resource } if resource.deletion_timestamp.is_some());
            if !deleting && !matches!(frame.change, Change::Heartbeat | Change::Bookmark) {
                return frame.change;
            }
        }
    };
    let mut cursor = cursor;
    let read = Operation::AttentionRead {
        workspace: "w1".into(),
        uid: items[0].uid,
    };
    let Reply::Resource { resource } = d.call(read) else {
        panic!()
    };
    assert_eq!(resource.status.phase, "read");
    match follow(&mut cursor) {
        Change::Modified { resource } => assert_eq!(resource.status.phase, "read"),
        other => panic!("{other:?}"),
    }
    // The answer withdraws it for everyone, and the end of the turn says so.
    d.answer(&asked, Uuid::now_v7(), option("yes")).unwrap();
    match follow(&mut cursor) {
        Change::Deleted { uid, .. } => assert_eq!(uid, items[0].uid.to_string()),
        other => panic!("{other:?}"),
    }
    d.step("go");
    until("not ended", || d.endings(thread) == [Ending::Done]);
    match follow(&mut cursor) {
        Change::Added { resource } => assert_eq!(resource.spec["reason"], "done"),
        other => panic!("{other:?}"),
    }
    // A client that comes back later lists only what still holds.
    let (items, _) = attention(&d);
    let reasons: Vec<_> = items.iter().map(|r| r.spec["reason"].clone()).collect();
    assert_eq!(reasons, ["done"]);
    // Someone else's workspace is not this one.
    let wrong = d.try_call(Operation::AttentionRead {
        workspace: "w2".into(),
        uid: items[0].uid,
    });
    assert!(wrong.is_err());
}

#[test]
fn acp_threads_receive_private_role_and_skills_bundle_respecting_ceiling() {
    let d = Daemon::start("role-delivery");
    let modes = "acp_mode = \"ask\"\nacp_modes = { deny = \"plan\", ask = \"ask\", edit = \"write\", full = \"full\" }";
    d.configure(&format!(
        "[vendors.role_delivery]\ncommand = {AGENT:?}\nargs = [\"role_delivery\"]\n{modes}\n"
    ));

    let read_turns = |d: &Daemon, thread: Uuid| -> Vec<Value> {
        d.text(thread, ItemKind::AgentMessage)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("valid role_delivery json"))
            .collect()
    };

    // 1) Read-only role (`reviewer`): receives private 0700/0600 bundle, deny/RO env, and role note once.
    let reader_workspace = d.root.join("reader-workspace");
    fs::create_dir(&reader_workspace).unwrap();
    let reader = d
        .thread_in(&reader_workspace, Some("reviewer"), None)
        .unwrap();
    assert_eq!(d.send(reader, "role_delivery", "first"), "working");
    until("first turn done", || d.endings(reader).len() == 1);
    assert_eq!(d.send(reader, "role_delivery", "second"), "working");
    until("second turn done", || d.endings(reader).len() == 2);

    let turns = read_turns(&d, reader);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["role"], "reviewer");
    assert_eq!(turns[0]["vendor"], "role_delivery");
    assert_eq!(turns[0]["ceiling"], "deny");
    assert_eq!(turns[0]["read_only"], "1");
    assert_eq!(turns[0]["argv"], serde_json::json!(["role_delivery"]));

    let skills_dir = PathBuf::from(turns[0]["skills_dir"].as_str().unwrap());
    assert!(skills_dir.starts_with(d.root.join("run/skills")));
    assert_eq!(
        fs::metadata(&skills_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for file in ["INSTRUCTIONS.md", "TASK.json", "delivery.json", "INDEX.md"] {
        let p = skills_dir.join(file);
        assert!(p.is_file(), "missing {file}");
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let guide = fs::read_to_string(skills_dir.join("INSTRUCTIONS.md")).unwrap();
    assert!(guide.contains("Permission ceiling deny. Read only true."));
    let task_json: Value =
        serde_json::from_slice(&fs::read(skills_dir.join("TASK.json")).unwrap()).unwrap();
    assert!(
        task_json["role_prompt"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    let delivery: Value =
        serde_json::from_slice(&fs::read(skills_dir.join("delivery.json")).unwrap()).unwrap();
    assert_eq!(delivery["adapter"], "acp");
    assert_eq!(delivery["role"], "reviewer");
    let skill_names: Vec<&str> = delivery["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(skill_names.contains(&"code-review"), "{skill_names:?}");
    assert!(skill_names.contains(&"poimen-comms"), "{skill_names:?}");

    // First turn carries user message at index 0 and role note at index 1; second turn does not repeat it.
    let p0 = turns[0]["prompt"].as_array().unwrap();
    assert_eq!(p0.len(), 2);
    assert_eq!(p0[0]["text"], "first");
    let note = p0[1]["text"].as_str().unwrap();
    assert!(
        note.contains("INSTRUCTIONS.md") && note.contains("TASK.json"),
        "{note}"
    );
    let p1 = turns[1]["prompt"].as_array().unwrap();
    assert_eq!(p1.len(), 1);
    assert_eq!(p1[0]["text"], "second");

    // Nothing was written into the thread's working directory.
    assert!(fs::read_dir(&reader_workspace).unwrap().next().is_none());

    // 2) Project tightening lowers coder from `edit` to `ask`, reflected in bundle and env.
    let project = d.root.join(".poimen");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("config.toml"),
        "schema_version = 1\n[roles.coder]\npermission_ceiling = \"ask\"\n",
    )
    .unwrap();
    let coder = d
        .thread_with(Some("coder"), Some(PermissionMode::Ask))
        .unwrap();
    assert_eq!(d.send(coder, "role_delivery", "patch"), "working");
    until("coder turn done", || d.endings(coder).len() == 1);
    let coder_turns = read_turns(&d, coder);
    assert_eq!(coder_turns[0]["role"], "coder");
    assert_eq!(coder_turns[0]["ceiling"], "ask");
    assert_eq!(coder_turns[0]["read_only"], "0");
    let coder_dir = PathBuf::from(coder_turns[0]["skills_dir"].as_str().unwrap());
    let coder_guide = fs::read_to_string(coder_dir.join("INSTRUCTIONS.md")).unwrap();
    assert!(coder_guide.contains("Permission ceiling ask. Read only false."));
    fs::remove_dir_all(&project).unwrap();

    // 3) Roleless thread receives no skills dir and no extra note block.
    let plain = d.thread();
    assert_eq!(d.send(plain, "role_delivery", "hi"), "working");
    until("plain turn done", || d.endings(plain).len() == 1);
    let plain_turns = read_turns(&d, plain);
    assert!(plain_turns[0]["skills_dir"].is_null());
    assert_eq!(plain_turns[0]["prompt"].as_array().unwrap().len(), 1);
}
