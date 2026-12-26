//! Integration tests for M3 P20 (#166, A17/A21/A26):
//! - Acceptance #1: Two users in the same environment compete for interactive input on the same
//!   session -> strictly ONE writer wins and retains control; the competing user is refused write
//!   and can still observe read-only without disrupting the active writer.
//! - Acceptance #2: Revoking interactive write control immediately closes the active remote writer
//!   (`CloseReason::WriteRevoked`) and revokes its holder grant while the underlying process keeps
//!   running under local authority (still serving local writes and observers).
//! - Explicit write takeover & 5-minute interactive TTL cap (`MAX_INTERACTIVE_GRANT_TTL_MS`).
use poimen_daemon::auth::{MAX_INTERACTIVE_GRANT_TTL_MS, WriterAcquireError, WriterRegistry};
use poimen_daemon::terminal_host::{Env, Host, Target, Whereabouts};
use poimen_domain::session::SessionId;
use poimen_local::{Envelope, ListenerKey};
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody, HolderStatus,
};
use poimen_protocol::terminal::{Access, CloseReason, FromHost, Mode, Refusal, ToHost};
use poimen_protocol::{read_frame, write_frame};
use std::collections::HashMap;
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;
use uuid::Uuid;

const PEER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PEER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Default)]
struct HolderState {
    writes: Mutex<Vec<(Vec<u8>, Option<String>)>>,
    live_grants: Mutex<Vec<String>>,
    alive: AtomicBool,
    push: Mutex<Vec<UnixStream>>,
}

fn spawn_fake_holder(dir: &std::path::Path, _session: SessionId, state: Arc<HolderState>) {
    state.alive.store(true, Ordering::SeqCst);
    let sock = dir.join("holder.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let key = Arc::new(ListenerKey::publish(&sock).unwrap());
    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let state = state.clone();
            let key = key.clone();
            thread::spawn(move || {
                let mut conn = conn;
                let Ok(hello) = read_frame::<_, Envelope<HolderRequest>>(&mut conn) else {
                    return;
                };
                if !key.accepts(&hello) {
                    return;
                }
                let _ = write_frame(
                    &mut conn,
                    &HolderResponse {
                        id: hello.request.id,
                        body: HolderResponseBody::HelloOk {
                            version: 1,
                            child_pid: 4242,
                        },
                    },
                );
                while let Ok(req) = read_frame::<_, HolderRequest>(&mut conn) {
                    let body = match req.body {
                        HolderRequestBody::Status => {
                            let status =
                                serde_json::from_value::<HolderStatus>(serde_json::json!({
                                    "child_pid": 4242,
                                    "rows": 24,
                                    "cols": 80,
                                    "output_offset": 2,
                                    "last_input_seq": 0,
                                    "exit": null
                                }))
                                .unwrap();
                            HolderResponseBody::Status { status }
                        }
                        HolderRequestBody::Subscribe { .. } => {
                            let _ = write_frame(
                                &mut conn,
                                &HolderResponse {
                                    id: req.id,
                                    body: HolderResponseBody::Snapshot {
                                        offset: 0,
                                        data: b"$ ".to_vec(),
                                    },
                                },
                            );
                            state.push.lock().unwrap().push(conn.try_clone().unwrap());
                            continue;
                        }
                        HolderRequestBody::Write { data, grant_id, .. } => {
                            let ok = match grant_id.as_deref() {
                                None => true, // local authority write (no remote grant needed)
                                Some(g) => state.live_grants.lock().unwrap().iter().any(|x| x == g),
                            };
                            if ok && state.alive.load(Ordering::SeqCst) {
                                state.writes.lock().unwrap().push((data, grant_id));
                                HolderResponseBody::Done
                            } else {
                                HolderResponseBody::Error {
                                    code: poimen_protocol::ErrorCode::PermissionDenied,
                                    message: "writer grant revoked".into(),
                                }
                            }
                        }
                        _ => HolderResponseBody::Done,
                    };
                    if write_frame(&mut conn, &HolderResponse { id: req.id, body }).is_err() {
                        break;
                    }
                }
            });
        }
    });
}

