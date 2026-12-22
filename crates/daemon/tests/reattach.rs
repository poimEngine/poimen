use poimen_daemon::{
    Config, current_uid, probe_holder, read_meta, reconcile, serve, session_dir, sessions_dir,
    socket_path,
};
use poimen_domain::session::SessionId;
use poimen_local::write_request;
use poimen_protocol::{Request, RequestBody, Response, ResponseBody, StateInfo, read_frame};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const FAKE_HOLDER_PY: &str = r#"#!/usr/bin/env python3
import json, os, socket, struct, subprocess, sys

args = sys.argv[1:]
session = None
session_dir = None
machine = None
workspace = None
tab = None
pane = None
cmd = None
i = 0
while i < len(args):
    if args[i] == "--session":
        session = args[i + 1]; i += 2
    elif args[i] == "--dir":
        session_dir = args[i + 1]; i += 2
    elif args[i] == "--machine":
        machine = args[i + 1]; i += 2
    elif args[i] == "--workspace":
        workspace = args[i + 1]; i += 2
    elif args[i] == "--tab":
        tab = args[i + 1]; i += 2
    elif args[i] == "--pane":
        pane = args[i + 1]; i += 2
    elif args[i] in ("--cwd", "--socket"):
        i += 2
    elif args[i] == "--":
        cmd = args[i + 1:]; break
    else:
        i += 1

os.makedirs(session_dir, mode=0o700, exist_ok=True)
os.chmod(session_dir, 0o700)
sock_path = os.path.join(session_dir, "holder.sock")
if os.path.exists(sock_path):
    os.unlink(sock_path)

srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
auth = os.path.join(session_dir, "holder.auth")
with open(auth, "wb") as file:
    file.write(os.urandom(32))
os.chmod(auth, 0o600)
srv.bind(sock_path)
os.chmod(sock_path, 0o600)
srv.listen(8)
srv.settimeout(0.05)

proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
meta = {"session": session, "holder_pid": os.getpid(), "child_pid": proc.pid}
if machine and workspace and tab and pane:
    meta.update({"machine": machine, "workspace": workspace, "tab": tab, "pane": pane})
tmp = os.path.join(session_dir, "meta.json.tmp")
with open(tmp, "w") as f:
    json.dump(meta, f)
os.chmod(tmp, 0o600)
os.replace(tmp, os.path.join(session_dir, "meta.json"))

def read_frame(c):
    head = b""
    while len(head) < 4:
        chunk = c.recv(4 - len(head))
        if not chunk:
            return None
        head += chunk
    n = struct.unpack(">I", head)[0]
    buf = b""
    while len(buf) < n:
        chunk = c.recv(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return json.loads(buf.decode("utf-8"))

def write_frame(c, obj):
    payload = json.dumps(obj).encode("utf-8")
    c.sendall(struct.pack(">I", len(payload)) + payload)

stop = False
while not stop:
    try:
        conn, _ = srv.accept()
    except socket.timeout:
        if proc.poll() is not None:
            break
        continue
    with conn:
        while True:
            req = read_frame(conn)
            if req is None:
                break
            rid = req["id"]
            t = req["type"]
            if t == "hello":
                if req["session"] != session:
                    write_frame(conn, {"id": rid, "type": "error", "code": "unknown_session", "message": "wrong session"})
                else:
                    write_frame(conn, {"id": rid, "type": "hello_ok", "version": 1, "child_pid": proc.pid})
            elif t == "status":
                rc = proc.poll()
                ex = None if rc is None else ({"signal": -rc} if rc < 0 else {"code": rc})
                write_frame(conn, {"id": rid, "type": "status", "status": {
                    "child_pid": proc.pid, "rows": 24, "cols": 80, "rss_bytes": 1048576,
                    "output_offset": 0, "last_input_seq": 0, "exit": ex,
                }})
            elif t == "terminate":
                try:
                    proc.kill()
                    proc.wait(timeout=2)
                except Exception:
                    pass
                write_frame(conn, {"id": rid, "type": "done"})
                stop = True
                break
            else:
                write_frame(conn, {"id": rid, "type": "done"})

srv.close()
for p in (sock_path, os.path.join(session_dir, "meta.json")):
    try:
        os.unlink(p)
    except OSError:
        pass
"#;

fn unique_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "pr-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ))
}

