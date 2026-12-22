use poimen_domain::session::SessionId;
use poimen_holder::access::{AccessRejection, CommitItem, InputGate};
use poimen_holder::pty::Size;
use poimen_holder::{Config, serve};
use poimen_local::write_request;
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody, HolderRole,
};
use poimen_protocol::{ErrorCode, read_frame};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn unique_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "phacc-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ))
}

struct HolderClient {
    stream: UnixStream,
    next_id: u64,
}

impl HolderClient {
    fn connect(dir: &Path, session: SessionId) -> Self {
        let mut stream = UnixStream::connect(dir.join("holder.sock")).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write_request(
            &mut stream,
            &HolderRequest {
                id: 1,
                body: HolderRequestBody::Hello {
                    versions: vec![1],
                    session,
                },
            },
        )
        .unwrap();
        let res: HolderResponse = read_frame(&mut stream).unwrap();
        assert!(matches!(res.body, HolderResponseBody::HelloOk { .. }));
        Self { stream, next_id: 2 }
    }

    fn call(&mut self, body: HolderRequestBody) -> HolderResponseBody {
        let id = self.next_id;
        self.next_id += 1;
        write_request(&mut self.stream, &HolderRequest { id, body }).unwrap();
        let res: HolderResponse = read_frame(&mut self.stream).unwrap();
        assert_eq!(res.id, id);
        res.body
    }
}

#[test]
fn revocation_cancels_pending_uncommitted_writes_without_suppressing_terminal_replies() {
    let mut gate = InputGate::new();
    gate.grant("g-obs".into(), HolderRole::Observer);
    gate.grant("g-wrt".into(), HolderRole::Writer);
    gate.grant("g-other".into(), HolderRole::Writer);

    // Observer is rejected at admission.
    assert_eq!(
        gate.enqueue_user_write(Some("g-obs".into()), 1, b"nope".to_vec()),
        Err(AccessRejection::ObserverCannotWrite)
    );

    // Writers queue pending uncommitted writes and a terminal reply is queued separately.
    gate.enqueue_user_write(Some("g-wrt".into()), 1, b"revoked-1".to_vec())
        .unwrap();
    gate.enqueue_user_write(Some("g-other".into()), 2, b"kept-2".to_vec())
        .unwrap();
    gate.enqueue_user_write(Some("g-wrt".into()), 3, b"revoked-3".to_vec())
        .unwrap();
    gate.enqueue_terminal_reply(b"\x1b[1;1R".to_vec());

    // Revoking g-wrt cancels both of its pending uncommitted writes immediately.
    let canceled = gate.revoke("g-wrt");
    assert_eq!(canceled, 2);
    assert_eq!(
        gate.enqueue_user_write(Some("g-wrt".into()), 4, b"after-revoke".to_vec()),
        Err(AccessRejection::Revoked)
    );

    // Terminal reply is committed first, followed by the still-authorized writer; revoked writes never commit.
    assert_eq!(
        gate.pop_next_commit(),
        Some(CommitItem::TerminalReply(b"\x1b[1;1R".to_vec()))
    );
    match gate.pop_next_commit() {
        Some(CommitItem::UserWrite(w)) => {
            assert_eq!(w.grant_id.as_deref(), Some("g-other"));
            assert_eq!(w.data, b"kept-2");
        }
        other => panic!("expected kept-2 write, got {other:?}"),
    }
    assert_eq!(gate.pop_next_commit(), None);
}

