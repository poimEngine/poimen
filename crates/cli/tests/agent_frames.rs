//! An agent on pipes, held by the real `poimen holder` process.
#![cfg(target_os = "linux")]
use poimen_domain::session::SessionId;
use poimen_protocol::holder::{HolderRequestBody as Ask, HolderResponseBody as Answer, *};
use poimen_protocol::{ErrorCode, read_frame};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use std::{fs, thread};

const SESSION: SessionId = SessionId::new(1);

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}
fn alive(pid: u32) -> bool {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    stat.rsplit_once(')')
        .is_some_and(|(_, rest)| !rest.trim_start().starts_with(['Z', 'X']))
}

struct Holder {
    root: PathBuf,
    child: Child,
}
impl Holder {
    fn start(mode: &[&str], script: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("frames-{}-{n}", std::process::id()));
        fs::create_dir_all(root.join("run/sessions")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_poimen"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &root)
            .env("ROOT", &root)
            .env("BIN", env!("CARGO_BIN_EXE_poimen"))
            .args(["holder", "--session", "s1", "--linger-ms", "200", "--dir"])
            .arg(root.join("run/sessions/s1"))
            .args(mode)
            .args(["--", "/bin/sh", "-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let holder = Self { root, child };
        until("the holder did not start", || {
            holder.dir().join("meta.json").exists()
        });
        holder
    }
    fn agent(script: &str) -> Self {
        Self::start(&["--frames"], script)
    }
    fn dir(&self) -> PathBuf {
        self.root.join("run/sessions/s1")
    }
    fn client(&self) -> Client {
        Client::connect(&self.dir())
    }
    fn ended(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }
}
impl Drop for Holder {
    fn drop(&mut self) {
        if !self.ended() {
            let _ = self.client().ask(Ask::Terminate);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Client {
    stream: UnixStream,
    pid: u32,
    capabilities: Vec<String>,
}
impl Client {
    fn connect(dir: &Path) -> Self {
        let stream = UnixStream::connect(dir.join("holder.sock")).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut c = Self {
            stream,
            pid: 0,
            capabilities: vec![],
        };
        c.send(Ask::Hello {
            versions: vec![1],
            session: SESSION,
        });
        let hello: serde_json::Value = read_frame(&mut c.stream).unwrap();
        assert_eq!(hello["type"], "hello_ok", "{hello}");
        c.pid = hello["child_pid"].as_u64().unwrap() as u32;
        c.capabilities = serde_json::from_value(hello["capabilities"].clone()).unwrap();
        c
    }
    fn send(&mut self, body: Ask) {
        poimen_local::write_request(&mut self.stream, &HolderRequest { id: 1, body }).unwrap();
    }
    fn ask(&mut self, body: Ask) -> Answer {
        self.send(body);
        read_frame::<_, HolderResponse>(&mut self.stream)
            .unwrap()
            .body
    }
    fn code(&mut self, body: Ask) -> ErrorCode {
        match self.ask(body) {
            Answer::Error { code, .. } => code,
            other => panic!("expected an error, got {other:?}"),
        }
    }
    /// A whole frame, or `None` when the agent will send no more.
    fn frame(&mut self, seq: u64) -> Option<(FrameKind, u64, Vec<u8>)> {
        let mut all = Vec::new();
        loop {
            let ask = Ask::ReadFrame {
                seq,
                offset: all.len() as u64,
                wait_ms: 10_000,
            };
            match self.ask(ask) {
                Answer::Frame {
                    kind, size, data, ..
                } => {
                    all.extend(data);
                    if kind == FrameKind::TooLarge || all.len() as u64 == size {
                        return Some((kind, size, all));
                    }
                }
                Answer::Frames { closed: true, .. } => return None,
                other => panic!("no frame {seq}: {other:?}"),
            }
        }
    }
    fn text(&mut self, seq: u64) -> String {
        String::from_utf8(self.frame(seq).unwrap().2).unwrap()
    }
    fn confirm(&mut self, seq: u64) {
        assert_eq!(self.ask(Ask::ConfirmFrames { seq }), Answer::Done);
    }
    fn state(&mut self) -> (u64, u64, u64, Option<FrameStall>, bool) {
        match self.ask(Ask::FrameStatus) {
            Answer::Frames {
                first_seq,
                next_seq,
                pending_bytes,
                stall,
                closed,
            } => (first_seq, next_seq, pending_bytes, stall, closed),
            other => panic!("{other:?}"),
        }
    }
    fn part(&mut self, input_seq: u64, offset: u64, data: &[u8], last: bool) -> Answer {
        self.ask(Ask::WriteFrame {
            input_seq,
            offset,
            data: data.to_vec(),
            last,
        })
    }
}

/// Not a check of its own: `a_killed_reader...` runs it as another process.
#[test]
fn reader_process() {
    let Some(dir) = std::env::var_os("READER_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let stored = dir.join("../../../stored");
    let mut known = fs::read_to_string(&stored).map_or(0, |t| t.lines().count() as u64);
    // One append per frame, so a kill never leaves half of the store behind.
    let mut store = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&stored)
        .unwrap();
    let mut c = Client::connect(&dir);
    let mut seq = c.state().0;
    while let Some((_, _, data)) = c.frame(seq) {
        // Like the daemon: store first, confirm later. A crash can fall between.
        if known < seq {
            assert_eq!(known + 1, seq, "the holder released a frame not stored");
            store.write_all(&[&data[..], b"\n"].concat()).unwrap();
            known = seq;
        }
        c.confirm(seq);
        seq += 1;
    }
}

#[test]
fn a_killed_reader_loses_and_repeats_nothing() {
    let holder = Holder::agent("i=0; while [ $i -lt 3000 ]; do i=$((i+1)); echo \"line $i\"; done");
    let stored = holder.root.join("stored");
    let pid = holder.client().pid;
    let reader = || {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "reader_process"])
            .env("READER_DIR", holder.dir())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let count = || fs::read_to_string(&stored).map_or(0, |t| t.lines().count());
    for round in 1..=4 {
        let mut victim = reader();
        until("the reader stored nothing", || count() >= round * 200);
        victim.kill().unwrap();
        victim.wait().unwrap();
    }
    let before = count();
    assert!(before < 3000, "every kill must fall during the output");
    assert_eq!(holder.client().pid, pid);
    assert!(reader().wait().unwrap().success());
    let expected: String = (1..=3000).map(|n| format!("line {n}\n")).collect();
    assert_eq!(fs::read_to_string(&stored).unwrap(), expected);
}

#[test]
fn an_agent_nobody_reads_waits_and_then_delivers_everything() {
    // 40 lines of 1 MiB. The journal holds 32.
    let script = "i=0; while [ $i -lt 40 ]; do i=$((i+1)); printf '%s ' $i; \
                  head -c 1048576 /dev/zero | tr '\\0' x; echo; done; echo done >&2";
    let holder = Holder::agent(script);
    let mut c = holder.client();
    until("the journal never filled", || c.state().3.is_some());
    let full = c.state();
    thread::sleep(Duration::from_millis(400));
    assert_eq!(c.state(), full, "it kept reading");
    assert_eq!(full.3, Some(FrameStall::Full));
    assert!(full.2 <= 32 * 1024 * 1024 && alive(c.pid));
    let rss = fs::read_to_string(format!("/proc/{}/status", holder.child.id())).unwrap();
    let rss: u64 = rss
        .lines()
        .find_map(|l| {
            l.strip_prefix("VmRSS:")?
                .trim()
                .strip_suffix(" kB")?
                .parse()
                .ok()
        })
        .unwrap();
    assert!(rss < 24 * 1024, "the holder uses {rss} KiB");
    for seq in 1..=40 {
        let (kind, size, data) = c.frame(seq).unwrap();
        let head = format!("{seq} ");
        assert_eq!((kind, size), (FrameKind::Complete, data.len() as u64));
        assert!(data.starts_with(head.as_bytes()));
        assert_eq!(data.len(), head.len() + 1024 * 1024);
        c.confirm(seq);
    }
    assert_eq!(c.frame(41), None);
}

#[test]
fn bad_lines_are_marked_and_the_last_ones_wait_for_the_daemon() {
    let mut holder = Holder::agent(
        "printf 'a\\377b\\n\\n'; head -c 9000000 /dev/zero | tr '\\0' x; echo; \
         echo next; echo secret-log >&2; printf unfinished",
    );
    let mut c = holder.client();
    assert_eq!(c.capabilities, [WAIT_REVISION, FRAMES]);
    until("the agent did not end", || c.state().4);
    // Well past the usual linger, with the daemon away.
    thread::sleep(Duration::from_millis(900));
    assert!(!holder.ended(), "it left with unread frames");
    assert_eq!(c.frame(1).unwrap().2, b"a\xffb");
    assert_eq!(c.frame(2).unwrap().2, b"");
    assert_eq!(c.frame(3), Some((FrameKind::TooLarge, 9_000_000, vec![])));
    assert_eq!(c.text(4), "next");
    let last = (FrameKind::Partial, 10, b"unfinished".to_vec());
    assert_eq!(c.frame(5), Some(last));
    assert_eq!(c.frame(6), None);
    match c.ask(Ask::Snapshot) {
        Answer::Snapshot { data, .. } => assert_eq!(data, b"secret-log\n"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        c.code(Ask::ConfirmFrames { seq: 6 }),
        ErrorCode::InvalidRequest
    );
    let past = Ask::ReadFrame {
        seq: 1,
        offset: 9,
        wait_ms: 0,
    };
    assert_eq!(c.code(past), ErrorCode::InvalidRequest);
    // Nothing with the conversation can be opened by name.
    let journal = holder.root.join(".local/state/poimen");
    let named = Command::new("find")
        .arg(journal)
        .args(["-type", "f"])
        .output();
    assert!(named.unwrap().stdout.is_empty());
    c.confirm(5);
    until("it did not leave after the last confirmation", || {
        holder.ended()
    });
}

#[test]
fn a_message_arrives_whole_once_or_not_at_all() {
    let holder = Holder::agent("while IFS= read -r line; do echo \"got ${#line}\"; done");
    let mut c = holder.client();
    assert_eq!(c.part(1, 0, b"lost", false), Answer::Done);
    drop(c);
    let mut c = holder.client();
    // The rest of a message that another connection started.
    assert_eq!(
        c.code_of_part(1, 4, b"rest", true),
        ErrorCode::InvalidRequest
    );
    let half = [b'x'; MAX_CHUNK_BYTES];
    assert_eq!(c.part(2, 0, &half, false), Answer::Done);
    assert_eq!(c.part(2, half.len() as u64, &half, true), Answer::Done);
    assert_eq!(c.part(2, 0, b"again", true), Answer::Duplicate);
    assert_eq!(c.part(3, 0, b"end", true), Answer::Done);
    assert_eq!(c.text(1), format!("got {}", 2 * half.len()));
    assert_eq!(c.text(2), "got 3");
    assert_eq!(c.state().1, 3);
    assert_eq!(
        c.code_of_part(4, 0, b"two\nlines", true),
        ErrorCode::InvalidRequest
    );
    assert_eq!(c.code_of_part(4, 0, b"", true), ErrorCode::InvalidRequest);
    let mut offset = 0;
    let refused = loop {
        match c.part(4, offset, &half, false) {
            Answer::Done => offset += half.len() as u64,
            Answer::Error { code, .. } => break code,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(refused, ErrorCode::FrameTooLarge);
    assert_eq!(offset as usize, 31 * MAX_CHUNK_BYTES);
}
impl Client {
    fn code_of_part(&mut self, seq: u64, offset: u64, data: &[u8], last: bool) -> ErrorCode {
        match self.part(seq, offset, data, last) {
            Answer::Error { code, .. } => code,
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn stopping_an_agent_ends_everything_it_started() {
    let mut holder = Holder::agent("sleep 300 & echo $!; setsid sleep 300 & echo $!; wait");
    let mut c = holder.client();
    let pids: Vec<u32> = (1..=2).map(|n| c.text(n).parse().unwrap()).collect();
    assert!(pids.iter().all(|p| alive(*p)));
    match c.ask(Ask::Status) {
        Answer::Status { status } => {
            assert!(status.rss_bytes.is_some_and(|b| b > 0));
            assert!(status.descendant_count.is_some_and(|n| n >= 2));
            assert_eq!((status.rows, status.history), (0, None));
        }
        other => panic!("{other:?}"),
    }
    // As on a PTY, the session identifies what belongs to the agent.
    let stat = fs::read_to_string(format!("/proc/{}/stat", c.pid)).unwrap();
    let session = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(3);
    assert_eq!(session, Some(c.pid.to_string().as_str()));
    assert_eq!(c.ask(Ask::Terminate), Answer::Done);
    until("the holder stayed", || holder.ended());
    assert!(!pids.iter().any(|p| alive(*p)));

    // One that already ended, with frames nobody read.
    let mut holder = Holder::agent("echo unread");
    let mut c = holder.client();
    until("the agent did not end", || c.state().4);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(c.ask(Ask::Terminate), Answer::Done);
    until("the holder stayed", || holder.ended());
}

#[test]
fn a_descendant_that_keeps_the_pipe_open_does_not_hold_the_end() {
    let holder = Holder::agent("sleep 300 & echo $!; exit 3");
    let mut c = holder.client();
    let left: u32 = c.text(1).parse().unwrap();
    assert_eq!(c.frame(2), None);
    match c.ask(Ask::Status) {
        Answer::Status { status } => {
            assert_eq!(status.exit, Some(poimen_protocol::ExitInfo::Code(3)))
        }
        other => panic!("{other:?}"),
    }
    let _ = Command::new("kill").arg(left.to_string()).status();
}

#[test]
fn each_kind_of_session_refuses_the_requests_of_the_other() {
    let status = Ask::FrameStatus;
    let agent = Holder::agent("sleep 300");
    let mut c = agent.client();
    let size = Ask::Resize { rows: 20, cols: 20 };
    for ask in [size, Ask::Screen, Ask::Subscribe { from: None }] {
        assert_eq!(c.code(ask), ErrorCode::InvalidState);
    }
    let shell = Holder::start(&[], "sleep 300");
    let mut c = shell.client();
    assert_eq!(c.capabilities, [WAIT_REVISION]);
    assert_eq!(c.code(status), ErrorCode::InvalidState);
    assert_eq!(c.code_of_part(1, 0, b"x", true), ErrorCode::InvalidState);
}

#[test]
fn an_agent_cannot_read_or_answer_through_its_holder() {
    // The agent runs this same test program against its own holder.
    let me = std::env::current_exe().unwrap();
    let script = format!(
        "sleep 0.5; READER_DIR= INTRUDER=$ROOT/run/sessions/s1 '{}' --exact intruder >/dev/null; \
         cat $ROOT/said",
        me.display()
    );
    let holder = Holder::agent(&script);
    let mut c = holder.client();
    assert_eq!(c.text(1), "PermissionDenied".repeat(5));
}
#[test]
fn intruder() {
    let Some(dir) = std::env::var_os("INTRUDER") else {
        return;
    };
    let mut c = Client::connect(Path::new(&dir));
    let read = Ask::ReadFrame {
        seq: 1,
        offset: 0,
        wait_ms: 0,
    };
    let mut said = String::new();
    for ask in [
        read,
        Ask::ConfirmFrames { seq: 1 },
        Ask::FrameStatus,
        Ask::Snapshot,
    ] {
        said += &format!("{:?}", c.code(ask));
    }
    said += &format!("{:?}", c.code_of_part(1, 0, b"yes", true));
    fs::write(Path::new(&dir).join("../../../said"), said + "\n").unwrap();
}
