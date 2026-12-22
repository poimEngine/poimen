use poimen_daemon::{
    Config, RequestOutcome, Store, current_uid, serve_until, socket_path, state_db_path,
};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{PaneId, WorkspaceId};
use poimen_local::write_request;
use poimen_protocol::{
    ErrorCode, MessageKindInfo, Request, RequestBody, Response, ResponseBody, WaitStatusInfo,
    read_frame,
};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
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
        "pbus-{}-{}",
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

struct RunningDaemon {
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<std::io::Result<()>>>,
}

impl RunningDaemon {
    fn start(runtime_dir: PathBuf, holder_program: PathBuf) -> Self {
        let shutdown = Arc::new(AtomicBool::new(false));
        let cfg = Config {
            runtime_dir: runtime_dir.clone(),
            holder_program,
            holder_args: Vec::new(),
            owner_uid: current_uid().unwrap(),
        };
        let s = shutdown.clone();
        let handle = thread::spawn(move || serve_until(cfg, s));
        let sock = socket_path(&runtime_dir);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            if handle.is_finished() {
                panic!("daemon exited during startup: {:?}", handle.join());
            }
            assert!(Instant::now() < deadline, "daemon did not bind socket");
            thread::sleep(Duration::from_millis(10));
        }
        Self {
            shutdown,
            handle: Some(handle),
        }
    }

    fn stop(mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            h.join().unwrap().unwrap();
        }
    }
}