struct TestEnv {
    dir: PathBuf,
    session: SessionId,
    access: Mutex<HashMap<String, Access>>,
    epoch: AtomicU64,
    holder: Arc<HolderState>,
    revoked_grants: Mutex<Vec<String>>,
}

impl Env for TestEnv {
    fn access(&self, peer: &str, workspace: &str) -> io::Result<Option<Access>> {
        Ok((workspace == "w1")
            .then(|| self.access.lock().unwrap().get(peer).copied())
            .flatten())
    }

    fn epoch(&self) -> io::Result<u64> {
        Ok(self.epoch.load(Ordering::SeqCst))
    }

    fn running(&self) -> Vec<Whereabouts> {
        vec![Whereabouts {
            target: "term-1".into(),
            workspace: "w1".into(),
            tab: "t1".into(),
            pane: "p1".into(),
        }]
    }

    fn resolve(&self, target: &str) -> Option<Target> {
        (target == "term-1").then(|| Target {
            session: self.session,
            dir: self.dir.clone(),
            workspace: "w1".into(),
        })
    }

    fn grant_writer(&self, _: SessionId, peer: &str) -> io::Result<String> {
        let id = format!("grant-{}", &peer[..8]);
        self.holder.live_grants.lock().unwrap().push(id.clone());
        Ok(id)
    }

    fn revoke_writer(&self, _: SessionId, grant_id: &str) {
        self.holder
            .live_grants
            .lock()
            .unwrap()
            .retain(|g| g != grant_id);
        self.revoked_grants
            .lock()
            .unwrap()
            .push(grant_id.to_owned());
    }
}

struct Rig {
    dir: PathBuf,
    session: SessionId,
    env: Arc<TestEnv>,
    host: Arc<Host<TestEnv>>,
}

impl Rig {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("poimen-p20-{tag}-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = SessionId::new(1);
        let holder = Arc::new(HolderState::default());
        spawn_fake_holder(&dir, session, holder.clone());
        let mut access = HashMap::new();
        access.insert(PEER_A.into(), Access::Write);
        access.insert(PEER_B.into(), Access::Write);
        let env = Arc::new(TestEnv {
            dir: dir.clone(),
            session,
            access: Mutex::new(access),
            epoch: AtomicU64::new(1),
            holder,
            revoked_grants: Mutex::new(Vec::new()),
        });
        let host = Host::new(env.clone());
        Self {
            dir,
            session,
            env,
            host,
        }
    }

