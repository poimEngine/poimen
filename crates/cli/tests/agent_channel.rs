//! An agent on pipes through the real daemon, killed while it reads.
use poimen_daemon::agent_channel::{AgentChannel, Received};
use poimen_daemon::{Config, current_uid, query_status, read_meta, serve, session_dir};
use poimen_domain::session::SessionId;
use poimen_protocol::holder::FrameKind;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");
const FIRST: SessionId = SessionId::new(1);
const WAIT: Duration = Duration::from_secs(10);

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}
fn alive(pid: u32) -> bool {
    poimen_local::process::process(pid).is_some()
}

/// Not a check of its own: the tests run it as the daemon process. No command
/// starts an agent this way yet, so its holders get the flag from the settings.
#[test]
fn daemon_process() {
    let Some(root) = std::env::var_os("CHANNEL_ROOT").map(PathBuf::from) else {
        return;
    };
    let runtime = root.join("run");
    if std::env::var_os("CHANNEL_READS").is_some() {
        let (dir, stored) = (session_dir(&runtime, FIRST), root.join("stored"));
        thread::spawn(move || {
            until("no agent", || AgentChannel::open(&dir, FIRST).is_ok());
            store_all(&dir, &stored);
        });
    }
    serve(Config {
        runtime_dir: runtime,
        holder_program: BIN.into(),
        holder_args: vec!["holder".into(), "--frames".into()],
        owner_uid: current_uid().unwrap(),
    })
    .unwrap();
}

/// Store first and confirm later. A crash can fall between the two.
fn store_all(dir: &Path, stored: &Path) {
    let mut known = fs::read_to_string(stored).map_or(0, |t| t.lines().count() as u64);
    let mut store = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(stored)
        .unwrap();
    let mut channel = AgentChannel::open(dir, FIRST).unwrap();
    for seq in channel.first_unconfirmed().. {
        let Received::Frame { data, .. } = channel.read(seq, WAIT).unwrap() else {
            return;
        };
        if known < seq {
            store.write_all(&[&data[..], b"\n"].concat()).unwrap();
            known = seq;
        }
        channel.confirm(seq).unwrap();
    }
}

