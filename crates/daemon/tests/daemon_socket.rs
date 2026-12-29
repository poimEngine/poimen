use poimen_daemon::{
    Config, OwnedSocket, current_uid, serve_until_with_governor, sessions_dir, socket_path,
};
use poimen_domain::session::SessionId;
use poimen_local::write_request;
use poimen_protocol::{
    AccessRoleInfo, ErrorCode, Request, RequestBody, Response, ResponseBody, StateInfo, read_frame,
};
use poimen_sdk::{
    AdmissionDecision, AdmissionRequest, CleanupReport, HostMemorySnapshot, ReclaimAction,
    ResourceGovernor, SessionResourceSnapshot,
};
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Minimal stand-in holder process written in Python so `poimen-daemon` tests stay independent
/// of `poimen-holder` (matching the workspace dependency boundary in `scripts/check-deps.py`).
const FAKE_HOLDER_PY: &str = r#"#!/usr/bin/env python3
import json, os, signal, socket, struct, subprocess, sys

args = sys.argv[1:]
session = None
session_dir = None
cmd = None
i = 0
while i < len(args):
    if args[i] == "--session":
        session = args[i + 1]; i += 2
    elif args[i] == "--dir":
        session_dir = args[i + 1]; i += 2
    elif args[i] == "--cwd":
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
delayed = None
while not stop:
    try:
        conn, _ = srv.accept()
    except socket.timeout:
        if proc.poll() is not None and not os.path.exists(os.path.join(session_dir, "delay-refresh")):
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
                # Hold one background refresh open while a framed agent exits.
                # The holder can still answer new connections until its frames drain.
                if os.path.exists(os.path.join(session_dir, "delay-refresh")) and delayed is None:
                    delayed = conn.dup()
                    proc.terminate()
                    proc.wait(timeout=5)
                    open(os.path.join(session_dir, "ended"), "w").close()
                    break
                if os.path.exists(os.path.join(session_dir, "slow")):
                    import time
                    open(os.path.join(session_dir, "entered"), "w").close()
                    time.sleep(1.5)
                    break
                rc = proc.poll()
                ex = None if rc is None else ({"signal": -rc} if rc < 0 else {"code": rc})
                if os.path.exists(os.path.join(session_dir, "cleanup.json")):
                    ex = {"signal": 9}  # Child exit alone must not release a partial scope.
                write_frame(conn, {"id": rid, "type": "status", "status": {
                    "child_pid": proc.pid, "rows": 24, "cols": 80, "rss_bytes": 1048576,
                    "output_offset": 0, "last_input_seq": 0, "exit": ex,
                }})
            elif t in ("grant_access", "revoke_access"):
                with open(os.path.join(session_dir, "access-events"), "a") as out:
                    print(t, req["grant_id"], file=out)
                if os.path.exists(os.path.join(session_dir, "drop-" + t)):
                    break
                wrong = os.path.exists(os.path.join(session_dir, "wrong-" + t))
                write_frame(conn, {"id": rid + int(wrong), "type": "done"})
            elif t == "terminate":
                marker = os.path.join(session_dir, "partial")
                receipt = os.path.join(session_dir, "cleanup.json")
                partial = os.path.exists(marker)
                if partial or os.path.exists(receipt):
                    result = dict(meta, capability={"mode":"cgroup_v2_delegated"},
                        revision=1 if partial else 2, exit={"signal":9},
                        reaped_pids=[12345] if partial else [proc.pid],
                        surviving_pids=[proc.pid] if partial else [],
                        reclaimed_bytes=4096 if partial else None, note=None)
                    with open(receipt + ".tmp", "w") as file:
                        json.dump(result, file)
                    os.chmod(receipt + ".tmp", 0o600)
                    os.replace(receipt + ".tmp", receipt)
                    if partial:
                        # Even a contradictory Done cannot override known survivors.
                        write_frame(conn, {"id":rid, "type":"done"})
                        continue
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
        "pd-{}-{}",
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