    fn connect(&self, peer: &str) -> UnixStream {
        let (client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let host = self.host.clone();
        let peer = peer.to_owned();
        thread::spawn(move || host.serve(&peer, server));
        client
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Acceptance #1: Two users in the same environment compete concurrently for write input on the
/// same session -> strictly ONE writer wins and retains control; the competing user is refused
/// write (`Refusal::ReadOnly`) and can still open read-only (`Mode::Observe`).
#[test]
fn two_competing_users_race_for_write_and_single_writer_retains_control() {
    let rig = Rig::new("compete");
    let barrier = Arc::new(Barrier::new(2));

    let attempt_write = |peer: &'static str, bar: Arc<Barrier>, host: Arc<Host<TestEnv>>| {
        thread::spawn(move || {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let peer_s = peer.to_owned();
            thread::spawn(move || host.serve(&peer_s, server));
            bar.wait();
            write_frame(
                &mut client,
                &ToHost::Open {
                    target: "term-1".into(),
                    mode: Mode::Write,
                    cols: 80,
                    rows: 24,
                },
            )
            .unwrap();
            let first = read_frame::<_, FromHost>(&mut client).unwrap();
            (peer, first, client)
        })
    };

    let t_a = attempt_write(PEER_A, barrier.clone(), rig.host.clone());
    let t_b = attempt_write(PEER_B, barrier, rig.host.clone());
    let (peer_a, reply_a, client_a) = t_a.join().unwrap();
    let (peer_b, reply_b, client_b) = t_b.join().unwrap();

    let mut winners = Vec::new();
    let mut losers = Vec::new();
    for (p, r, c) in [(peer_a, reply_a, client_a), (peer_b, reply_b, client_b)] {
        match r {
            FromHost::Opened {
                mode: Mode::Write, ..
            } => winners.push((p, c)),
            FromHost::Refused {
                reason: Refusal::ReadOnly,
            } => losers.push(p),
            other => panic!("unexpected reply for {p}: {other:?}"),
        }
    }

    assert_eq!(winners.len(), 1, "strictly one writer must win");
    assert_eq!(losers.len(), 1, "competing writer must be refused");
    let (winner_peer, mut winner_sock) = winners.pop().unwrap();
    let loser_peer = losers[0];

    // Confirm active_writer matches the winning user.
    let active = rig.host.active_writer(rig.session).unwrap();
    assert_eq!(active.actor, winner_peer);

    // Drain initial snapshot and verify the sole writer's keystrokes reach the holder.
    let snap = read_frame::<_, FromHost>(&mut winner_sock).unwrap();
    assert!(matches!(snap, FromHost::Output { .. }));
    write_frame(
        &mut winner_sock,
        &ToHost::Input {
            data: b"whoami\n".to_vec(),
        },
    )
    .unwrap();

    // Competing user can STILL open read-only (`Mode::Observe`) without interrupting the writer!
    let mut observer = rig.connect(loser_peer);
    write_frame(
        &mut observer,
        &ToHost::Open {
            target: "term-1".into(),
            mode: Mode::Observe,
            cols: 80,
            rows: 24,
        },
    )
    .unwrap();
    assert!(matches!(
        read_frame::<_, FromHost>(&mut observer).unwrap(),
        FromHost::Opened {
            mode: Mode::Observe,
            ..
        }
    ));

    // Wait briefly for the winner's input write to hit the fake holder.
    for _ in 0..30 {
        if !rig.env.holder.writes.lock().unwrap().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let writes = rig.env.holder.writes.lock().unwrap();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].0, b"whoami\n");
    assert_eq!(
        writes[0].1.as_deref(),
        Some(format!("grant-{}", &winner_peer[..8]).as_str())
    );
    drop(writes);

    // Cleanly close both streams.
    let _ = write_frame(&mut winner_sock, &ToHost::Close {});
    let _ = write_frame(&mut observer, &ToHost::Close {});
}

/// Acceptance #2: Revoking interactive write control closes the active writer (`WriteRevoked`) and
/// revokes its holder grant while the underlying process stays alive under local authority.
#[test]
fn revoking_interactive_control_closes_writer_while_process_stays_under_local_authority() {
    let rig = Rig::new("revoke");
    let mut writer = rig.connect(PEER_A);
    write_frame(
        &mut writer,
        &ToHost::Open {
            target: "term-1".into(),
            mode: Mode::Write,
            cols: 80,
            rows: 24,
        },
    )
    .unwrap();
    assert!(matches!(
        read_frame::<_, FromHost>(&mut writer).unwrap(),
        FromHost::Opened {
            mode: Mode::Write,
            ..
        }
    ));
    let _ = read_frame::<_, FromHost>(&mut writer).unwrap(); // snapshot

    // Writer sends input successfully while holding the lease.
    write_frame(
        &mut writer,
        &ToHost::Input {
            data: b"echo hi\n".to_vec(),
        },
    )
    .unwrap();
    for _ in 0..30 {
        if !rig.env.holder.writes.lock().unwrap().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(rig.env.holder.writes.lock().unwrap().len(), 1);

    // Revoke interactive write control!
    let revoked_lease = rig.host.revoke_interactive_writer(rig.session).unwrap();
    assert_eq!(revoked_lease.actor, PEER_A);
    assert!(rig.host.active_writer(rig.session).is_none());

    // The remote writer stream MUST receive `Closed { reason: WriteRevoked }`.
    let closed = read_frame::<_, FromHost>(&mut writer).unwrap();
    assert_eq!(
        closed,
        FromHost::Closed {
            reason: CloseReason::WriteRevoked
        }
    );

    // Holder grant is revoked cleanly, AND the underlying process remains alive under local authority!
    for _ in 0..30 {
        if !rig.env.revoked_grants.lock().unwrap().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        rig.env
            .revoked_grants
            .lock()
            .unwrap()
            .iter()
            .any(|g| g == &format!("grant-{}", &PEER_A[..8]))
    );
    assert!(
        rig.env.holder.alive.load(Ordering::SeqCst),
        "local process must remain alive after revoking remote writer"
    );

    // Verify local authority can still observe/interact with the live process directly!
    let mut observer = rig.connect(PEER_B);
    write_frame(
        &mut observer,
        &ToHost::Open {
            target: "term-1".into(),
            mode: Mode::Observe,
            cols: 80,
            rows: 24,
        },
    )
    .unwrap();
    assert!(matches!(
        read_frame::<_, FromHost>(&mut observer).unwrap(),
        FromHost::Opened {
            mode: Mode::Observe,
            ..
        }
    ));
    let _ = write_frame(&mut observer, &ToHost::Close {});
}

/// Verifies `WriterRegistry` explicit write takeover, 5-minute TTL cap, renewal, and expiry.
#[test]
fn explicit_takeover_and_five_minute_ttl_enforce_single_writer_bounds() {
    let reg = WriterRegistry::new();
    let s1 = SessionId::new(7);
    let t0 = 1_800_000_000_000i64;

    // Exceeding the 5-minute interactive TTL cap is rejected (A26).
    assert_eq!(
        reg.acquire_writer(
            s1,
            "user-a",
            "g1",
            t0,
            MAX_INTERACTIVE_GRANT_TTL_MS + 1,
            None
        )
        .unwrap_err(),
        WriterAcquireError::InvalidTtl
    );

    let revoked_a = Arc::new(AtomicBool::new(false));
    let flag_a = revoked_a.clone();
    let lease_a = reg
        .acquire_writer(
            s1,
            "user-a",
            "g1",
            t0,
            MAX_INTERACTIVE_GRANT_TTL_MS,
            Some(Box::new(move || {
                flag_a.store(true, Ordering::SeqCst);
            })),
        )
        .unwrap();

    // Competing user B cannot silently acquire while A's lease is active.
    assert!(matches!(
        reg.acquire_writer(s1, "user-b", "g2", t0 + 1_000, 60_000, None),
        Err(WriterAcquireError::Busy { ref holder_actor, .. }) if holder_actor == "user-a"
    ));

    // Explicit authorized write takeover revokes A's hook and installs B as sole writer.
    let (lease_b, displaced) = reg
        .takeover_writer(s1, "user-b", "g2", t0 + 2_000, 60_000, None)
        .unwrap();
    assert!(revoked_a.load(Ordering::SeqCst));
    assert_eq!(displaced.unwrap().lease_epoch, lease_a.lease_epoch);
    assert_eq!(reg.active_writer(s1, t0 + 3_000).unwrap().actor, "user-b");

    // Old writer's release MUST NOT clobber the new writer's lease!
    assert!(!reg.release_writer(s1, lease_a.lease_epoch));
    assert_eq!(
        reg.active_writer(s1, t0 + 4_000).unwrap().lease_epoch,
        lease_b.lease_epoch
    );

    // Renewal works before expiry, and fails once expired.
    let renewed = reg
        .renew_writer(s1, "user-b", lease_b.lease_epoch, t0 + 50_000, 60_000)
        .unwrap();
    assert_eq!(renewed.expires_at_ms, t0 + 110_000);
    assert!(reg.active_writer(s1, t0 + 110_000).is_none());
    assert_eq!(
        reg.renew_writer(s1, "user-b", lease_b.lease_epoch, t0 + 110_001, 60_000)
            .unwrap_err(),
        WriterAcquireError::LeaseNotActive
    );
}