struct Instance {
    root: PathBuf,
    daemon: Child,
}
impl Instance {
    fn start(name: &str, reads: bool) -> Self {
        let root = std::env::temp_dir().join(format!("channel-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let daemon = Self::daemon(&root, reads);
        Self { root, daemon }
    }
    fn daemon(root: &Path, reads: bool) -> Child {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "daemon_process"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", root)
            .env("CHANNEL_ROOT", root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if reads {
            command.env("CHANNEL_READS", "1");
        }
        let child = command.spawn().unwrap();
        until("the daemon did not start", || {
            UnixStream::connect(root.join("run/daemon.sock")).is_ok()
        });
        child
    }
    fn crash(&mut self, reads: bool) {
        self.daemon.kill().unwrap();
        self.daemon.wait().unwrap();
        self.daemon = Self::daemon(&self.root, reads);
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.root)
            .arg("--runtime-dir")
            .arg(self.root.join("run"))
            .args(args)
            .output()
            .unwrap()
    }
    fn agent(&self, script: &str) {
        let out = self.run(&["start", "--", "/bin/sh", "-c", script]);
        assert!(out.status.success(), "{out:?}");
    }
    fn dir(&self) -> PathBuf {
        session_dir(&self.root.join("run"), FIRST)
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        for id in ["s1", "s2", "s3", "s4"] {
            let _ = self.run(&["stop", id]);
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_killed_daemon_continues_with_the_same_agent() {
    let mut i = Instance::start("crash", true);
    // Slow enough that every crash falls during the output.
    i.agent("i=0; while [ $i -lt 4000 ]; do i=$((i+1)); echo \"line $i\"; [ $((i%20)) = 0 ] && sleep .02; done; echo end");
    let pid = read_meta(&i.dir()).unwrap().child_pid;
    let stored = i.root.join("stored");
    let count = || fs::read_to_string(&stored).map_or(0, |t| t.lines().count());
    for round in 1..=4 {
        until("nothing stored", || count() >= round * 300);
        i.crash(true);
        assert!(count() < 4000 && alive(pid), "the crash came too late");
        assert_eq!(read_meta(&i.dir()).unwrap().child_pid, pid);
    }
    until("the output did not finish", || count() == 4001);
    let mut expected: String = (1..=4000).map(|n| format!("line {n}\n")).collect();
    expected += "end\n";
    assert_eq!(fs::read_to_string(&stored).unwrap(), expected);
}

#[test]
fn an_agent_that_ended_while_the_daemon_was_down_blocks_nothing() {
    let mut i = Instance::start("ended", false);
    i.agent("read -r go; echo \"got $go\"; echo bye");
    let sent = AgentChannel::open(&i.dir(), FIRST).unwrap().send(1, b"now");
    assert!(sent.unwrap());
    until("the agent did not end", || {
        query_status(&i.dir(), FIRST).unwrap().exit.is_some()
    });
    // Its holder waits for the reader. Starting another one must not.
    i.agent("sleep 300");
    i.crash(false);
    let mut channel = AgentChannel::open(&i.dir(), FIRST).unwrap();
    let mut texts = vec![];
    while let Received::Frame { kind, data, .. } =
        channel.read(texts.len() as u64 + 1, WAIT).unwrap()
    {
        assert_eq!(kind, FrameKind::Complete);
        texts.push(String::from_utf8(data).unwrap());
    }
    assert_eq!(texts, ["got now", "bye"]);
    let holder = read_meta(&i.dir()).unwrap().holder_pid;
    channel.confirm(2).unwrap();
    until("the holder stayed", || !alive(holder));
}

#[test]
fn concurrent_short_agents_leave_frames_but_do_not_block_restarts() {
    let mut instance = Instance::start("short", false);
    let run = instance.root.join("run");
    let ids = [1, 2, 3, 4].map(SessionId::new);
    // Both children exit together, leaving their holders alive for delivery.
    for _ in 0..2 {
        instance.agent("read -r message; echo \"$message\"");
    }
    thread::scope(|scope| {
        for id in &ids[..2] {
            let dir = session_dir(&run, *id);
            scope.spawn(move || {
                let mut channel = AgentChannel::open(&dir, *id).unwrap();
                assert!(channel.send(1, id.to_string().as_bytes()).unwrap());
            });
        }
    });
    let ended = |id| {
        query_status(&session_dir(&run, id), id)
            .unwrap()
            .exit
            .is_some()
    };
    until("first pair did not exit", || ended(ids[0]) && ended(ids[1]));
    // No List or Inspect calls to refresh the registry before these launches.
    thread::scope(|scope| {
        scope.spawn(|| instance.agent("echo next"));
        scope.spawn(|| instance.agent("echo next"));
    });
    until("second pair did not exit", || {
        ended(ids[2]) && ended(ids[3])
    });
    let holders = ids.map(|id| read_meta(&session_dir(&run, id)).unwrap().holder_pid);
    instance.crash(false);
    for (index, id) in ids.into_iter().enumerate() {
        let dir = session_dir(&run, id);
        assert_eq!(read_meta(&dir).unwrap().holder_pid, holders[index]);
        let mut channel = AgentChannel::open(&dir, id).unwrap();
        assert_eq!(channel.first_unconfirmed(), 1);
        let expected = if index < 2 {
            id.to_string()
        } else {
            "next".to_owned()
        };
        assert_eq!(
            channel.read(1, WAIT).unwrap(),
            Received::Frame {
                kind: FrameKind::Complete,
                size: expected.len() as u64,
                data: expected.into_bytes(),
            }
        );
        assert_eq!(channel.read(2, WAIT).unwrap(), Received::Ended);
        channel.confirm(1).unwrap();
    }
    until("holders stayed after acknowledgement", || {
        holders.iter().all(|&pid| !alive(pid))
    });
}

#[test]
fn messages_are_exact_and_stop_ends_the_tree() {
    let i = Instance::start("stop", false);
    i.agent("sleep 300 & echo $!; exec cat");
    let mut channel = AgentChannel::open(&i.dir(), FIRST).unwrap();
    let Received::Frame { data, .. } = channel.read(1, WAIT).unwrap() else {
        panic!("no pid");
    };
    let child: u32 = String::from_utf8(data).unwrap().parse().unwrap();
    let line = vec![b'z'; 100_000];
    assert!(channel.send(1, &line).unwrap());
    assert!(!channel.send(1, &line).unwrap());
    let expected = Received::Frame {
        kind: FrameKind::Complete,
        size: 100_000,
        data: line,
    };
    assert_eq!(channel.read(2, WAIT).unwrap(), expected);
    assert_eq!(channel.read(3, Duration::ZERO).unwrap(), Received::Pending);
    assert!(channel.send(2, b"two\nlines").is_err());

    // A screen that does not exist is an error, not an empty terminal.
    let screen = i.run(&["pane", "read", "w1:p1"]);
    assert!(!screen.status.success(), "{screen:?}");
    assert!(String::from_utf8_lossy(&screen.stderr).contains("no terminal"));

    let agent = read_meta(&i.dir()).unwrap();
    assert!(i.run(&["stop", "s1"]).status.success());
    until("something survived", || {
        ![child, agent.child_pid, agent.holder_pid]
            .into_iter()
            .any(alive)
    });
}