fn mode_bits(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

struct RunningDaemon {
    runtime_dir: PathBuf,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<io::Result<()>>>,
}

impl RunningDaemon {
    fn start(runtime_dir: PathBuf, holder_program: PathBuf) -> Self {
        Self::with_policy(
            runtime_dir,
            holder_program,
            Box::<poimen_sdk::CommunityGovernor>::default(),
        )
    }

    fn with_policy(
        runtime_dir: PathBuf,
        holder_program: PathBuf,
        policy: Box<dyn ResourceGovernor>,
    ) -> Self {
        let shutdown = Arc::new(AtomicBool::new(false));
        let cfg = Config {
            runtime_dir: runtime_dir.clone(),
            holder_program,
            holder_args: Vec::new(),
            owner_uid: current_uid().unwrap(),
        };
        let s = shutdown.clone();
        let handle = thread::spawn(move || serve_until_with_governor(cfg, s, policy));
        let sock = socket_path(&runtime_dir);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            assert!(
                Instant::now() < deadline,
                "daemon did not bind socket in time"
            );
            thread::sleep(Duration::from_millis(10));
        }
        Self {
            runtime_dir,
            shutdown,
            handle: Some(handle),
        }
    }

    fn connect(&self) -> Client {
        let stream = UnixStream::connect(socket_path(&self.runtime_dir)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Client { stream, next_id: 1 }
    }

    fn stop(mut self) -> io::Result<()> {
        self.shutdown.store(true, Ordering::SeqCst);
        self.handle.take().unwrap().join().unwrap()
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct Client {
    stream: UnixStream,
    next_id: u64,
}

impl Client {
    fn call(&mut self, body: RequestBody) -> ResponseBody {
        let id = self.next_id;
        self.next_id += 1;
        write_request(&mut self.stream, &Request { id, body }).unwrap();
        let res: Response = read_frame(&mut self.stream).unwrap();
        assert_eq!(res.id, id);
        res.body
    }

    fn hello(&mut self) {
        assert_eq!(
            self.call(RequestBody::Hello { versions: vec![1] }),
            ResponseBody::HelloOk { version: 1 }
        );
    }
}

#[test]
fn socket_permissions_live_incumbent_and_clean_shutdown() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("poimen");
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).unwrap();
    let holder = write_fake_holder(&root);

    let uid = current_uid().unwrap();
    assert_ne!(uid, 0, "tests must run under an unprivileged account");

    let daemon = RunningDaemon::start(runtime.clone(), holder.clone());
    let sock = socket_path(&runtime);
    assert_eq!(mode_bits(&runtime), 0o700);
    assert_eq!(mode_bits(&sessions_dir(&runtime)), 0o700);
    assert_eq!(mode_bits(&sock), 0o600);

    // A second daemon cannot take the live socket.
    let err = OwnedSocket::bind(&runtime, uid).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::AddrInUse);

    // Incumbent still serves requests normally.
    let mut c = daemon.connect();
    c.hello();
    assert_eq!(
        c.call(RequestBody::List),
        ResponseBody::Sessions {
            sessions: Vec::new()
        }
    );
    drop(c);

    // Clean shutdown removes the owned socket.
    daemon.stop().unwrap();
    assert!(!sock.exists(), "clean shutdown must remove daemon.sock");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn startup_excludes_competitors_and_never_listens_on_a_stale_key() {
    let runtime = unique_dir();
    fs::create_dir(&runtime).unwrap();
    let uid = current_uid().unwrap();
    let socket = socket_path(&runtime);
    let auth = socket.with_extension("auth");
    let gate = poimen_local::private_lock_file(&runtime.join("daemon.bind")).unwrap();
    gate.try_lock().unwrap();
    let err = OwnedSocket::bind(&runtime, uid).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    assert!(!socket.exists() && !auth.exists());
    gate.unlock().unwrap();

    // Force publication to fail before the new listener can accept a client.
    fs::create_dir(&auth).unwrap();
    assert!(OwnedSocket::bind(&runtime, uid).is_err());
    assert!(!socket.exists());
    fs::remove_dir(&auth).unwrap();
    let first = OwnedSocket::bind(&runtime, uid).unwrap();
    let old = fs::read(&auth).unwrap();
    assert!(OwnedSocket::bind(&runtime, uid).is_err());
    assert!(fs::read(&auth).unwrap() == old);
    drop(first);
    let second = OwnedSocket::bind(&runtime, uid).unwrap();
    assert!(fs::read(&auth).unwrap() != old);
    drop(second);
    fs::remove_dir_all(&runtime).unwrap();
}

#[test]
fn failed_bind_cleans_the_key_and_shutdown_preserves_a_replacement() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let long = root.join("r".repeat(120));
    let uid = current_uid().unwrap();
    assert!(OwnedSocket::bind(&long, uid).is_err());
    assert!(!long.join("daemon.auth").exists());
    assert!(!socket_path(&long).exists());

    let owned = OwnedSocket::bind(&root, uid).unwrap();
    let auth = root.join("daemon.auth");
    fs::remove_file(&auth).unwrap();
    fs::write(&auth, b"replacement").unwrap();
    drop(owned);
    assert_eq!(fs::read(&auth).unwrap(), b"replacement");
    assert!(!socket_path(&root).exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn stale_socket_is_recovered_but_unrelated_files_are_never_replaced() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("poimen");
    fs::create_dir(&runtime).unwrap();
    let sock = socket_path(&runtime);
    let uid = current_uid().unwrap();

    // 1. Stale Unix socket (bound then dropped without unlinking) IS recovered.
    let stale_listener = UnixListener::bind(&sock).unwrap();
    drop(stale_listener);
    assert!(sock.exists());
    let owned = OwnedSocket::bind(&runtime, uid).expect("stale socket must be recovered");
    assert_eq!(mode_bits(&sock), 0o600);
    drop(owned);
    assert!(!sock.exists());

    // 2. Unrelated regular file at daemon.sock must NOT be replaced.
    fs::write(&sock, b"precious").unwrap();
    let err = OwnedSocket::bind(&runtime, uid).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&sock).unwrap(), b"precious");
    fs::remove_file(&sock).unwrap();

    // 3. Symlink at daemon.sock must NOT be replaced.
    let target = root.join("target");
    fs::write(&target, b"keep").unwrap();
    symlink(&target, &sock).unwrap();
    let err = OwnedSocket::bind(&runtime, uid).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    fs::remove_file(&sock).unwrap();

    // 4. Shutdown cleans up ONLY its own socket inode.
    let owned = OwnedSocket::bind(&runtime, uid).unwrap();
    fs::remove_file(&sock).unwrap();
    fs::write(&sock, b"replacement").unwrap();
    drop(owned);
    assert_eq!(
        fs::read(&sock).unwrap(),
        b"replacement",
        "shutdown must not remove a replaced path"
    );

    // 5. Foreign owner uid is rejected.
    let err = OwnedSocket::bind(&runtime, uid + 1).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn raw_daemon_client_cannot_manage_access_without_a_credential() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let daemon = RunningDaemon::start(root.join("run"), write_fake_holder(&root));
    let mut c = daemon.connect();
    poimen_protocol::write_frame(
        &mut c.stream,
        &Request {
            id: 1,
            body: RequestBody::Hello { versions: vec![1] },
        },
    )
    .unwrap();
    let reply: Response = read_frame(&mut c.stream).unwrap();
    assert!(matches!(
        reply.body,
        ResponseBody::Error {
            code: ErrorCode::PermissionDenied,
            ..
        }
    ));
    for body in [
        RequestBody::GrantAccess {
            session: SessionId::new(1),
            actor: "client".into(),
            role: AccessRoleInfo::Writer,
        },
        RequestBody::RevokeAccess {
            session: SessionId::new(1),
            grant_id: "g1".into(),
        },
    ] {
        assert!(matches!(
            c.call(body),
            ResponseBody::Error {
                code: ErrorCode::HandshakeRequired,
                ..
            }
        ));
    }
    drop(c);
    daemon.stop().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn daemon_serves_local_protocol_v1_with_separate_holder_process() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("poimen");
    let holder = write_fake_holder(&root);
    let daemon = RunningDaemon::start(runtime.clone(), holder);

    let mut c1 = daemon.connect();
    // Handshake required and version checked.
    match c1.call(RequestBody::List) {
        ResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::HandshakeRequired),
        other => panic!("expected HandshakeRequired, got {other:?}"),
    }
    match c1.call(RequestBody::Hello { versions: vec![99] }) {
        ResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::UnsupportedVersion),
        other => panic!("expected UnsupportedVersion, got {other:?}"),
    }
    c1.hello();

    // Unknown session fails cleanly.
    match c1.call(RequestBody::Inspect {
        session: SessionId::new(77),
    }) {
        ResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::UnknownSession),
        other => panic!("expected UnknownSession, got {other:?}"),
    }

    // Create starts a separate holder process.
    let info = match c1.call(RequestBody::Create {
        program: "sh".to_string(),
        args: vec!["-c".to_string(), "sleep 30".to_string()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info,
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(info.id, SessionId::new(1));
    assert_eq!(info.state, StateInfo::Running);
    assert_eq!(info.attached_clients, 0);
    let topo = info.topology.as_ref().expect("topology must be populated");
    assert_eq!(topo.workspace.to_string(), "w1");
    assert_eq!(topo.tab.to_string(), "w1:t1");
    assert_eq!(topo.pane.to_string(), "w1:p1");

    // Attach / duplicate attach / detach / auto-detach on disconnect.
    let attached = match c1.call(RequestBody::Attach { session: info.id }) {
        ResponseBody::Attached { info } => info,
        other => panic!("expected Attached, got {other:?}"),
    };
    assert_eq!(attached.attached_clients, 1);
    match c1.call(RequestBody::Attach { session: info.id }) {
        ResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::InvalidState),
        other => panic!("expected InvalidState on duplicate attach, got {other:?}"),
    }

    let mut c2 = daemon.connect();
    c2.hello();
    match c2.call(RequestBody::Attach { session: info.id }) {
        ResponseBody::Attached { info } => assert_eq!(info.attached_clients, 2),
        other => panic!("expected Attached for second client, got {other:?}"),
    }
    // Dropping c2 auto-detaches without stopping the session.
    drop(c2);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match c1.call(RequestBody::Inspect { session: info.id }) {
            ResponseBody::Info { info } if info.attached_clients == 1 => {
                assert_eq!(info.state, StateInfo::Running);
                break;
            }
            _ if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            other => panic!("c2 did not auto-detach: {other:?}"),
        }
    }

    assert_eq!(
        c1.call(RequestBody::Detach { session: info.id }),
        ResponseBody::Detached
    );
    match c1.call(RequestBody::Inspect { session: info.id }) {
        ResponseBody::Info { info } => {
            assert_eq!(info.attached_clients, 0);
            assert_eq!(info.state, StateInfo::Running);
        }
        other => panic!("expected Info, got {other:?}"),
    }

    // Grant observer and writer access, list grants, and revoke cleanly.
    let grant = match c1.call(RequestBody::GrantAccess {
        session: info.id,
        actor: "agent:w1:p2".to_string(),
        role: AccessRoleInfo::Writer,
    }) {
        ResponseBody::AccessGranted { grant } => grant,
        other => panic!("expected AccessGranted, got {other:?}"),
    };
    assert_eq!(grant.grant_id, "g1");
    assert_eq!(grant.role, AccessRoleInfo::Writer);
    assert!(!grant.revoked);

    match c1.call(RequestBody::ListAccess { session: info.id }) {
        ResponseBody::AccessList { grants } => assert_eq!(grants.len(), 1),
        other => panic!("expected AccessList, got {other:?}"),
    }
    assert_eq!(
        c1.call(RequestBody::RevokeAccess {
            session: info.id,
            grant_id: grant.grant_id.clone(),
        }),
        ResponseBody::AccessRevoked {
            grant_id: grant.grant_id.clone(),
        }
    );
    match c1.call(RequestBody::ListAccess { session: info.id }) {
        ResponseBody::AccessList { grants } => assert!(grants[0].revoked),
        other => panic!("expected AccessList, got {other:?}"),
    }

    // Stop terminates the holder and transitions to Terminated.
    match c1.call(RequestBody::Stop { session: info.id }) {
        ResponseBody::Stopping { info } => assert_eq!(info.state, StateInfo::Stopping),
        other => panic!("expected Stopping, got {other:?}"),
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match c1.call(RequestBody::Inspect { session: info.id }) {
            ResponseBody::Info { info } if matches!(info.state, StateInfo::Terminated { .. }) => {
                break;
            }
            _ if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            other => panic!("session did not reach Terminated: {other:?}"),
        }
    }

    drop(c1);
    daemon.stop().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn grants_and_revocations_survive_daemon_restarts_with_live_holder() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("poimen");
    let holder = write_fake_holder(&root);
    let start = || {
        let d = RunningDaemon::start(runtime.clone(), holder.clone());
        let mut client = d.connect();
        client.hello();
        (d, client)
    };
    let (d, mut c) = start();
    let session = match c.call(RequestBody::Create {
        program: "sleep".into(),
        args: vec!["30".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info.id,
        other => panic!("expected live session, got {other:?}"),
    };
    let grant = |client: &mut Client| match client.call(RequestBody::GrantAccess {
        session,
        actor: "alice".into(),
        role: AccessRoleInfo::Writer,
    }) {
        ResponseBody::AccessGranted { grant } => grant,
        other => panic!("expected grant, got {other:?}"),
    };
    let mut original = grant(&mut c);
    drop(c);
    d.stop().unwrap();

    let (d, mut c) = start();
    assert_eq!(
        c.call(RequestBody::ListAccess { session }),
        ResponseBody::AccessList {
            grants: vec![original.clone()]
        }
    );
    let id = original.grant_id.clone();
    assert_eq!(
        c.call(RequestBody::RevokeAccess {
            session,
            grant_id: id.clone()
        }),
        ResponseBody::AccessRevoked { grant_id: id }
    );
    original.revoked = true;
    drop(c);
    d.stop().unwrap();

    let (d, mut c) = start();
    let fresh = grant(&mut c);
    assert_ne!(fresh.grant_id, original.grant_id);
    assert_eq!(
        c.call(RequestBody::ListAccess { session }),
        ResponseBody::AccessList {
            grants: vec![original, fresh]
        }
    );
    c.call(RequestBody::Stop { session });
    drop(c);
    d.stop().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn interrupted_grant_and_revocation_are_withdrawn_before_clients_reconnect() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("poimen");
    let holder = write_fake_holder(&root);
    let daemon = RunningDaemon::start(runtime.clone(), holder.clone());
    let mut c = daemon.connect();
    c.hello();
    let session = match c.call(RequestBody::Create {
        program: "sleep".into(),
        args: vec!["30".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info.id,
        other => panic!("expected live session, got {other:?}"),
    };
    drop(c);
    daemon.stop().unwrap();
    // Model a crash after the intention is committed, before the holder's acknowledgement.
    let db = rusqlite::Connection::open(poimen_daemon::state_db_path(&runtime)).unwrap();
    for state in ["pending", "revoking"] {
        db.execute(
            "INSERT INTO access_grants(session_id,actor,writer,state) VALUES(?1,'alice',1,?2)",
            [session.to_string(), state.into()],
        )
        .unwrap();
    }
    drop(db);
    let daemon = RunningDaemon::start(runtime, holder);
    let mut c = daemon.connect();
    c.hello();
    assert!(
        matches!(c.call(RequestBody::ListAccess{session}),ResponseBody::AccessList{grants}
        if grants.len()==2 && grants.iter().all(|g| g.revoked))
    );
    c.call(RequestBody::Stop { session });
    drop(c);
    daemon.stop().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn labels_validate_stay_unique_per_level_and_survive_restart() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("poimen");
    fs::create_dir(&runtime).unwrap();
    let holder = write_fake_holder(&root);
    let set = |c: &mut Client, target: &str, label: Option<&str>| {
        c.call(RequestBody::SetLabel {
            target: target.into(),
            label: label.map(str::to_string),
        })
    };
    let is_invalid = |r: &ResponseBody| matches!(r, ResponseBody::Error { code, .. } if *code == ErrorCode::InvalidRequest);

    let daemon = RunningDaemon::start(runtime.clone(), holder.clone());
    let mut c = daemon.connect();
    c.hello();
    assert!(matches!(
        c.call(RequestBody::CreateWorkspace),
        ResponseBody::WorkspaceCreated { .. }
    ));
    assert!(matches!(
        c.call(RequestBody::CreateWorkspace),
        ResponseBody::WorkspaceCreated { .. }
    ));
    let ResponseBody::TabCreated { tab } = c.call(RequestBody::CreateTab {
        workspace: "w1".parse().unwrap(),
    }) else {
        panic!("tab not created")
    };

    assert_eq!(
        set(&mut c, "w1", Some(" api ")),
        ResponseBody::LabelSet {
            target: "w1".into(),
            label: Some("api".into())
        }
    );
    assert!(is_invalid(&set(&mut c, "w2", Some("api"))), "duplicate");
    assert!(is_invalid(&set(&mut c, "w1", Some(&"x".repeat(33)))));
    assert!(is_invalid(&set(&mut c, "w1", Some("a\nb"))));
    assert!(is_invalid(&set(&mut c, "w99", Some("ghost"))), "unknown id");
    assert!(is_invalid(&set(&mut c, "bogus", Some("x"))));
    // Same name is fine at another level, and a tab can be named.
    assert!(matches!(
        set(&mut c, &tab.to_string(), Some("api")),
        ResponseBody::LabelSet { .. }
    ));
    // Renaming to the same value is not a collision; an empty name clears it.
    assert!(matches!(
        set(&mut c, "w1", Some("api")),
        ResponseBody::LabelSet { .. }
    ));
    assert!(matches!(
        set(&mut c, "w2", Some("  ")),
        ResponseBody::LabelSet { label: None, .. }
    ));
    drop(c);
    daemon.stop().unwrap();

    let daemon = RunningDaemon::start(runtime, holder);
    let mut c = daemon.connect();
    c.hello();
    let ResponseBody::Labels { labels } = c.call(RequestBody::ListLabels) else {
        panic!("expected labels")
    };
    assert_eq!(labels.get("w1").map(String::as_str), Some("api"));
    assert_eq!(
        labels.get(&tab.to_string()).map(String::as_str),
        Some("api")
    );
    assert!(!labels.contains_key("w2"));
    drop(c);
    daemon.stop().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn runtime_rejects_links_before_credentials_and_reconciliation() {
    let root = unique_dir();
    let runtime = root.join("runtime");
    let session = runtime.join("sessions/s1");
    fs::create_dir_all(&session).unwrap();
    let target = root.join("keep");
    fs::write(&target, b"unchanged").unwrap();
    for relative in [
        "unrelated",
        "daemon.auth",
        "sessions/s2",
        "sessions/s1/meta.json",
        "sessions/s1/holder.auth",
        "sessions/s1/holder.sock",
    ] {
        let path = runtime.join(relative);
        symlink(&target, &path).unwrap();
        assert!(
            OwnedSocket::bind(&runtime, current_uid().unwrap()).is_err(),
            "{relative}"
        );
        assert!(!socket_path(&runtime).exists());
        assert_eq!(fs::read_link(&path).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"unchanged");
        fs::remove_file(&path).unwrap();
    }
    let alias = root.join("alias");
    symlink(&runtime, &alias).unwrap();
    assert!(OwnedSocket::bind(&alias, current_uid().unwrap()).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ended_child_does_not_wait_for_a_stalled_list_refresh() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("runtime");
    let daemon = RunningDaemon::start(runtime.clone(), write_fake_holder(&root));
    let mut c = daemon.connect();
    c.hello();
    let create = || RequestBody::Create {
        program: "sleep".into(),
        args: vec!["10".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    };
    let ResponseBody::Created { info } = c.call(create()) else {
        panic!("expected first session")
    };
    let path = poimen_daemon::session_dir(&runtime, info.id);
    fs::write(path.join("delay-refresh"), "").unwrap();
    c.call(RequestBody::List);
    let deadline = Instant::now() + Duration::from_secs(3);
    while !path.join("ended").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    // While recovery of an explicit stop is uncertain, even a verified exit
    // cannot release the reservation. A malformed receipt fails closed.
    let receipt = path.join("cleanup.json");
    fs::write(&receipt, b"{").unwrap();
    let blocked = c.call(create());
    fs::remove_file(receipt).unwrap();
    let next = c.call(create());
    // Release the deliberately stalled connection even on a regression.
    fs::remove_file(path.join("delay-refresh")).unwrap();
    if let ResponseBody::Created { info } = &next {
        c.call(RequestBody::Stop { session: info.id });
    }
    drop(c);
    daemon.stop().unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(
        matches!(
            blocked,
            ResponseBody::Error {
                code: ErrorCode::ResourceCapacity,
                ..
            }
        ),
        "{blocked:?}"
    );
    assert!(matches!(next, ResponseBody::Created { .. }), "{next:?}");
}

#[test]
fn silent_holder_neither_blocks_list_nor_ends_the_live_session() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("runtime");
    let daemon = RunningDaemon::start(runtime.clone(), write_fake_holder(&root));
    let mut c = daemon.connect();
    c.hello();
    let mut create = || {
        let ResponseBody::Created { info } = c.call(RequestBody::Create {
            program: "sleep".into(),
            args: vec!["30".into()],
            cwd: None,
            workspace: None,
            tab: None,
            request_id: None,
            extra_env: Default::default(),
        }) else {
            panic!("expected a live session")
        };
        info.id
    };
    let slow = create();
    let fast = create();
    let path = poimen_daemon::session_dir(&runtime, slow);
    fs::write(path.join("slow"), b"").unwrap();
    let mut other = daemon.connect();
    other.hello();
    let waiting = thread::spawn(move || other.call(RequestBody::Inspect { session: slow }));
    let deadline = Instant::now() + Duration::from_secs(3);
    while !path.join("entered").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let started = Instant::now();
    let ResponseBody::Sessions { sessions } = c.call(RequestBody::List) else {
        panic!()
    };
    assert_eq!(sessions.len(), 2);
    assert!(
        matches!(c.call(RequestBody::Inspect{session:fast}),ResponseBody::Info{info} if info.state==StateInfo::Running)
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    fs::remove_file(path.join("slow")).unwrap();
    assert!(
        matches!(waiting.join().unwrap(),ResponseBody::Info{info} if info.state==StateInfo::Running)
    );
    assert!(
        matches!(c.call(RequestBody::Inspect{session:slow}),ResponseBody::Info{info} if info.state==StateInfo::Running)
    );
    for session in [slow, fast] {
        assert!(matches!(
            c.call(RequestBody::Stop { session }),
            ResponseBody::Stopping { .. }
        ));
    }
    drop(c);
    daemon.stop().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[derive(Default, Clone)]
struct Reports(
    Arc<Mutex<Vec<CleanupReport>>>,
    Option<std::sync::mpsc::SyncSender<()>>,
    Arc<Mutex<Vec<&'static str>>>,
);

impl poimen_sdk::AdmissionQueue for Reports {
    fn select_waiting(
        &self,
        queue: &[poimen_sdk::CapacityRequest],
        _: &HostMemorySnapshot,
        _: &[SessionResourceSnapshot],
        _: u64,
        _: u64,
    ) -> Option<u64> {
        let _ = self.1.as_ref().unwrap().try_send(());
        // Defer a lone caller despite admit() allowing it. When both are
        // waiting, give the second caller the only launch.
        if queue.len() == 2 {
            self.2.lock().unwrap().push("select second");
            queue.iter().map(|w| w.ticket).max()
        } else {
            None
        }
    }
}

impl ResourceGovernor for Reports {
    fn admission_queue(&self) -> Option<&dyn poimen_sdk::AdmissionQueue> {
        self.1.as_ref()?;
        Some(self)
    }

    fn name(&self) -> &'static str {
        "recording"
    }

    fn admit(
        &self,
        _: &AdmissionRequest,
        _: &HostMemorySnapshot,
        _: &[SessionResourceSnapshot],
    ) -> AdmissionDecision {
        self.2.lock().unwrap().push("admit");
        AdmissionDecision::Allow
    }

    fn plan_reclaim(
        &self,
        _: &HostMemorySnapshot,
        _: &[SessionResourceSnapshot],
    ) -> Vec<ReclaimAction> {
        vec![]
    }

    fn record_cleanup(&self, report: &CleanupReport) {
        self.0.lock().unwrap().push(report.clone());
    }
}

#[test]
fn a_policy_can_admit_the_second_client_while_the_first_times_out() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let (observed, waiting) = std::sync::mpsc::sync_channel(1);
    let events = Arc::new(Mutex::new(Vec::new()));
    let daemon = RunningDaemon::with_policy(
        root.join("run"),
        write_fake_holder(&root),
        Box::new(Reports(Default::default(), Some(observed), events.clone())),
    );
    let mut first = daemon.connect();
    let mut second = daemon.connect();
    first.hello();
    second.hello();
    let create = |id: &str| RequestBody::Create {
        program: "sleep".into(),
        args: vec!["3".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: Some(id.into()),
        extra_env: Default::default(),
    };
    let pending = thread::spawn(move || first.call(create("first")));
    waiting.recv_timeout(Duration::from_secs(3)).unwrap();
    let admitted = second.call(create("second"));
    let deferred = pending.join().unwrap();
    let ResponseBody::Created { info } = admitted else {
        panic!("second caller was not admitted")
    };
    second.call(RequestBody::Stop { session: info.id });
    daemon.stop().unwrap();
    fs::remove_dir_all(root).unwrap();
    // The head hands off. Only the second caller may call admit after
    // sampling again and confirming the selection.
    let events = events.lock().unwrap();
    let transfer = events.iter().position(|&e| e == "select second").unwrap();
    assert_eq!(
        &events[transfer..transfer + 3],
        ["select second", "select second", "admit"]
    );
    assert!(
        matches!(deferred, ResponseBody::Error { code: ErrorCode::ResourceCapacity, message }
        if message.contains("demand_bytes=") && message.contains("age_ms="))
    );
}

#[test]
fn incomplete_stop_survives_daemon_restart_and_reports_each_observation_once() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("run");
    let holder = write_fake_holder(&root);
    let reports = Reports::default();
    let start = || {
        let d =
            RunningDaemon::with_policy(runtime.clone(), holder.clone(), Box::new(reports.clone()));
        let mut c = d.connect();
        c.hello();
        (d, c)
    };
    let (d, mut c) = start();
    let session = match c.call(RequestBody::Create {
        program: "sleep".into(),
        args: vec!["30".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info.id,
        other => panic!("unexpected create: {other:?}"),
    };
    let state = || {
        rusqlite::Connection::open(poimen_daemon::state_db_path(&runtime))
            .unwrap()
            .query_row(
                "SELECT state FROM session_attempts WHERE session_id=1",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    let marker = sessions_dir(&runtime)
        .join(session.to_string())
        .join("partial");
    fs::write(&marker, "").unwrap();
    let partial = |c: &mut Client| {
        assert!(matches!(c.call(RequestBody::Stop { session }),
            ResponseBody::Error { message, .. } if message.contains("cleanup incomplete")));
        assert!(matches!(c.call(RequestBody::Inspect { session }),
            ResponseBody::Info { info } if info.state == StateInfo::Stopping));
        assert_eq!(state(), "running");
        assert_eq!(reports.0.lock().unwrap().len(), 1);
    };
    partial(&mut c);
    partial(&mut c);
    drop(c);
    d.stop().unwrap();
    let (d, mut c) = start();
    partial(&mut c);
    fs::remove_file(marker).unwrap();
    assert!(matches!(
        c.call(RequestBody::Stop { session }),
        ResponseBody::Stopping { .. }
    ));
    let deadline = Instant::now() + Duration::from_secs(3);
    while state() != "released" {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    let log = reports.0.lock().unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(
        log[0].capability,
        poimen_sdk::CleanupCapability::CgroupV2Delegated
    );
    assert_eq!(log[0].reaped_pids, [12345]);
    assert_eq!(log[0].reclaimed_bytes, 4096);
    assert_eq!(log[0].surviving_pids, log[1].reaped_pids);
    assert!(log[1].surviving_pids.is_empty());
    assert_eq!(log[1].reclaimed_bytes, 0);
    assert!(log[1].note.as_deref().unwrap().contains("unavailable"));
    drop(log);
    drop(c);
    d.stop().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn lost_grant_and_withdrawal_are_reconciled_without_restarting() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("run");
    let daemon = RunningDaemon::start(runtime.clone(), write_fake_holder(&root));
    let mut c = daemon.connect();
    c.hello();
    let create = |c: &mut Client| match c.call(RequestBody::Create {
        program: "sleep".into(),
        args: vec!["30".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info.id,
        other => panic!("unexpected create: {other:?}"),
    };
    let session = create(&mut c);
    let other = create(&mut c);
    let dir = sessions_dir(&runtime).join(session.to_string());
    let db = rusqlite::Connection::open(poimen_daemon::state_db_path(&runtime)).unwrap();
    let state = |id: u64| {
        db.query_row("SELECT state FROM access_grants WHERE id=?1", [id], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
    };
    let grant = |client: &mut Client| {
        client.call(RequestBody::GrantAccess {
            session,
            actor: "alice".into(),
            role: AccessRoleInfo::Writer,
        })
    };
    let revoke = |client: &mut Client, id: &str| {
        client.call(RequestBody::RevokeAccess {
            session,
            grant_id: id.into(),
        })
    };
    let wait = |id| {
        let until = Instant::now() + Duration::from_secs(5);
        while state(id) != "revoked" {
            assert!(Instant::now() < until, "grant {id} stuck in {}", state(id));
            thread::sleep(Duration::from_millis(20));
        }
    };
    fs::write(dir.join("drop-grant_access"), "").unwrap();
    fs::write(dir.join("drop-revoke_access"), "").unwrap();
    assert!(matches!(grant(&mut c), ResponseBody::Error { .. }));
    assert_ne!(state(1), "revoked");
    fs::remove_file(dir.join("drop-grant_access")).unwrap();
    fs::remove_file(dir.join("drop-revoke_access")).unwrap();
    wait(1);
    let events = fs::read_to_string(dir.join("access-events")).unwrap();
    assert_eq!(events.matches("grant_access g1").count(), 1);
    assert!(events.matches("revoke_access g1").count() >= 2);

    // Explicit cancellation is allowed before activation, but never by a
    // different session. Model an intention still waiting for its reply.
    db.execute(
        "INSERT INTO access_grants(session_id,actor,writer,state) VALUES(?1,'alice',1,'pending')",
        [session.to_string()],
    )
    .unwrap();
    assert!(matches!(
        c.call(RequestBody::RevokeAccess {
            session: other,
            grant_id: "g2".into()
        }),
        ResponseBody::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    assert_eq!(state(2), "pending");
    assert!(matches!(
        revoke(&mut c, "g2"),
        ResponseBody::AccessRevoked { .. }
    ));
    assert_eq!(state(2), "revoked");

    fs::write(dir.join("wrong-grant_access"), "").unwrap();
    assert!(matches!(grant(&mut c), ResponseBody::Error { .. }));
    assert_eq!(state(3), "revoked");
    fs::remove_file(dir.join("wrong-grant_access")).unwrap();
    assert!(matches!(grant(&mut c), ResponseBody::AccessGranted { .. }));
    fs::write(dir.join("wrong-revoke_access"), "").unwrap();
    assert!(matches!(revoke(&mut c, "g4"), ResponseBody::Error { .. }));
    assert_eq!(state(4), "revoking");
    assert!(matches!(grant(&mut c), ResponseBody::AccessGranted { .. }));
    db.execute(
        "INSERT INTO access_grants(session_id,actor,writer,state) VALUES(?1,'bob',0,'pending')",
        [other.to_string()],
    )
    .unwrap();
    fs::remove_file(dir.join("wrong-revoke_access")).unwrap();
    wait(4);
    assert_eq!(state(5), "active");
    assert_eq!(state(6), "pending");
    assert!(matches!(
        c.call(RequestBody::RevokeAccess {
            session: other,
            grant_id: "g6".into()
        }),
        ResponseBody::AccessRevoked { .. }
    ));
    assert!(matches!(
        revoke(&mut c, "g5"),
        ResponseBody::AccessRevoked { .. }
    ));
    assert!(matches!(
        c.call(RequestBody::Stop { session }),
        ResponseBody::Stopping { .. }
    ));
    assert!(matches!(
        c.call(RequestBody::Stop { session: other }),
        ResponseBody::Stopping { .. }
    ));
    drop(c);
    daemon.stop().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// What one client looked at, every client sees as seen (#71). Only a client may say so.
#[test]
fn a_session_seen_in_one_client_is_seen_in_every_client() {
    let root = unique_dir();
    fs::create_dir(&root).unwrap();
    let runtime = root.join("poimen");
    let daemon = RunningDaemon::start(runtime.clone(), write_fake_holder(&root));
    let (mut one, mut two) = (daemon.connect(), daemon.connect());
    one.hello();
    two.hello();
    let info = match one.call(RequestBody::Create {
        program: "sleep".into(),
        args: vec!["30".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info,
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(info.seen_at_ms, None);
    let seen = |c: &mut Client| match c.call(RequestBody::List) {
        ResponseBody::Sessions { sessions } => sessions[0].seen_at_ms,
        other => panic!("{other:?}"),
    };
    assert_eq!(seen(&mut two), None);
    let first = match one.call(RequestBody::MarkSeen { session: info.id }) {
        ResponseBody::Seen { at_ms } => at_ms,
        other => panic!("{other:?}"),
    };
    assert_eq!(seen(&mut two), Some(first));
    // A later look is always later, even within the same millisecond.
    let again = match two.call(RequestBody::MarkSeen { session: info.id }) {
        ResponseBody::Seen { at_ms } => at_ms,
        other => panic!("{other:?}"),
    };
    assert!(again > first);
    assert_eq!(seen(&mut one), Some(again));
    match one.call(RequestBody::MarkSeen {
        session: SessionId::new(99),
    }) {
        ResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::UnknownSession),
        other => panic!("{other:?}"),
    }
    drop(daemon);
    let _ = fs::remove_dir_all(root);
}
