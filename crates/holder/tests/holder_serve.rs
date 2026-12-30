use poimen_domain::session::SessionId;
use poimen_holder::pty::Size;
use poimen_holder::{Config, serve};
use poimen_local::process::process;
use poimen_local::write_request;
use poimen_protocol::holder::*;
use poimen_protocol::{ErrorCode, ExitInfo, read_frame};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SIZE: Size = Size { rows: 24, cols: 80 };

fn unique_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "ph-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ))
}

struct RunningHolder {
    session: SessionId,
    dir: PathBuf,
    handle: Option<JoinHandle<std::io::Result<()>>>,
}

impl RunningHolder {
    fn start(
        session: SessionId,
        dir: PathBuf,
        program: &str,
        args: Vec<String>,
        linger: Duration,
    ) -> Self {
        let cfg = Config {
            session,
            dir: dir.clone(),
            program: program.to_string(),
            args,
            cwd: None,
            size: SIZE,
            linger,
            context: None,
            extra_env: Default::default(),
        };
        let handle = thread::spawn(move || serve(cfg));
        let meta = dir.join("meta.json");
        let sock = dir.join("holder.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(meta.exists() && sock.exists()) {
            assert!(
                Instant::now() < deadline,
                "holder did not create socket and meta.json in time"
            );
            thread::sleep(Duration::from_millis(10));
        }
        Self {
            session,
            dir,
            handle: Some(handle),
        }
    }

    fn sock(&self) -> PathBuf {
        self.dir.join("holder.sock")
    }

    fn meta(&self) -> PathBuf {
        self.dir.join("meta.json")
    }

    fn connect(&self) -> Client {
        let stream = UnixStream::connect(self.sock()).expect("connect to holder.sock");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Client { stream, next_id: 1 }
    }

    fn connect_and_hello(&self) -> (Client, u32) {
        let mut c = self.connect();
        let pid = c.hello(self.session);
        (c, pid)
    }

    fn join(mut self) -> std::io::Result<()> {
        let h = self.handle.take().expect("already joined");
        let res = h.join().expect("holder thread panicked");
        let _ = fs::remove_dir_all(&self.dir);
        res
    }
}

impl Drop for RunningHolder {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            if self.sock().exists()
                && let Ok(stream) = UnixStream::connect(self.sock())
            {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                let mut c = Client { stream, next_id: 1 };
                let _ = write_request(
                    &mut c.stream,
                    &HolderRequest {
                        id: 1,
                        body: HolderRequestBody::Hello {
                            versions: vec![1],
                            session: self.session,
                        },
                    },
                );
                let _ = read_frame::<_, HolderResponse>(&mut c.stream);
                let _ = write_request(
                    &mut c.stream,
                    &HolderRequest {
                        id: 2,
                        body: HolderRequestBody::Terminate,
                    },
                );
                let _ = read_frame::<_, HolderResponse>(&mut c.stream);
            }
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Client {
    stream: UnixStream,
    next_id: u64,
}

impl Client {
    fn send(&mut self, body: HolderRequestBody) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        write_request(&mut self.stream, &HolderRequest { id, body }).expect("write_frame");
        id
    }

    fn recv(&mut self) -> HolderResponse {
        read_frame(&mut self.stream).expect("read_frame")
    }

    fn call(&mut self, body: HolderRequestBody) -> HolderResponseBody {
        let id = self.send(body);
        let res = self.recv();
        assert_eq!(res.id, id, "response id must echo request id");
        res.body
    }

    fn hello(&mut self, session: SessionId) -> u32 {
        match self.call(HolderRequestBody::Hello {
            versions: vec![1],
            session,
        }) {
            HolderResponseBody::HelloOk { version, child_pid } => {
                assert_eq!(version, 1);
                child_pid
            }
            other => panic!("expected HelloOk, got {other:?}"),
        }
    }
}

fn sh_args(script: &str) -> Vec<String> {
    vec!["-c".to_string(), script.to_string()]
}