#[test]
fn live_holder_enforces_observer_writer_revocation_and_allows_terminal_replies() {
    let dir = unique_dir();
    let session = SessionId::new(41);
    let dir_clone = dir.clone();
    let handle = thread::spawn(move || {
        serve(Config {
            session,
            dir: dir_clone,
            program: "/bin/sh".to_string(),
            args: Vec::new(),
            cwd: None,
            size: Size { rows: 24, cols: 80 },
            linger: Duration::from_millis(50),
            context: None,
            extra_env: Default::default(),
        })
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while !(dir.join("meta.json").exists() && dir.join("holder.sock").exists()) {
        assert!(Instant::now() < deadline, "holder did not start");
        thread::sleep(Duration::from_millis(15));
    }

    // A valid UID and knowledge of the session id alone are insufficient.
    let mut raw = UnixStream::connect(dir.join("holder.sock")).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    for (i, body) in [
        HolderRequestBody::Hello {
            versions: vec![1],
            session,
        },
        HolderRequestBody::GrantAccess {
            grant_id: "g0".into(),
            role: HolderRole::Writer,
        },
        HolderRequestBody::RevokeAccess {
            grant_id: "g0".into(),
        },
        HolderRequestBody::TerminalReply { data: vec![1] },
        HolderRequestBody::Write {
            input_seq: 1,
            data: vec![1],
            grant_id: None,
        },
    ]
    .into_iter()
    .enumerate()
    {
        poimen_protocol::write_frame(
            &mut raw,
            &HolderRequest {
                id: i as u64 + 1,
                body,
            },
        )
        .unwrap();
        let reply: HolderResponse = read_frame(&mut raw).unwrap();
        assert!(matches!(
            reply.body,
            HolderResponseBody::Error {
                code: ErrorCode::PermissionDenied | ErrorCode::HandshakeRequired,
                ..
            }
        ));
    }
    drop(raw);
    assert_eq!(
        InputGate::new().check_write(None),
        Err(AccessRejection::UnknownGrant)
    );

    let mut c = HolderClient::connect(&dir, session);
    assert_eq!(
        c.call(HolderRequestBody::GrantAccess {
            grant_id: "g-obs".into(),
            role: HolderRole::Observer,
        }),
        HolderResponseBody::Done
    );
    assert_eq!(
        c.call(HolderRequestBody::GrantAccess {
            grant_id: "g-wrt".into(),
            role: HolderRole::Writer,
        }),
        HolderResponseBody::Done
    );

    // Observer can read screen/snapshot, but cannot inject PTY input.
    assert!(matches!(
        c.call(HolderRequestBody::Screen),
        HolderResponseBody::Screen { .. }
    ));
    match c.call(HolderRequestBody::Write {
        input_seq: 1,
        data: b"printf OBS_SHOULD_NOT_RUN\\n\r".to_vec(),
        grant_id: Some("g-obs".into()),
    }) {
        HolderResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::PermissionDenied),
        other => panic!("observer write must be denied, got {other:?}"),
    }

    // Writer can inject input while active.
    assert_eq!(
        c.call(HolderRequestBody::Write {
            input_seq: 1,
            data: b"printf 'WRITER_%s_OK\\n' LIVE\r".to_vec(),
            grant_id: Some("g-wrt".into()),
        }),
        HolderResponseBody::Done
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let HolderResponseBody::Snapshot { data, .. } = c.call(HolderRequestBody::Snapshot) {
            let text = String::from_utf8_lossy(&data);
            assert!(
                !text.contains("OBS_SHOULD_NOT_RUN"),
                "observer payload must never reach PTY"
            );
            if text.contains("WRITER_LIVE_OK") {
                break;
            }
        }
        assert!(Instant::now() < deadline, "writer output did not appear");
        thread::sleep(Duration::from_millis(25));
    }

    // Revoking g-wrt immediately blocks new writes, while internal TerminalReply still reaches the PTY.
    assert_eq!(
        c.call(HolderRequestBody::RevokeAccess {
            grant_id: "g-wrt".into(),
        }),
        HolderResponseBody::Done
    );
    match c.call(HolderRequestBody::Write {
        input_seq: 2,
        data: b"printf REVOKED_BAD\\n\r".to_vec(),
        grant_id: Some("g-wrt".into()),
    }) {
        HolderResponseBody::Error { code, .. } => assert_eq!(code, ErrorCode::PermissionDenied),
        other => panic!("revoked writer must be denied, got {other:?}"),
    }

    assert_eq!(
        c.call(HolderRequestBody::TerminalReply {
            data: b"printf 'TERM_%s_OK\\n' REPLY\r".to_vec(),
        }),
        HolderResponseBody::Done
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let HolderResponseBody::Snapshot { data, .. } = c.call(HolderRequestBody::Snapshot) {
            let text = String::from_utf8_lossy(&data);
            assert!(!text.contains("REVOKED_BAD"));
            if text.contains("TERM_REPLY_OK") {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "terminal reply must still reach PTY after writer revocation"
        );
        thread::sleep(Duration::from_millis(25));
    }

    assert_eq!(
        c.call(HolderRequestBody::Terminate),
        HolderResponseBody::Done
    );
    handle.join().unwrap().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn repeated_grants_do_not_upgrade_roles_or_clear_revocation() {
    let mut gate = InputGate::new();
    assert!(gate.grant("g1".into(), HolderRole::Observer));
    assert!(!gate.grant("g1".into(), HolderRole::Writer));
    assert_eq!(
        gate.check_write(Some("g1")),
        Err(AccessRejection::ObserverCannotWrite)
    );
    gate.revoke("g2");
    assert!(!gate.grant("g2".into(), HolderRole::Writer));
    assert_eq!(gate.check_write(Some("g2")), Err(AccessRejection::Revoked));
}