fn write_fake_holder(base: &Path) -> PathBuf {
    let script = base.join("fake-holder.py");
    fs::write(&script, FAKE_HOLDER_PY).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

fn proc_alive(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    rest.split_whitespace().next() != Some("Z")
}

struct Client {
    stream: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(runtime_dir: &Path) -> Self {
        let stream = UnixStream::connect(socket_path(runtime_dir)).expect("connect daemon.sock");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut c = Self { stream, next_id: 1 };
        assert_eq!(
            c.call(RequestBody::Hello { versions: vec![1] }),
            ResponseBody::HelloOk { version: 1 }
        );
        c
    }

    fn call(&mut self, body: RequestBody) -> ResponseBody {
        let id = self.next_id;
        self.next_id += 1;
        write_request(&mut self.stream, &Request { id, body }).unwrap();
        let res: Response = read_frame(&mut self.stream).unwrap();
        assert_eq!(res.id, id);
        res.body
    }
}

/// Subprocess entrypoint invoked by `reattach_survives_daemon_sigkill_and_cleans_stale_records`
/// so the test can send a real `SIGKILL` to a separate daemon process.
#[test]
fn daemon_subprocess_helper() {
    let Ok(runtime) = std::env::var("POIMEN_TEST_DAEMON_RUNTIME") else {
        return;
    };
    let holder = std::env::var("POIMEN_TEST_DAEMON_HOLDER").expect("holder path env");
    let cfg = Config {
        runtime_dir: PathBuf::from(runtime),
        holder_program: PathBuf::from(holder),
        holder_args: Vec::new(),
        owner_uid: current_uid().unwrap(),
    };
    serve(cfg).expect("daemon serve");
}

fn spawn_daemon_process(runtime: &Path, holder: &Path) -> Child {
    let exe = std::env::current_exe().unwrap();
    let child = Command::new(exe)
        .args(["--exact", "daemon_subprocess_helper", "--nocapture"])
        .env("POIMEN_TEST_DAEMON_RUNTIME", runtime)
        .env("POIMEN_TEST_DAEMON_HOLDER", holder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon subprocess");

    let sock = socket_path(runtime);
    let deadline = Instant::now() + Duration::from_secs(5);
    while UnixStream::connect(&sock).is_err() {
        assert!(
            Instant::now() < deadline,
            "daemon subprocess did not accept connections at {}",
            sock.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
    child
}

#[test]
fn reattach_survives_daemon_sigkill_and_cleans_stale_records() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("poimen");
    let holder = write_fake_holder(&root);

    // 1. Start daemon #1 as a separate OS process and create a real shell session.
    let mut daemon1 = spawn_daemon_process(&runtime, &holder);
    let mut c1 = Client::connect(&runtime);
    let created = match c1.call(RequestBody::Create {
        program: "sh".to_string(),
        args: vec!["-c".to_string(), "sleep 300".to_string()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info,
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(created.id, SessionId::new(1));
    assert_eq!(created.state, StateInfo::Running);
    drop(c1);

    let s1_dir = session_dir(&runtime, created.id);
    let meta_before = read_meta(&s1_dir).expect("read meta.json");
    assert!(proc_alive(meta_before.holder_pid), "holder must be alive");
    assert!(proc_alive(meta_before.child_pid), "shell must be alive");

    // 2. Kill daemon #1 abruptly with SIGKILL.
    daemon1.kill().expect("SIGKILL daemon #1");
    let _ = daemon1.wait();

    // Holder and shell must both survive SIGKILL of the daemon.
    assert!(
        proc_alive(meta_before.holder_pid),
        "holder must survive daemon SIGKILL"
    );
    assert!(
        proc_alive(meta_before.child_pid),
        "shell must survive daemon SIGKILL"
    );

    // 3. Plant unverifiable/stale records alongside live session s1:
    // s2: missing meta.json
    let s2_dir = session_dir(&runtime, SessionId::new(2));
    fs::create_dir(&s2_dir).unwrap();

    // s3: valid meta.json pointing to a dead socket
    let s3_dir = session_dir(&runtime, SessionId::new(3));
    fs::create_dir(&s3_dir).unwrap();
    let dead_sock = UnixListener::bind(s3_dir.join("holder.sock")).unwrap();
    drop(dead_sock);
    fs::write(
        s3_dir.join("meta.json"),
        r#"{"session":"s3","holder_pid":999999,"child_pid":999998}"#,
    )
    .unwrap();

    // s4: live holder whose meta.json has a mismatched child_pid
    let s4_dir = session_dir(&runtime, SessionId::new(4));
    let mut rogue = Command::new(&holder)
        .args([
            "--session",
            "s4",
            "--dir",
            &s4_dir.display().to_string(),
            "--",
            "sh",
            "-c",
            "sleep 300",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(s4_dir.join("meta.json").exists() && s4_dir.join("holder.sock").exists()) {
        assert!(Instant::now() < deadline, "rogue holder did not start");
        thread::sleep(Duration::from_millis(20));
    }
    let rogue_meta = read_meta(&s4_dir).unwrap();
    // Corrupt child_pid in meta.json so hello_ok disagrees with meta.json.
    fs::write(
        s4_dir.join("meta.json"),
        serde_json::json!({
            "session": "s4",
            "holder_pid": rogue_meta.holder_pid,
            "child_pid": rogue_meta.child_pid + 1,
        })
        .to_string(),
    )
    .unwrap();

    // 4. Start daemon #2 on the same runtime directory: it must recover daemon.sock,
    // adopt s1, and remove stale s2 and s3, and preserve the live but unverifiable s4.
    let mut daemon2 = spawn_daemon_process(&runtime, &holder);
    let mut c2 = Client::connect(&runtime);

    let sessions = match c2.call(RequestBody::List) {
        ResponseBody::Sessions { sessions } => sessions,
        other => panic!("expected Sessions, got {other:?}"),
    };
    assert_eq!(
        sessions.len(),
        1,
        "only live s1 must be adopted: {sessions:?}"
    );
    assert_eq!(sessions[0].id, SessionId::new(1));
    assert_eq!(sessions[0].state, StateInfo::Running);
    assert!(!s2_dir.exists(), "stale s2 must be removed");
    assert!(!s3_dir.exists(), "stale s3 must be removed");
    assert!(
        s4_dir.join("holder.sock").exists(),
        "preserve a live holder even on mismatch"
    );

    // Verify s1 still points to the exact same holder and shell PID.
    let (meta_after, status_after) = probe_holder(&s1_dir, SessionId::new(1)).unwrap();
    assert_eq!(meta_after.holder_pid, meta_before.holder_pid);
    assert_eq!(meta_after.child_pid, meta_before.child_pid);
    assert_eq!(status_after.child_pid, meta_before.child_pid);

    // Repeated attach/detach reuses s1 without spawning another shell.
    for _ in 0..3 {
        match c2.call(RequestBody::Attach {
            session: SessionId::new(1),
        }) {
            ResponseBody::Attached { info } => assert_eq!(info.attached_clients, 1),
            other => panic!("expected Attached, got {other:?}"),
        }
        assert_eq!(
            c2.call(RequestBody::Detach {
                session: SessionId::new(1),
            }),
            ResponseBody::Detached
        );
    }
    assert_eq!(read_meta(&s1_dir).unwrap().child_pid, meta_before.child_pid);

    // Creating a new session allocates an ID strictly above reconciled/stale IDs (s5)
    // and a never-reused pane ID (w1:p2).
    let s_new = match c2.call(RequestBody::Create {
        program: "sh".to_string(),
        args: vec!["-c".to_string(), "sleep 300".to_string()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info,
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(s_new.id, SessionId::new(5));
    assert_eq!(
        s_new.topology.as_ref().unwrap().pane.to_string(),
        "w1:p2",
        "pane id must never be reused after daemon restart"
    );

    // Clean up all sessions and helper processes.
    let _ = c2.call(RequestBody::Stop {
        session: SessionId::new(1),
    });
    let _ = c2.call(RequestBody::Stop { session: s_new.id });
    drop(c2);
    let _ = daemon2.kill();
    let _ = daemon2.wait();
    let _ = rogue.kill();
    let _ = rogue.wait();
    let _ = Command::new("kill")
        .args(["-KILL", &rogue_meta.child_pid.to_string()])
        .status();

    // Wait briefly for s1 shell to die after Stop.
    let deadline = Instant::now() + Duration::from_secs(3);
    while proc_alive(meta_before.child_pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !proc_alive(meta_before.child_pid),
        "s1 shell must exit after Stop"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn reconcile_ignores_non_session_dirs_and_empty_sessions_root() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("poimen");
    fs::create_dir_all(sessions_dir(&runtime)).unwrap();
    let unrelated = sessions_dir(&runtime).join("not-a-session");
    fs::create_dir(&unrelated).unwrap();

    let report = reconcile(&runtime, current_uid().unwrap()).unwrap();
    assert!(report.adopted.is_empty());
    assert!(report.removed_stale.is_empty());
    assert!(
        unrelated.exists(),
        "unrelated directories must not be deleted by reconciliation"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn live_holder_missing_credentials_is_preserved_during_reconciliation() {
    let root = unique_dir();
    let dir = session_dir(&root, SessionId::new(1));
    fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("holder.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::write(
        dir.join("meta.json"),
        r#"{"session":"s1","holder_pid":12,"child_pid":34}"#,
    )
    .unwrap();
    let error = reconcile(&root, current_uid().unwrap()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(socket.exists() && dir.join("meta.json").exists());
    drop(listener);
    fs::remove_dir_all(root).unwrap();
}
