//! Turns with an offline ACP agent through the daemon and its real holder.
#![cfg(target_os = "linux")]
use poimen_config::VendorSpec;
use poimen_daemon::{Config, Conversations, current_uid, serve_with_conversations};
use poimen_domain::thread::{Ending, ItemKind, ThreadChange};
use poimen_protocol::v2::git::GitPath;
use poimen_sdk::{ControlClient, control::*};
use serde_json::{Value, json};
use std::cell::Cell;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, thread};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");
const AGENT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/fake-agent/acp"
);
const SECRET: &str = "sk-synthetic-0123456789abcdef";

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn vendor(scenario: &str) -> VendorSpec {
    VendorSpec {
        name: "fake".into(),
        command: AGENT.into(),
        args: vec![scenario.into()],
        default_model: None,
        model_flag: None,
        skills_mode: Default::default(),
        acp_mode: Some("ask".into()),
        disabled: false,
        builtin: false,
    }
}

/// Not a check of its own: the tests run it as the daemon process. No request
/// starts a turn yet, so each file in `ask` stands for one.
#[test]
fn daemon_process() {
    let Some(root) = std::env::var_os("TURNS_ROOT").map(PathBuf::from) else {
        return;
    };
    let config = Config {
        runtime_dir: root.join("run"),
        holder_program: BIN.into(),
        holder_args: vec!["holder".into()],
        owner_uid: current_uid().unwrap(),
    };
    let work = move |turns: Conversations| {
        thread::spawn(move || {
            for n in 0.. {
                let ask = root.join(format!("ask/{n}"));
                while !ask.exists() {
                    thread::sleep(Duration::from_millis(5));
                }
                let ask: Value = serde_json::from_slice(&fs::read(ask).unwrap()).unwrap();
                let uid = |key: &str| ask[key].as_str().unwrap().parse::<Uuid>().unwrap();
                let answer = match ask["text"].as_str() {
                    None => turns.cancel(uid("thread")).to_string(),
                    Some(text) => {
                        let mut to = vendor(ask["scenario"].as_str().unwrap());
                        match &*to.args[0] {
                            "missing" => to.command = "/nonexistent/agent".into(),
                            "terminal" => to.acp_mode = None,
                            _ => {}
                        }
                        match turns.send(uid("thread"), uid("turn"), text, &to) {
                            Ok(()) => "ok".into(),
                            Err(code) => code.into(),
                        }
                    }
                };
                put(&root.join(format!("answer/{n}")), answer);
            }
        });
    };
    serve_with_conversations(config, Arc::default(), work).unwrap();
}

/// Appears complete.
fn put(path: &Path, text: String) {
    let draft = path.with_extension("draft");
    fs::write(&draft, text).unwrap();
    fs::rename(draft, path).unwrap();
}

struct Daemon {
    root: PathBuf,
    child: Child,
    asked: Cell<usize>,
}
impl Daemon {
    fn start(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("turns-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let daemon = Self {
            child: Self::spawn(&root),
            root,
            asked: Cell::new(0),
        };
        assert!(daemon.run(&["workspace", "new"]).status.success());
        daemon
    }
    fn isolate<'a>(root: &Path, command: &'a mut Command) -> &'a mut Command {
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .stdin(Stdio::null())
    }
    fn spawn(root: &Path) -> Child {
        for dir in ["ask", "answer"] {
            let _ = fs::remove_dir_all(root.join(dir));
            fs::create_dir(root.join(dir)).unwrap();
        }
        let child = Self::isolate(root, &mut Command::new(std::env::current_exe().unwrap()))
            .args(["--exact", "daemon_process"])
            .env("TURNS_ROOT", root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        until("the daemon did not start", || {
            UnixStream::connect(root.join("run/daemon.sock")).is_ok()
        });
        child
    }
    fn crash(&mut self, down: Duration) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        thread::sleep(down);
        self.child = Self::spawn(&self.root);
        self.asked.set(0);
    }
    fn run(&self, args: &[&str]) -> Output {
        Self::isolate(&self.root, &mut Command::new(BIN))
            .arg("--runtime-dir")
            .arg(self.root.join("run"))
            .args(args)
            .output()
            .unwrap()
    }
    fn ask(&self, ask: Value) -> String {
        let n = self.asked.replace(self.asked.get() + 1);
        put(&self.root.join(format!("ask/{n}")), ask.to_string());
        let answer = self.root.join(format!("answer/{n}"));
        until("no answer", || answer.exists());
        fs::read_to_string(answer).unwrap()
    }
    fn send(&self, thread: Uuid, scenario: &str, text: &str) -> String {
        let turn = Uuid::now_v7();
        self.ask(json!({"thread": thread, "turn": turn, "scenario": scenario, "text": text}))
    }
    fn cancel(&self, thread: Uuid) -> bool {
        self.ask(json!({"thread": thread})) == "true"
    }
    fn call(&self, op: Operation) -> Reply {
        let end = Instant::now() + Duration::from_secs(10);
        ControlClient::connect_until(&self.root.join("run/daemon.sock"), end)
            .unwrap()
            .call_until(op, end)
            .unwrap()
    }
    fn thread(&self) -> Uuid {
        let request_id = Uuid::now_v7();
        self.call(Operation::ThreadCreate {
            workspace: "w1".into(),
            request_id,
            title: "talk".into(),
            cwd: GitPath::new(self.root.as_os_str().as_encoded_bytes()),
        });
        request_id
    }
    /// The processes with this daemon's folder in their arguments, and the agent.
    fn processes(&self) -> usize {
        let run = self.root.join("run/").display().to_string();
        let all = fs::read_dir("/proc").unwrap().flatten();
        all.filter_map(|p| fs::read(p.path().join("cmdline")).ok())
            .filter(|c| String::from_utf8_lossy(c).contains(&run))
            .count()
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
        assert_eq!(self.send(thread, scenario, "world"), "ok", "{scenario}");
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
    assert_eq!(d.send(thread, "complete", "again"), "ok");
    until("no second turn", || d.endings(thread).len() == 2);
    assert_eq!(d.endings(thread), [Ending::Done, Ending::Done]);
    let said = d.text(thread, ItemKind::AgentMessage);
    assert_eq!(said, "Hello worldDone.Hello againDone.");
    assert_eq!(d.processes(), agents);
    // Closing the agent leaves the conversation ready for another one.
    assert!(d.run(&["stop", "s1"]).status.success());
    until("the agent stayed", || d.processes() == 0);
    until("no third turn", || d.send(thread, "limit", "third") == "ok");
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
        ("exit_in_turn", ended),
        ("missing", "The agent could not be started."),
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
    assert_eq!(error, "The agent answered with error -32000.");
    assert!(d.processes() > 0);
    until("the secret stayed", || !holds(&d.root, SECRET));
}