struct Client {
    stream: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(runtime_dir: &Path) -> Self {
        let stream = UnixStream::connect(socket_path(runtime_dir)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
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

#[test]
fn idempotent_create_recovery_reconciles_live_or_surfaces_ambiguous_without_duplicating() {
    let root = unique_dir();
    let runtime = root.join("run");
    fs::create_dir_all(&root).unwrap();
    let holder = write_fake_holder(&root);

    // 1. Start daemon #1 and send Create with an explicit request_id.
    let d1 = RunningDaemon::start(runtime.clone(), holder.clone());
    let mut c1 = Client::connect(&runtime);

    let first = match c1.call(RequestBody::Create {
        program: "sh".into(),
        args: vec!["-c".into(), "sleep 60".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: Some("req-create-01".into()),
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info,
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(first.id, SessionId::new(1));

    // Retrying with the same request_id returns the EXACT same session without launching a second shell.
    let retry = match c1.call(RequestBody::Create {
        program: "sh".into(),
        args: vec!["-c".into(), "sleep 60".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: Some("req-create-01".into()),
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info,
        other => panic!("expected idempotent Created, got {other:?}"),
    };
    assert_eq!(retry.id, first.id);
    drop(c1);
    d1.stop();

    // Verify state.db has tight 0600 permissions.
    let db_mode = fs::metadata(state_db_path(&runtime))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(db_mode, 0o600);

    // 2. Plant two interrupted `in_flight` requests in state.db before daemon #2 restarts:
    // - `req-interrupted-live` pointing to surviving live s1 -> must recover to Completed
    // - `req-interrupted-lost` pointing to vanished s99 -> must become Ambiguous
    let store = Store::open(&runtime).unwrap();
    store
        .begin_request("req-interrupted-live", SessionId::new(1))
        .unwrap();
    store
        .begin_request("req-interrupted-lost", SessionId::new(99))
        .unwrap();
    drop(store);

    // 3. Restart daemon #2: reconciles s1 and both in-flight requests.
    let d2 = RunningDaemon::start(runtime.clone(), holder);
    let mut c2 = Client::connect(&runtime);

    // Retrying `req-interrupted-live` returns adopted s1 without launching a duplicate shell.
    match c2.call(RequestBody::Create {
        program: "sh".into(),
        args: vec!["-c".into(), "sleep 60".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: Some("req-interrupted-live".into()),
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => assert_eq!(info.id, SessionId::new(1)),
        other => panic!("expected recovered s1, got {other:?}"),
    }

    // Retrying `req-interrupted-lost` returns AmbiguousRecovery instead of spawning a duplicate shell.
    match c2.call(RequestBody::Create {
        program: "sh".into(),
        args: vec!["-c".into(), "sleep 60".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: Some("req-interrupted-lost".into()),
        extra_env: Default::default(),
    }) {
        ResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::AmbiguousRecovery),
        other => panic!("expected AmbiguousRecovery, got {other:?}"),
    }

    // Confirm only 1 session exists (zero duplicates spawned).
    match c2.call(RequestBody::List) {
        ResponseBody::Sessions { sessions } => assert_eq!(sessions.len(), 1),
        other => panic!("expected Sessions, got {other:?}"),
    }

    let _ = c2.call(RequestBody::Stop {
        session: SessionId::new(1),
    });
    drop(c2);
    d2.stop();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn durable_agent_bus_messages_and_waits_survive_daemon_restart_and_enforce_scope() {
    let root = unique_dir();
    let runtime = root.join("run");
    fs::create_dir_all(&root).unwrap();
    let holder = write_fake_holder(&root);

    let w1: WorkspaceId = "w1".parse().unwrap();
    let p1: PaneId = "w1:p1".parse().unwrap();
    let p2: PaneId = "w1:p2".parse().unwrap();
    let foreign: PaneId = "w2:p9".parse().unwrap();

    // 1. Daemon #1: p1 sends a direct Brief to p2, broadcasts a System note, and registers a durable wait on p2.
    let d1 = RunningDaemon::start(runtime.clone(), holder.clone());
    let mut c1 = Client::connect(&runtime);

    let brief = match c1.call(RequestBody::SendMessage {
        workspace: w1,
        from: p1,
        to: Some(p2),
        kind: MessageKindInfo::Brief,
        payload: "implement storage tests".into(),
    }) {
        ResponseBody::MessageSent { message } => message,
        other => panic!("expected MessageSent, got {other:?}"),
    };
    assert_eq!(brief.id, "m1");

    let broadcast = match c1.call(RequestBody::SendMessage {
        workspace: w1,
        from: p1,
        to: None,
        kind: MessageKindInfo::System,
        payload: "freeze main branch".into(),
    }) {
        ResponseBody::MessageSent { message } => message,
        other => panic!("expected broadcast MessageSent, got {other:?}"),
    };
    assert_eq!(broadcast.id, "m2");

    // Cross-workspace message must be denied.
    match c1.call(RequestBody::SendMessage {
        workspace: w1,
        from: p1,
        to: Some(foreign),
        kind: MessageKindInfo::Brief,
        payload: "escape".into(),
    }) {
        ResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::PermissionDenied),
        other => panic!("cross-workspace send must fail, got {other:?}"),
    }

    let wait = match c1.call(RequestBody::RegisterWait {
        workspace: w1,
        waiter: p1,
        awaited: vec![p2.to_string()],
        reason: "waiting for storage tests deliverable".into(),
    }) {
        ResponseBody::WaitRegistered { wait } => wait,
        other => panic!("expected WaitRegistered, got {other:?}"),
    };
    assert_eq!(wait.id, "wait1");
    assert_eq!(wait.status, WaitStatusInfo::Pending);

    drop(c1);
    d1.stop();

    // 2. Restart daemon #2 on the same runtime dir: messages and waits must still be intact.
    let d2 = RunningDaemon::start(runtime.clone(), holder);
    let mut c2 = Client::connect(&runtime);

    let inbox = match c2.call(RequestBody::ReadMessages {
        workspace: w1,
        pane: p2,
        unread_only: true,
        limit: None,
    }) {
        ResponseBody::Messages { messages } => messages,
        other => panic!("expected Messages, got {other:?}"),
    };
    assert_eq!(inbox.len(), 2);
    assert_eq!(inbox[0].id, "m1");
    assert_eq!(inbox[0].payload, "implement storage tests");
    assert_eq!(inbox[1].id, "m2");
    assert_eq!(inbox[1].to, None);

    // Foreign pane cannot ack p2's message.
    match c2.call(RequestBody::AckMessage {
        message_id: "m1".into(),
        pane: foreign,
    }) {
        ResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::PermissionDenied),
        other => panic!("foreign ack must fail, got {other:?}"),
    }

    // p2 acks both messages; unread inbox becomes empty while full history stays readable.
    assert_eq!(
        c2.call(RequestBody::AckMessage {
            message_id: "m1".into(),
            pane: p2,
        }),
        ResponseBody::MessageAcked {
            message_id: "m1".into()
        }
    );
    assert_eq!(
        c2.call(RequestBody::AckMessage {
            message_id: "m2".into(),
            pane: p2,
        }),
        ResponseBody::MessageAcked {
            message_id: "m2".into()
        }
    );
    match c2.call(RequestBody::ReadMessages {
        workspace: w1,
        pane: p2,
        unread_only: true,
        limit: None,
    }) {
        ResponseBody::Messages { messages } => assert!(messages.is_empty()),
        other => panic!("expected empty unread inbox, got {other:?}"),
    }

    // p2 resolves the durable wait so p1 can wake with a verified summary.
    let resolved = match c2.call(RequestBody::ResolveWait {
        wait_id: "wait1".into(),
        summary: "all storage tests green".into(),
    }) {
        ResponseBody::WaitUpdated { wait } => wait,
        other => panic!("expected WaitUpdated, got {other:?}"),
    };
    assert_eq!(resolved.status, WaitStatusInfo::Resolved);
    assert_eq!(resolved.outcome.as_deref(), Some("all storage tests green"));

    match c2.call(RequestBody::ListWaits {
        workspace: w1,
        waiter: Some(p1),
    }) {
        ResponseBody::Waits { waits } => {
            assert_eq!(waits.len(), 1);
            assert_eq!(waits[0].status, WaitStatusInfo::Resolved);
        }
        other => panic!("expected Waits, got {other:?}"),
    }

    drop(c2);
    d2.stop();

    // Direct Store reconciliation sanity check.
    let store = Store::open(&runtime).unwrap();
    store
        .begin_request("direct-check", SessionId::new(7))
        .unwrap();
    let rep = store
        .reconcile_in_flight(&BTreeSet::from([SessionId::new(7)]))
        .unwrap();
    assert_eq!(rep.recovered_completed, vec!["direct-check"]);
    assert_eq!(
        store.lookup_request("direct-check").unwrap(),
        Some(RequestOutcome::Completed {
            session: SessionId::new(7)
        })
    );
    drop(store);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn completed_retry_and_fresh_create_finish_on_separate_connections() {
    let root = unique_dir();
    let runtime = root.join("run");
    fs::create_dir_all(&root).unwrap();
    let d = RunningDaemon::start(runtime.clone(), write_fake_holder(&root));
    let mut first = Client::connect(&runtime);
    let mut other = Client::connect(&runtime);
    let create = |client: &mut Client, rid: &str| match client.call(RequestBody::Create {
        program: "sleep".into(),
        args: vec!["30".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: Some(rid.into()),
        extra_env: Default::default(),
    }) {
        ResponseBody::Created { info } => info.id,
        body => panic!("expected Created, got {body:?}"),
    };
    let original = create(&mut first, "first");
    // Client::connect sets a five-second I/O deadline on each stream.
    let start = std::sync::Barrier::new(2);
    let fresh = thread::scope(|scope| {
        let retry = scope.spawn(|| {
            start.wait();
            create(&mut first, "first")
        });
        start.wait();
        let id = create(&mut other, "second");
        assert_eq!(retry.join().unwrap(), original);
        id
    });
    assert_ne!(original, fresh);
    assert!(matches!(first.call(RequestBody::List),
        ResponseBody::Sessions { sessions } if sessions.len() == 2));
    for session in [original, fresh] {
        first.call(RequestBody::Stop { session });
    }
    drop((first, other));
    d.stop();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn concurrent_create_receipts_survive_replay_and_reject_changed_arguments() {
    let root = unique_dir();
    let runtime = root.join("run");
    fs::create_dir_all(&root).unwrap();
    let holder = write_fake_holder(&root);
    let daemon = RunningDaemon::start(runtime.clone(), holder.clone());
    let request = |arg: &str, value: &str| RequestBody::Create {
        program: "sleep".into(),
        args: vec![arg.into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: Some("same-create".into()),
        extra_env: std::collections::BTreeMap::from([("TEST".into(), value.into())]),
    };
    let start = std::sync::Barrier::new(2);
    let create = || {
        let mut client = Client::connect(&runtime);
        start.wait();
        match client.call(request("30", "sentinel-env")) {
            ResponseBody::Created { info } => info,
            reply => panic!("concurrent retry failed: {reply:?}"),
        }
    };
    let (a, b) = thread::scope(|s| {
        let first = s.spawn(create);
        (create(), first.join().unwrap())
    });
    assert_eq!(a, b);
    daemon.stop();
    {
        let mut store = Store::open(&runtime).unwrap();
        assert!(
            store
                .set_label("w1", "workspaces", Some("Proyecto"))
                .unwrap()
        );
        store.rebuild_projection().unwrap();
        assert_eq!(store.list_labels().unwrap()["w1"], "Proyecto");
    }
    let daemon = RunningDaemon::start(runtime.clone(), holder);
    let mut client = Client::connect(&runtime);
    for changed in [
        request("31", "sentinel-env"),
        request("30", "secret-change"),
    ] {
        assert!(
            matches!(client.call(changed),ResponseBody::Error{code:ErrorCode::IdempotencyConflict,message}
            if !message.contains("secret-change") && !message.contains("sentinel-env"))
        );
    }
    assert!(
        matches!(client.call(request("30","sentinel-env")),ResponseBody::Created{info} if info.id==a.id)
    );
    assert!(
        matches!(client.call(RequestBody::List),ResponseBody::Sessions{sessions} if sessions.len()==1)
    );
    client.call(RequestBody::Stop { session: a.id });
    drop(client);
    daemon.stop();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn escaped_payloads_page_by_wire_bytes_and_keep_the_original_read_limit() {
    use poimen_domain::bus::MAX_MESSAGE_PAYLOAD_BYTES;
    use poimen_sdk::PoimenClient;
    let root = unique_dir();
    let runtime = root.join("run");
    fs::create_dir_all(&root).unwrap();
    let daemon = RunningDaemon::start(runtime.clone(), write_fake_holder(&root));
    let mut client = Client::connect(&runtime);
    let mut sdk = PoimenClient::connect(&socket_path(&runtime)).unwrap();
    let workspace = "w1".parse().unwrap();
    let from = "w1:p1".parse().unwrap();
    let pane = "w1:p2".parse().unwrap();
    let escaped = "\0".repeat(MAX_MESSAGE_PAYLOAD_BYTES);
    for _ in 0..5 {
        let sent = sdk
            .send_message(
                workspace,
                from,
                Some(pane),
                MessageKindInfo::Brief,
                &escaped,
            )
            .unwrap();
        assert_eq!(sent.payload, escaped);
    }
    assert!(matches!(
        client.call(RequestBody::SendMessage {
            workspace,
            from,
            to: Some(pane),
            kind: MessageKindInfo::Brief,
            payload: "x".repeat(8193),
        }),
        ResponseBody::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    let cursor = match client.call(RequestBody::ReadMessages {
        workspace,
        pane,
        unread_only: false,
        limit: None,
    }) {
        ResponseBody::MessagesPage { messages, cursor } => {
            assert_eq!(messages.len(), 1);
            assert_eq!((cursor.after, cursor.through), (1, 5));
            cursor
        }
        other => panic!("unexpected response {other:?}"),
    };
    sdk.send_message(workspace, from, None, MessageKindInfo::Brief, "late")
        .unwrap();
    assert!(matches!(
        client.call(RequestBody::ReadMessagesAfter {
            workspace,
            pane: "w2:p3".parse().unwrap(),
            unread_only: false,
            limit: None,
            cursor
        }),
        ResponseBody::Error {
            code: ErrorCode::PermissionDenied,
            ..
        }
    ));
    let mut next = cursor;
    for id in 2..=5 {
        let response = client.call(RequestBody::ReadMessagesAfter {
            workspace,
            pane,
            unread_only: false,
            limit: None,
            cursor: next,
        });
        let messages = match response {
            ResponseBody::MessagesPage { messages, cursor } if id < 5 => {
                assert_eq!(cursor.through, 5);
                next = cursor;
                messages
            }
            ResponseBody::Messages { messages } if id == 5 => messages,
            _ => panic!("invalid continuation"),
        };
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, format!("m{id}"));
    }
    client.call(RequestBody::AckMessage {
        message_id: "m2".into(),
        pane,
    });
    assert!(
        sdk.read_messages(workspace, pane, false, Some(0))
            .unwrap()
            .is_empty()
    );
    let unread = sdk.read_messages(workspace, pane, true, Some(3)).unwrap();
    assert!(unread.iter().map(|m| m.id.as_str()).eq(["m1", "m3", "m4"]));
    assert_eq!(
        sdk.read_messages(workspace, pane, false, None)
            .unwrap()
            .len(),
        6
    );
    drop((client, sdk));
    daemon.stop();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn oversized_responses_report_the_request_id_and_preserve_the_stream() {
    let root = unique_dir();
    let runtime = root.join("run");
    fs::create_dir_all(&root).unwrap();
    let daemon = RunningDaemon::start(runtime.clone(), write_fake_holder(&root));
    let mut client = Client::connect(&runtime);
    let workspace = "w1".parse().unwrap();
    let pane = "w1:p2".parse().unwrap();
    // Simulate a pre-limit entry in the existing database.
    let db = rusqlite::Connection::open(state_db_path(&runtime)).unwrap();
    db.execute("INSERT INTO agent_messages (workspace, from_pane, to_pane, kind, payload, created_at_ms, acked_by_json)
                VALUES ('w1','w1:p1','w1:p2','brief',?1,42,'[]')", ["\0".repeat(16384)]).unwrap();
    assert!(matches!(
        client.call(RequestBody::ReadMessages {
            workspace,
            pane,
            unread_only: false,
            limit: None,
        }),
        ResponseBody::Error {
            code: ErrorCode::FrameTooLarge,
            ..
        }
    ));
    for _ in 0..2 {
        assert!(matches!(
            client.call(RequestBody::RegisterWait {
                workspace,
                waiter: pane,
                awaited: vec!["w1:p3".into()],
                reason: "a".repeat(36_000),
            }),
            ResponseBody::WaitRegistered { .. }
        ));
    }
    assert!(matches!(
        client.call(RequestBody::ListWaits {
            workspace,
            waiter: Some(pane)
        }),
        ResponseBody::Error {
            code: ErrorCode::FrameTooLarge,
            ..
        }
    ));
    assert!(matches!(
        client.call(RequestBody::List),
        ResponseBody::Sessions { .. }
    ));
    drop((db, client));
    daemon.stop();
    fs::remove_dir_all(root).unwrap();
}