fn mode_bits(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn proc_alive(pid: u32) -> bool {
    process(pid).is_some()
}

fn wait_snapshot_contains(c: &mut Client, needle: &str) -> (u64, String) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match c.call(HolderRequestBody::Snapshot) {
            HolderResponseBody::Snapshot { offset, data } => {
                let text = String::from_utf8_lossy(&data).into_owned();
                if text.contains(needle) {
                    return (offset, text);
                }
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle:?} in snapshot"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn hello_checks_handshake_version_and_session() {
    let session = SessionId::new(11);
    let h = RunningHolder::start(
        session,
        unique_dir(),
        "sh",
        sh_args("sleep 30"),
        Duration::from_millis(100),
    );
    let mut c = h.connect();

    // Non-hello before handshake must fail.
    match c.call(HolderRequestBody::Status) {
        HolderResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::HandshakeRequired),
        other => panic!("expected HandshakeRequired, got {other:?}"),
    }

    // Wrong version must fail.
    match c.call(HolderRequestBody::Hello {
        versions: vec![99],
        session,
    }) {
        HolderResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::UnsupportedVersion),
        other => panic!("expected UnsupportedVersion, got {other:?}"),
    }

    // Wrong session must answer UnknownSession and leave the connection unauthenticated.
    match c.call(HolderRequestBody::Hello {
        versions: vec![1],
        session: SessionId::new(999),
    }) {
        HolderResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::UnknownSession),
        other => panic!("expected UnknownSession, got {other:?}"),
    }
    match c.call(HolderRequestBody::Status) {
        HolderResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::HandshakeRequired),
        other => panic!("expected HandshakeRequired after failed hello, got {other:?}"),
    }

    // Correct hello succeeds and matches meta.json.
    let child_pid = c.hello(session);
    let meta: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(h.meta()).unwrap()).unwrap();
    assert_eq!(meta["session"], session.to_string());
    assert_eq!(meta["holder_pid"], std::process::id() as u64);
    assert_eq!(meta["child_pid"], child_pid as u64);

    assert_eq!(
        c.call(HolderRequestBody::Terminate),
        HolderResponseBody::Done
    );
    h.join().unwrap();
}

#[test]
fn permissions_on_directory_socket_and_meta_are_tight() {
    // Pre-create the directory with a permissive mode; serve must tighten it to 0700.
    let dir = unique_dir();
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

    let h = RunningHolder::start(
        SessionId::new(12),
        dir,
        "sh",
        sh_args("sleep 30"),
        Duration::from_millis(100),
    );
    assert_eq!(mode_bits(&h.dir), 0o700, "session dir must be 0700");
    assert_eq!(mode_bits(&h.sock()), 0o600, "holder.sock must be 0600");
    assert_eq!(mode_bits(&h.meta()), 0o600, "meta.json must be 0600");

    let (mut c, _) = h.connect_and_hello();
    assert_eq!(
        c.call(HolderRequestBody::Terminate),
        HolderResponseBody::Done
    );
    h.join().unwrap();

    // Fresh directory created by serve itself must also be 0700.
    let fresh = unique_dir().join("nested-session");
    let h2 = RunningHolder::start(
        SessionId::new(13),
        fresh,
        "sh",
        sh_args("sleep 30"),
        Duration::from_millis(100),
    );
    assert_eq!(
        mode_bits(&h2.dir),
        0o700,
        "created session dir must be 0700"
    );
    assert_eq!(mode_bits(&h2.sock()), 0o600, "holder.sock must be 0600");
    assert_eq!(mode_bits(&h2.meta()), 0o600, "meta.json must be 0600");
    let parent = h2.dir.parent().unwrap().to_owned();
    let (mut c2, _) = h2.connect_and_hello();
    assert_eq!(
        c2.call(HolderRequestBody::Terminate),
        HolderResponseBody::Done
    );
    h2.join().unwrap();
    let _ = fs::remove_dir_all(parent);
}