#[test]
fn refusals_and_cancellation_reach_the_agent() {
    let d = Daemon::start("refused");
    for (scenario, text) in [
        ("files", "fs/read_text_fileterminal/create"),
        ("permission", "touch file"),
    ] {
        let (thread, ending) = d.turn(scenario);
        assert_eq!(ending, Ending::Done, "{scenario}");
        assert_eq!(d.text(thread, ItemKind::Request), text);
    }
    let thread = d.thread();
    assert!(!d.cancel(thread));
    assert_eq!(d.send(thread, "cancel", "x"), "ok");
    d.says(thread, "working");
    assert_eq!(d.send(thread, "cancel", "x"), "conflict");
    assert!(d.cancel(thread));
    assert!(!d.cancel(thread));
    until("not cancelled", || d.endings(thread) == [Ending::Cancelled]);
}

#[test]
fn a_crash_of_the_daemon_fails_the_turn_and_stops_its_agent() {
    let mut d = Daemon::start("crash");
    let thread = d.thread();
    assert_eq!(d.send(thread, "wait", "x"), "ok");
    d.says(thread, "working");
    let (idle, _) = d.turn("complete");
    d.crash(Duration::ZERO);
    until("not failed", || d.endings(thread) == [Ending::Failed]);
    let why = "Poimen restarted during this turn.";
    assert_eq!(d.text(thread, ItemKind::Error), why);
    until("an agent stayed", || d.processes() == 0);
    // A finished turn does not change.
    assert_eq!(d.endings(idle), [Ending::Done]);
    for (thread, before) in [(thread, Ending::Failed), (idle, Ending::Done)] {
        until("still closing", || d.send(thread, "complete", "x") == "ok");
        until("no new turn", || {
            d.endings(thread) == [before, Ending::Done]
        });
    }
}

#[test]
fn an_agent_from_before_a_crash_is_gone_before_the_next_one_starts() {
    let mut d = Daemon::start("before");
    // This one ends on its own while nobody reads it.
    let alone = d.thread();
    assert_eq!(d.send(alone, "exit_later", "x"), "ok");
    d.says(alone, "working");
    // This one takes its time to stop.
    let (slow, _) = d.turn("stubborn");
    d.crash(Duration::from_millis(1500));
    assert_eq!(d.send(slow, "complete", "x"), "conflict");
    until("a process stayed", || d.processes() == 0);
    assert_eq!(d.endings(alone), [Ending::Failed]);
    until("still closing", || d.send(slow, "complete", "x") == "ok");
    until("no new turn", || {
        d.endings(slow) == [Ending::Done, Ending::Done]
    });
}

#[test]
fn what_cannot_be_sent_starts_nothing() {
    let d = Daemon::start("invalid");
    let thread = d.thread();
    assert_eq!(d.send(thread, "terminal", "x"), "not_structured");
    let long = "\u{1}".repeat(200_000);
    assert_eq!(d.send(thread, "complete", &long), "message_too_large");
    assert_eq!(d.send(Uuid::now_v7(), "complete", "x"), "not_found");
    assert!(d.changes(thread).is_empty() && d.processes() == 0);
}