#[test]
fn writes_are_applied_in_order_and_duplicates_are_ignored() {
    let h = RunningHolder::start(
        SessionId::new(21),
        unique_dir(),
        "sh",
        sh_args(r#"stty -echo; while IFS= read -r line; do echo "OUT:$line"; done"#),
        Duration::from_millis(100),
    );
    let (mut c, _) = h.connect_and_hello();

    // input_seq 0 is rejected.
    match c.call(HolderRequestBody::Write {
        input_seq: 0,
        data: b"zero\n".to_vec(),
        grant_id: None,
    }) {
        HolderResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::InvalidRequest),
        other => panic!("expected InvalidRequest for seq 0, got {other:?}"),
    }

    assert_eq!(
        c.call(HolderRequestBody::Write {
            input_seq: 1,
            data: b"first\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    assert_eq!(
        c.call(HolderRequestBody::Write {
            input_seq: 2,
            data: b"second\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    // Retrying an already-applied seq must return Duplicate and NOT re-send to the child.
    assert_eq!(
        c.call(HolderRequestBody::Write {
            input_seq: 2,
            data: b"SHOULD_NOT_APPEAR\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Duplicate
    );
    assert_eq!(
        c.call(HolderRequestBody::Write {
            input_seq: 1,
            data: b"ALSO_IGNORED\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Duplicate
    );
    // Skipping ahead is accepted per protocol.
    assert_eq!(
        c.call(HolderRequestBody::Write {
            input_seq: 5,
            data: b"third\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );

    let (_, text) = wait_snapshot_contains(&mut c, "OUT:third");
    let i1 = text.find("OUT:first").expect("missing first");
    let i2 = text.find("OUT:second").expect("missing second");
    let i3 = text.find("OUT:third").expect("missing third");
    assert!(i1 < i2 && i2 < i3, "output out of order: {text:?}");
    assert!(
        !text.contains("SHOULD_NOT_APPEAR") && !text.contains("ALSO_IGNORED"),
        "duplicate write reached child: {text:?}"
    );

    match c.call(HolderRequestBody::Status) {
        HolderResponseBody::Status { status } => assert_eq!(status.last_input_seq, 5),
        other => panic!("expected Status, got {other:?}"),
    }

    assert_eq!(
        c.call(HolderRequestBody::Terminate),
        HolderResponseBody::Done
    );
    h.join().unwrap();
}

#[test]
fn resize_updates_pty_and_notifies_the_child() {
    let script = r#"trap 'stty size' WINCH; stty size; echo READY; while :; do sleep 0.05; done"#;
    let h = RunningHolder::start(
        SessionId::new(22),
        unique_dir(),
        "sh",
        sh_args(script),
        Duration::from_millis(100),
    );
    let (mut c, _) = h.connect_and_hello();
    let (_, initial) = wait_snapshot_contains(&mut c, "READY");
    assert!(initial.contains("24 80"), "{initial:?}");

    assert_eq!(
        c.call(HolderRequestBody::Resize {
            rows: 42,
            cols: 120,
        }),
        HolderResponseBody::Done
    );
    match c.call(HolderRequestBody::Status) {
        HolderResponseBody::Status { status } => {
            assert_eq!((status.rows, status.cols), (42, 120));
        }
        other => panic!("expected Status, got {other:?}"),
    }
    wait_snapshot_contains(&mut c, "42 120");

    assert_eq!(
        c.call(HolderRequestBody::Terminate),
        HolderResponseBody::Done
    );
    h.join().unwrap();
}

#[test]
fn snapshot_and_subscribe_replay_from_offset_and_handle_ring_overflow() {
    let h = RunningHolder::start(
        SessionId::new(23),
        unique_dir(),
        "sh",
        sh_args(r#"stty -echo; echo PART_ONE; while IFS= read -r line; do eval "$line"; done"#),
        Duration::from_millis(100),
    );
    let (mut ctrl, _) = h.connect_and_hello();
    let (snap_off, snap_text) = wait_snapshot_contains(&mut ctrl, "PART_ONE");
    assert_eq!(snap_off, 0);
    let mid_offset = snap_text.find("PART_ONE").unwrap() as u64;

    // Subscribe from mid_offset: must replay from PART_ONE and stream live output afterwards.
    let (mut sub, _) = h.connect_and_hello();
    let sub_id = sub.send(HolderRequestBody::Subscribe {
        from: Some(mid_offset),
    });
    let first = sub.recv();
    assert_eq!(first.id, sub_id);
    let mut streamed = Vec::new();
    let mut cursor = match first.body {
        HolderResponseBody::Snapshot { offset, data } => {
            assert_eq!(offset, mid_offset);
            streamed.extend_from_slice(&data);
            offset + data.len() as u64
        }
        other => panic!("expected Snapshot, got {other:?}"),
    };
    assert!(String::from_utf8_lossy(&streamed).starts_with("PART_ONE"));

    // Trigger live output and verify pushed Output frames use id 0 and contiguous offsets.
    assert_eq!(
        ctrl.call(HolderRequestBody::Write {
            input_seq: 1,
            data: b"echo LIVE_TWO\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !String::from_utf8_lossy(&streamed).contains("LIVE_TWO") {
        assert!(Instant::now() < deadline, "timed out waiting for LIVE_TWO");
        let msg = sub.recv();
        assert_eq!(msg.id, 0);
        match msg.body {
            HolderResponseBody::Output { offset, data } => {
                assert_eq!(offset, cursor, "output offsets must be contiguous");
                cursor += data.len() as u64;
                streamed.extend_from_slice(&data);
            }
            other => panic!("expected Output, got {other:?}"),
        }
    }

    // Flood more than RING_BYTES (64 KiB) of output to test ring drop + MAX_CHUNK_BYTES framing.
    // ~80 KiB: 1000 lines of 80 chars each, followed by a marker.
    assert_eq!(
        ctrl.call(HolderRequestBody::Write {
            input_seq: 2,
            data: b"awk 'BEGIN{for(i=0;i<1200;i++) printf \"%06d_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\\n\", i}'; echo FLOOD_END\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    let (_, _) = wait_snapshot_contains(&mut ctrl, "FLOOD_END");

    let total_offset = match ctrl.call(HolderRequestBody::Status) {
        HolderResponseBody::Status { status } => status.output_offset,
        other => panic!("expected Status, got {other:?}"),
    };
    assert!(
        total_offset > RING_BYTES as u64,
        "expected output > RING_BYTES, got {total_offset}"
    );

    // Snapshot must succeed (never FrameTooLarge) and return at most MAX_CHUNK_BYTES ending at total_offset.
    match ctrl.call(HolderRequestBody::Snapshot) {
        HolderResponseBody::Snapshot { offset, data } => {
            assert!(data.len() <= MAX_CHUNK_BYTES);
            assert_eq!(offset + data.len() as u64, total_offset);
            assert!(String::from_utf8_lossy(&data).contains("FLOOD_END"));
        }
        other => panic!("expected Snapshot, got {other:?}"),
    }

    // Subscribe from 0 after overflow: offset must be > 0 (older bytes dropped),
    // and replay chunks must cover the entire 64 KiB ring in <= MAX_CHUNK_BYTES frames.
    let (mut late, _) = h.connect_and_hello();
    let late_id = late.send(HolderRequestBody::Subscribe { from: Some(0) });
    let first = late.recv();
    assert_eq!(first.id, late_id);
    let (start_off, mut replay_end, mut replay_buf) = match first.body {
        HolderResponseBody::Snapshot { offset, data } => {
            assert!(offset > 0, "ring overflow must advance offset past 0");
            assert!(data.len() <= MAX_CHUNK_BYTES);
            let end = offset + data.len() as u64;
            (offset, end, data)
        }
        other => panic!("expected Snapshot, got {other:?}"),
    };
    while replay_end < total_offset {
        let msg = late.recv();
        assert_eq!(msg.id, 0);
        match msg.body {
            HolderResponseBody::Output { offset, data } => {
                assert!(data.len() <= MAX_CHUNK_BYTES);
                assert_eq!(offset, replay_end);
                replay_end += data.len() as u64;
                replay_buf.extend_from_slice(&data);
            }
            other => panic!("expected Output replay chunk, got {other:?}"),
        }
    }
    assert_eq!(replay_end - start_off, RING_BYTES as u64);
    assert!(String::from_utf8_lossy(&replay_buf).contains("FLOOD_END"));

    // Subscribe with from: None starts at current offset with an empty snapshot and streams only new output.
    let (mut latest, _) = h.connect_and_hello();
    let latest_id = latest.send(HolderRequestBody::Subscribe { from: None });
    let snap = latest.recv();
    assert_eq!(snap.id, latest_id);
    let mut latest_cursor = match snap.body {
        HolderResponseBody::Snapshot { offset, data } => {
            assert_eq!(offset, total_offset);
            assert!(data.is_empty(), "from: None must not replay old bytes");
            offset
        }
        other => panic!("expected empty Snapshot, got {other:?}"),
    };
    assert_eq!(
        ctrl.call(HolderRequestBody::Write {
            input_seq: 3,
            data: b"echo ONLY_NEW\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    let mut latest_buf = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !String::from_utf8_lossy(&latest_buf).contains("ONLY_NEW") {
        assert!(Instant::now() < deadline, "timed out waiting for ONLY_NEW");
        let msg = latest.recv();
        assert_eq!(msg.id, 0);
        match msg.body {
            HolderResponseBody::Output { offset, data } => {
                assert_eq!(offset, latest_cursor);
                latest_cursor += data.len() as u64;
                latest_buf.extend_from_slice(&data);
            }
            other => panic!("expected Output, got {other:?}"),
        }
    }

    assert_eq!(
        ctrl.call(HolderRequestBody::Terminate),
        HolderResponseBody::Done
    );
    h.join().unwrap();
}

#[test]
fn terminate_kills_interactive_shell_and_background_job_in_separate_pgrp() {
    let h = RunningHolder::start(
        SessionId::new(24),
        unique_dir(),
        "bash",
        vec![
            "--norc".to_string(),
            "--noprofile".to_string(),
            "-i".to_string(),
        ],
        Duration::from_secs(5),
    );
    let (mut c, shell_pid) = h.connect_and_hello();

    assert_eq!(
        c.call(HolderRequestBody::Write {
            input_seq: 1,
            data: b"sleep 1000 & printf 'BG_%s=%s_END\\n' PID $!\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    let (_, text) = wait_snapshot_contains(&mut c, "BG_PID=");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut text = text;
    let bg_pid: u32 = loop {
        if let Some(pid) = text.lines().find_map(|line| {
            let rest = line.split("BG_PID=").nth(1)?;
            let digits = rest.split("_END").next()?;
            digits.trim().parse().ok()
        }) {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "could not parse BG_PID from {text:?}"
        );
        thread::sleep(Duration::from_millis(20));
        if let HolderResponseBody::Snapshot { data, .. } = c.call(HolderRequestBody::Snapshot) {
            text = String::from_utf8_lossy(&data).into_owned();
        }
    };

    assert!(proc_alive(shell_pid), "shell {shell_pid} should be alive");
    assert!(proc_alive(bg_pid), "bg job {bg_pid} should be alive");
    let shell_stat = process(shell_pid).expect("shell");
    let bg_stat = process(bg_pid).expect("bg job");
    // Interactive bash puts the background job in its own process group within the shell's session.
    assert_ne!(
        bg_stat.group, shell_stat.group,
        "expected bg job in a separate pgrp (shell={shell_stat:?}, bg={bg_stat:?})"
    );
    assert_eq!(
        bg_stat.session, shell_pid,
        "expected bg job in shell session"
    );

    let sock = h.sock();
    let meta = h.meta();
    assert_eq!(
        c.call(HolderRequestBody::Terminate),
        HolderResponseBody::Done
    );
    h.join().unwrap();

    assert!(!proc_alive(shell_pid), "shell {shell_pid} must be dead");
    assert!(
        !proc_alive(bg_pid),
        "background job {bg_pid} must be killed by session terminate"
    );
    assert!(!sock.exists(), "holder.sock must be removed on exit");
    assert!(!meta.exists(), "meta.json must be removed on exit");
}

#[test]
fn child_exit_sends_exited_after_all_output_and_lingers_for_status() {
    let h = RunningHolder::start(
        SessionId::new(25),
        unique_dir(),
        "sh",
        sh_args(r#"read go; echo LINE_ONE; echo FINAL_LINE; exit 7"#),
        Duration::from_millis(600),
    );
    let (mut sub, _) = h.connect_and_hello();
    let sub_id = sub.send(HolderRequestBody::Subscribe { from: Some(0) });
    let first = sub.recv();
    assert_eq!(first.id, sub_id);
    let mut all = match first.body {
        HolderResponseBody::Snapshot { data, .. } => data,
        other => panic!("expected Snapshot, got {other:?}"),
    };

    let (mut ctrl, _) = h.connect_and_hello();
    assert_eq!(
        ctrl.call(HolderRequestBody::Write {
            input_seq: 1,
            data: b"go\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );

    let (exit, drain) = loop {
        let msg = sub.recv();
        assert_eq!(msg.id, 0);
        match msg.body {
            HolderResponseBody::Output { data, .. } => all.extend_from_slice(&data),
            HolderResponseBody::Exited { exit, drain } => break (exit, drain),
            other => panic!("expected Output or Exited, got {other:?}"),
        }
    };
    // The shell closed the terminal when it exited: the drain is complete.
    assert_eq!(drain.map(|d| d.outcome), Some(DrainOutcome::Complete));
    let text = String::from_utf8_lossy(&all);
    assert!(
        text.contains("LINE_ONE") && text.contains("FINAL_LINE"),
        "output must arrive before Exited; saw {text:?}"
    );
    assert_eq!(exit, ExitInfo::Code(7));

    // During linger, status reports the exit code, write fails with InvalidState,
    // and a late subscriber gets Snapshot then Exited.
    match ctrl.call(HolderRequestBody::Status) {
        HolderResponseBody::Status { status } => {
            assert_eq!(status.exit, Some(ExitInfo::Code(7)));
            assert_eq!(status.drain, drain);
        }
        other => panic!("expected Status, got {other:?}"),
    }
    match ctrl.call(HolderRequestBody::Write {
        input_seq: 2,
        data: b"too late\n".to_vec(),
        grant_id: None,
    }) {
        HolderResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::InvalidState),
        other => panic!("expected InvalidState on write after exit, got {other:?}"),
    }
    let (mut late, _) = h.connect_and_hello();
    let late_id = late.send(HolderRequestBody::Subscribe { from: Some(0) });
    let snap = late.recv();
    assert_eq!(snap.id, late_id);
    assert!(matches!(snap.body, HolderResponseBody::Snapshot { .. }));
    let exited = late.recv();
    assert_eq!(exited.id, 0);
    assert_eq!(
        exited.body,
        HolderResponseBody::Exited {
            exit: ExitInfo::Code(7),
            drain,
        }
    );

    let sock = h.sock();
    let meta = h.meta();
    h.join().unwrap();
    assert!(!sock.exists(), "holder.sock must be removed after linger");
    assert!(!meta.exists(), "meta.json must be removed after linger");
}

#[test]
fn child_killed_by_signal_reports_exact_signal_number() {
    let h = RunningHolder::start(
        SessionId::new(26),
        unique_dir(),
        "sh",
        sh_args(r#"echo BEFORE_SIG; kill -TERM $$"#),
        Duration::from_millis(300),
    );
    let (mut sub, _) = h.connect_and_hello();
    let sub_id = sub.send(HolderRequestBody::Subscribe { from: Some(0) });
    let first = sub.recv();
    assert_eq!(first.id, sub_id);
    let mut all = match first.body {
        HolderResponseBody::Snapshot { data, .. } => data,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let exit = loop {
        let msg = sub.recv();
        assert_eq!(msg.id, 0);
        match msg.body {
            HolderResponseBody::Output { data, .. } => all.extend_from_slice(&data),
            HolderResponseBody::Exited { exit, .. } => break exit,
            other => panic!("expected Output or Exited, got {other:?}"),
        }
    };
    assert!(String::from_utf8_lossy(&all).contains("BEFORE_SIG"));
    assert_eq!(exit, ExitInfo::Signal(15), "SIGTERM must be signal 15");
    h.join().unwrap();
}

#[test]
fn spawn_failure_returns_error_and_leaves_no_socket_or_meta() {
    let dir = unique_dir();
    let res = serve(Config {
        session: SessionId::new(27),
        dir: dir.clone(),
        program: "/definitely/not/a/program".to_string(),
        args: Vec::new(),
        cwd: None,
        size: SIZE,
        linger: Duration::from_millis(50),
        context: None,
        extra_env: Default::default(),
    });
    assert!(res.is_err());
    assert!(!dir.join("holder.sock").exists());
    assert!(!dir.join("meta.json").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn screen_preserves_vt_state_colors_and_alt_screen_across_reconnects() {
    let h = RunningHolder::start(
        SessionId::new(28),
        unique_dir(),
        "sh",
        sh_args(r#"stty -echo; while IFS= read -r line; do eval "$line"; done"#),
        Duration::from_millis(100),
    );
    let (mut c1, _) = h.connect_and_hello();

    // Flood more than RING_BYTES (64 KiB), then clear screen and draw a styled line.
    assert_eq!(
        c1.call(HolderRequestBody::Write {
            input_seq: 1,
            data: b"awk 'BEGIN{for(i=0;i<1200;i++) printf \"%06d_XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX\\n\", i}'; printf '\\033[2J\\033[H\\033[1;38;2;10;200;30mPERSIST_OK\\033[0m\\r\\nLINE_TWO'\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    wait_snapshot_contains(&mut c1, "LINE_TWO");
    drop(c1);

    // A brand-new client asks for Screen and gets the exact VT screen with RGB color & bold flag.
    let (mut c2, _) = h.connect_and_hello();
    let deadline = Instant::now() + Duration::from_secs(5);
    let screen = loop {
        match c2.call(HolderRequestBody::Screen) {
            HolderResponseBody::Screen { screen } => {
                let row0: String = screen.lines[0]
                    .runs
                    .iter()
                    .map(|r| r.text.as_str())
                    .collect();
                let row1: String = screen.lines[1]
                    .runs
                    .iter()
                    .map(|r| r.text.as_str())
                    .collect();
                if row0.contains("PERSIST_OK") && row1.contains("LINE_TWO") {
                    break screen;
                }
            }
            other => panic!("expected Screen, got {other:?}"),
        }
        assert!(
            Instant::now() < deadline,
            "screen did not reflect drawn text"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert!(screen.output_offset > RING_BYTES as u64);
    assert!(!screen.alt_screen);
    assert_eq!(screen.lines[0].runs[0].text, "PERSIST_OK");
    assert_eq!(
        screen.lines[0].runs[0].fg,
        ScreenColor::Rgb {
            r: 10,
            g: 200,
            b: 30
        }
    );
    assert_eq!(screen.lines[0].runs[0].flags, SCREEN_FLAG_BOLD);

    // Enter alternate screen, verify alt_screen=true, then leave and verify primary restored.
    assert_eq!(
        c2.call(HolderRequestBody::Write {
            input_seq: 2,
            data: b"printf '\\033[?1049h\\033[HALT_VIEW'\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let HolderResponseBody::Screen { screen } = c2.call(HolderRequestBody::Screen)
            && screen.alt_screen
            && screen.lines[0]
                .runs
                .iter()
                .any(|r| r.text.contains("ALT_VIEW"))
        {
            break;
        }
        assert!(Instant::now() < deadline, "alt_screen did not activate");
        thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(
        c2.call(HolderRequestBody::Write {
            input_seq: 3,
            data: b"printf '\\033[?1049l'\n".to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let HolderResponseBody::Screen { screen } = c2.call(HolderRequestBody::Screen)
            && !screen.alt_screen
            && screen.lines[0]
                .runs
                .iter()
                .any(|r| r.text.contains("PERSIST_OK"))
        {
            break;
        }
        assert!(Instant::now() < deadline, "primary screen was not restored");
        thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(
        c2.call(HolderRequestBody::Terminate),
        HolderResponseBody::Done
    );
    h.join().unwrap();
}

#[test]
fn holder_rejects_links_before_it_launches_the_child() {
    let root = unique_dir();
    let dir = root.join("session");
    fs::create_dir_all(&dir).unwrap();
    let sentinel = root.join("untouched");
    fs::write(&sentinel, b"keep").unwrap();
    for name in ["meta.json.tmp", "holder.sock", "holder.auth"] {
        let path = dir.join(name);
        std::os::unix::fs::symlink(&sentinel, &path).unwrap();
        let err = serve(Config {
            session: SessionId::new(1),
            dir: dir.clone(),
            program: "/bin/true".into(),
            args: vec![],
            cwd: None,
            size: SIZE,
            linger: Duration::ZERO,
            context: None,
            extra_env: Default::default(),
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
        assert_eq!(fs::read_link(&path).unwrap(), sentinel);
        fs::remove_file(path).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn screen_at_and_find_history_read_the_scrollback() {
    let h = RunningHolder::start(
        SessionId::new(29),
        unique_dir(),
        "sh",
        sh_args(r#"stty -echo; while IFS= read -r line; do eval "$line"; done"#),
        Duration::from_millis(100),
    );
    let (mut c, _) = h.connect_and_hello();
    assert_eq!(
        c.call(HolderRequestBody::Write {
            input_seq: 1,
            data: b"i=0; while [ $i -lt 300 ]; do echo row_$i; i=$((i+1)); done; echo HIST_DONE\n"
                .to_vec(),
            grant_id: None,
        }),
        HolderResponseBody::Done
    );
    wait_snapshot_contains(&mut c, "HIST_DONE");

    let deadline = Instant::now() + Duration::from_secs(5);
    let lines = loop {
        match c.call(HolderRequestBody::FindHistory {
            pattern: "row_7 ".into(),
            max: 10,
        }) {
            HolderResponseBody::HistoryMatches {
                lines,
                history_lines,
            } if !lines.is_empty() => {
                assert!(history_lines > 0);
                break lines;
            }
            HolderResponseBody::HistoryMatches { .. } => {}
            other => panic!("expected history_matches, got {other:?}"),
        }
        assert!(Instant::now() < deadline, "row_7 never reached the history");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(lines.len(), 1);
    assert!(lines[0] < 0, "row_7 is history, not screen");

    // Scrolling so that line sits at the top shows it there, without a cursor.
    let scroll = (-lines[0]) as u32;
    match c.call(HolderRequestBody::ScreenAt { scroll }) {
        HolderResponseBody::History {
            screen,
            scroll: got,
            ..
        } => {
            assert_eq!(got, scroll);
            assert!(!screen.cursor_visible);
            let top: String = screen.lines[0]
                .runs
                .iter()
                .map(|r| r.text.as_str())
                .collect();
            assert_eq!(top, "row_7");
        }
        other => panic!("expected history, got {other:?}"),
    }
    assert!(matches!(
        c.call(HolderRequestBody::FindHistory {
            pattern: "(".into(),
            max: 10,
        }),
        HolderResponseBody::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
}

/// Follow a subscription to its `exited`, keeping the last bytes of output.
fn follow_to_exit(sub: &mut Client) -> (Vec<u8>, ExitInfo, Option<DrainInfo>) {
    let mut tail = Vec::new();
    loop {
        let msg = sub.recv();
        match msg.body {
            HolderResponseBody::Snapshot { data, .. } | HolderResponseBody::Output { data, .. } => {
                tail.extend_from_slice(&data);
                let keep = tail.len().saturating_sub(4096);
                tail.drain(..keep);
            }
            HolderResponseBody::Exited { exit, drain } => return (tail, exit, drain),
            other => panic!("expected output or exited, got {other:?}"),
        }
    }
}

#[test]
fn a_megabyte_tail_arrives_before_a_complete_drain() {
    let h = RunningHolder::start(
        SessionId::new(30),
        unique_dir(),
        "sh",
        sh_args("read go; head -c 2000000 /dev/zero | tr '\\0' a; echo; echo TAIL_MARKER; exit 3"),
        Duration::from_millis(600),
    );
    let (mut sub, _) = h.connect_and_hello();
    sub.send(HolderRequestBody::Subscribe { from: Some(0) });
    let (mut ctrl, _) = h.connect_and_hello();
    ctrl.call(HolderRequestBody::Write {
        input_seq: 1,
        data: b"go\n".to_vec(),
        grant_id: None,
    });
    let (tail, exit, drain) = follow_to_exit(&mut sub);
    assert!(
        String::from_utf8_lossy(&tail).contains("TAIL_MARKER"),
        "the final marker arrives before exited"
    );
    assert_eq!(exit, ExitInfo::Code(3));
    assert_eq!(drain.map(|d| d.outcome), Some(DrainOutcome::Complete));
    match ctrl.call(HolderRequestBody::Status) {
        HolderResponseBody::Status { status } => {
            assert!(status.output_offset > 2_000_000);
            assert_eq!(status.drain, drain);
        }
        other => panic!("expected Status, got {other:?}"),
    }
    h.join().unwrap();
}

#[test]
fn a_descendant_holding_the_terminal_does_not_delay_the_exit() {
    let h = RunningHolder::start(
        SessionId::new(31),
        unique_dir(),
        "sh",
        // The background sleep shares the shell's process group, so the SIGHUP sent when the
        // session leader exits ends it and the terminal closes at once.
        sh_args("read go; sleep 30 & echo STARTED; exit 4"),
        Duration::from_millis(300),
    );
    let (mut sub, _) = h.connect_and_hello();
    sub.send(HolderRequestBody::Subscribe { from: Some(0) });
    let (mut ctrl, _) = h.connect_and_hello();
    ctrl.call(HolderRequestBody::Write {
        input_seq: 1,
        data: b"go\n".to_vec(),
        grant_id: None,
    });
    let started = Instant::now();
    let (tail, exit, drain) = follow_to_exit(&mut sub);
    assert!(String::from_utf8_lossy(&tail).contains("STARTED"));
    assert_eq!(exit, ExitInfo::Code(4));
    assert_eq!(drain.map(|d| d.outcome), Some(DrainOutcome::Complete));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a held terminal must not delay the exit past the drain deadline"
    );
    h.join().unwrap();
}

#[test]
fn drain_reports_the_terminal_state_while_a_descendant_remains_alive() {
    let h = RunningHolder::start(
        SessionId::new(32),
        unique_dir(),
        "python3",
        vec![
            "-c".into(),
            r#"import os, signal, time
input()
signal.signal(signal.SIGHUP, signal.SIG_IGN)
pid = os.fork()
if pid == 0:
    time.sleep(4)
    os._exit(0)
print(f"STARTED:{pid}", flush=True)
os._exit(4)
"#
            .into(),
        ],
        Duration::from_millis(300),
    );
    let (mut sub, _) = h.connect_and_hello();
    sub.send(HolderRequestBody::Subscribe { from: Some(0) });
    let (mut ctrl, _) = h.connect_and_hello();
    ctrl.call(HolderRequestBody::Write {
        input_seq: 1,
        data: b"go\n".to_vec(),
        grant_id: None,
    });
    let started = Instant::now();
    let (tail, exit, drain) = follow_to_exit(&mut sub);
    let output = String::from_utf8_lossy(&tail);
    let survivor: u32 = output
        .lines()
        .find_map(|s| s.trim().strip_prefix("STARTED:"))
        .expect("descendant PID in the final output")
        .parse()
        .unwrap();
    assert!(
        proc_alive(survivor),
        "descendant exited before the drain report"
    );
    assert_eq!(exit, ExitInfo::Code(4));
    // Darwin revokes the controlling terminal when its session leader exits.
    let expected = if cfg!(target_os = "macos") {
        DrainOutcome::Complete
    } else {
        DrainOutcome::HeldOpen
    };
    assert_eq!(drain.map(|d| d.outcome), Some(expected));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "exited must arrive at the drain deadline, not when the descendant ends"
    );
    h.join().unwrap();
}
