//! The host side of a terminal watched from another machine (`poimen_protocol::terminal`).
//!
//! One conversation per stream: the first message opens a terminal, the answer says whether the
//! peer may, and then output flows out and keystrokes flow in until either side ends it. Everything
//! that decides is here and in the daemon's store; the transport only carries bytes:
//! - the peer's access is read from the store when the terminal opens and again whenever
//!   `peer_epoch` moves, so taking access back cuts the stream within a fraction of a second;
//! - typing goes to the holder under a writer grant of its own (`peer:<id>`), so the holder itself
//!   refuses input once that grant is revoked, even if this code were slow;
//! - an observer never resizes or types, and a terminal that does not exist and one the peer has no
//!   access to get the same refusal.
use crate::auth::{MAX_INTERACTIVE_GRANT_TTL_MS, WriterLease, WriterRegistry};
use crate::holder_client::connect_and_hello;
use poimen_domain::session::SessionId;
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody,
};
use poimen_protocol::terminal::{
    Access, CloseReason, FromHost, Listed, MAX_CHUNK_BYTES, MAX_LISTED, MAX_OPEN_PER_PEER, Mode,
    Refusal, ToHost, decide,
};
use poimen_protocol::{FrameError, read_frame, write_frame};
use std::collections::HashMap;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// How often an open stream looks at whether the peer's access moved while the terminal is quiet.
const WATCH_EVERY: Duration = Duration::from_millis(200);
/// How long a peer has to send its first message.
const FIRST_MESSAGE: Duration = Duration::from_secs(10);

/// Where a terminal is, as the daemon knows it.
pub struct Target {
    pub session: SessionId,
    /// The session's directory (`holder.sock` lives there).
    pub dir: PathBuf,
    /// The workspace the terminal belongs to: what the peer's access is granted on.
    pub workspace: String,
}

/// A running terminal and where it sits, as the daemon knows it.
pub struct Whereabouts {
    pub target: String,
    pub workspace: String,
    pub tab: String,
    pub pane: String,
}

/// What the host needs from the daemon. A trait so the conversation can be tested without one.
pub trait Env: Send + Sync + 'static {
    /// What `peer` may do in the terminals of `workspace`.
    fn access(&self, peer: &str, workspace: &str) -> io::Result<Option<Access>>;
    /// A number that changes whenever any peer's access changes.
    fn epoch(&self) -> io::Result<u64>;
    /// Every running terminal that sits in a workspace (the host keeps only what a peer may open).
    fn running(&self) -> Vec<Whereabouts>;
    /// The terminal `target` names, or `None` (it does not exist, or it is not running).
    fn resolve(&self, target: &str) -> Option<Target>;
    /// Let `peer` type into the session; returns the id of the grant the holder will check.
    fn grant_writer(&self, session: SessionId, peer: &str) -> io::Result<String>;
    /// Take that grant back. Never fails loudly: the holder refuses input from it from now on.
    fn revoke_writer(&self, session: SessionId, grant_id: &str);
}

pub struct Host<E: Env> {
    env: Arc<E>,
    open: Mutex<HashMap<String, usize>>,
    writers: WriterRegistry,
}

/// One open stream: who ends it first says why, and only once.
struct Stream {
    out: Mutex<UnixStream>,
    done: AtomicBool,
}

impl Stream {
    fn send(&self, message: &FromHost) -> bool {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        write_frame(&mut *out, message).is_ok()
    }

    /// End the stream with a reason, once. Shutting the socket wakes the thread reading from it.
    fn close(&self, reason: CloseReason) {
        if !self.done.swap(true, Ordering::SeqCst) {
            self.send(&FromHost::Closed { reason });
            let out = self.out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = out.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn frame_io(e: FrameError) -> io::Error {
    match e {
        FrameError::Closed => io::Error::new(io::ErrorKind::UnexpectedEof, "closed"),
        FrameError::Io(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, format!("{other:?}")),
    }
}

fn holder_call(
    s: &mut UnixStream,
    id: u64,
    body: HolderRequestBody,
) -> io::Result<HolderResponseBody> {
    write_frame(s, &HolderRequest { id, body }).map_err(frame_io)?;
    Ok(read_frame::<_, HolderResponse>(s).map_err(frame_io)?.body)
}

/// Whether `access` still allows what `mode` was granted.
fn still_ok(access: Option<Access>, mode: Mode) -> Result<(), CloseReason> {
    match (access, mode) {
        (None, _) => Err(CloseReason::AccessRevoked),
        (Some(Access::Observe), Mode::Write) => Err(CloseReason::WriteRevoked),
        _ => Ok(()),
    }
}

impl<E: Env> Host<E> {
    pub fn new(env: Arc<E>) -> Arc<Self> {
        Arc::new(Self {
            env,
            open: Mutex::new(HashMap::new()),
            writers: WriterRegistry::new(),
        })
    }

    /// Currently active exclusive remote writer lease for `session`, if any (P20, #166).
    pub fn active_writer(&self, session: SessionId) -> Option<WriterLease> {
        self.writers.active_writer(session, now_epoch_ms())
    }

    /// Revoke interactive remote write control on `session` immediately: closes the active writer
    /// stream with [`CloseReason::WriteRevoked`] while leaving the local session process running
    /// under local authority (P20, #166, A26).
    pub fn revoke_interactive_writer(&self, session: SessionId) -> Option<WriterLease> {
        self.writers.revoke_writer(session)
    }

    /// Streams `peer` holds open right now.
    #[cfg(test)]
    pub fn open_count(&self, peer: &str) -> usize {
        *self
            .open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .unwrap_or(&0)
    }

    /// Serve one stream from `peer` until it ends. Blocks; the caller gives it a thread.
    pub fn serve(self: &Arc<Self>, peer: &str, client: UnixStream) {
        let Ok(mut reader) = client.try_clone() else {
            return;
        };
        let stream = Arc::new(Stream {
            out: Mutex::new(client),
            done: AtomicBool::new(false),
        });
        let _ = reader.set_read_timeout(Some(FIRST_MESSAGE));
        let open = match read_frame::<_, ToHost>(&mut reader) {
            Ok(m) => m,
            Err(_) => return stream.close(CloseReason::Violation),
        };
        let refuse = |reason: Refusal| {
            stream.send(&FromHost::Refused { reason });
            stream.done.store(true, Ordering::SeqCst);
            let out = stream.out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = out.shutdown(std::net::Shutdown::Both);
        };
        if matches!(open, ToHost::List {}) {
            return self.list(peer, &stream);
        }
        let ToHost::Open { target, mode, .. } = &open else {
            return refuse(Refusal::Malformed);
        };
        if let Err(r) = open.check() {
            return refuse(r);
        }
        // The epoch is taken before the access is read: a change from here on is always seen.
        let Ok(epoch) = self.env.epoch() else {
            return refuse(Refusal::NoAccess);
        };
        // A terminal that is not there and one the peer may not see answer the same.
        let Some(found) = self.env.resolve(target) else {
            return refuse(Refusal::NoAccess);
        };
        let access = match self.env.access(peer, &found.workspace) {
            Ok(a) => a,
            Err(_) => return refuse(Refusal::NoAccess),
        };
        let mode = match decide(access, *mode) {
            Ok(m) => m,
            Err(r) => return refuse(r),
        };
        let Some(_slot) = Slot::take(self, peer) else {
            return refuse(Refusal::TooMany);
        };
        // Enforce single-writer exclusivity per session (P20, #166, A17/A26): if another remote
        // writer already holds input on this session, refuse write so only ONE writer retains
        // control while observers remain unaffected.
        let writer_lease = if mode == Mode::Write {
            let close_stream = stream.clone();
            match self.writers.acquire_writer(
                found.session,
                peer,
                "",
                now_epoch_ms(),
                MAX_INTERACTIVE_GRANT_TTL_MS,
                Some(Box::new(move || {
                    close_stream.close(CloseReason::WriteRevoked);
                })),
            ) {
                Ok(lease) => Some(lease),
                Err(_) => return refuse(Refusal::ReadOnly),
            }
        } else {
            None
        };
        let _writer_guard = writer_lease.as_ref().map(|lease| WriterGuard {
            host: self.clone(),
            session: found.session,
            lease_epoch: lease.lease_epoch,
        });
        let _ = reader.set_read_timeout(None);
        if let Err(e) = self.run(
            peer,
            found,
            mode,
            epoch,
            writer_lease.as_ref().map(|l| l.lease_epoch),
            &stream,
            reader,
        ) {
            eprintln!("poimen terminal for peer {peer}: {e}");
            stream.close(CloseReason::HostStopping);
        }
    }

    /// Answer a listing: the terminals in workspaces `peer` has access to, never the others, and
    /// then end the stream. The access is read now, so a listing is never older than the answer.
    fn list(&self, peer: &str, stream: &Stream) {
        let mut seen: HashMap<String, Option<Access>> = HashMap::new();
        let mut terminals = Vec::new();
        for w in self.env.running() {
            let access = match seen.get(&w.workspace) {
                Some(a) => *a,
                None => {
                    let a = self.env.access(peer, &w.workspace).ok().flatten();
                    seen.insert(w.workspace.clone(), a);
                    a
                }
            };
            if let Some(access) = access {
                terminals.push(Listed {
                    target: w.target,
                    workspace: w.workspace,
                    tab: w.tab,
                    pane: w.pane,
                    access,
                });
            }
        }
        terminals
            .sort_by(|a, b| (&a.workspace, &a.tab, &a.pane).cmp(&(&b.workspace, &b.tab, &b.pane)));
        terminals.truncate(MAX_LISTED);
        stream.send(&FromHost::Listing { terminals });
        stream.done.store(true, Ordering::SeqCst);
        let out = stream.out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = out.shutdown(std::net::Shutdown::Both);
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        peer: &str,
        found: Target,
        mode: Mode,
        epoch: u64,
        writer_lease_epoch: Option<u64>,
        stream: &Arc<Stream>,
        mut reader: UnixStream,
    ) -> io::Result<()> {
        let Target {
            session,
            dir,
            workspace,
        } = found;
        let (mut ctrl, _) = connect_and_hello(&dir, session)?;
        let status = match holder_call(&mut ctrl, 2, HolderRequestBody::Status)? {
            HolderResponseBody::Status { status } => status,
            other => return Err(io::Error::other(format!("holder status: {other:?}"))),
        };
        let (mut sub, _) = connect_and_hello(&dir, session)?;
        let first = match holder_call(&mut sub, 2, HolderRequestBody::Subscribe { from: None })? {
            HolderResponseBody::Snapshot { data, .. } => data,
            other => return Err(io::Error::other(format!("holder subscribe: {other:?}"))),
        };
        let grant = match mode {
            Mode::Write => {
                let g = self.env.grant_writer(session, peer)?;
                if let Some(lease_epoch) = writer_lease_epoch {
                    self.writers.bind_grant_id(session, lease_epoch, g.clone());
                }
                Some(g)
            }
            Mode::Observe => None,
        };
        // From here the grant is ours to give back, however the stream ends.
        let _cleanup = Cleanup {
            env: self.env.clone(),
            session,
            grant: grant.clone(),
        };
        stream.send(&FromHost::Opened {
            mode,
            cols: status.cols,
            rows: status.rows,
        });
        for chunk in first.chunks(MAX_CHUNK_BYTES) {
            if !stream.send(&FromHost::Output {
                data: chunk.to_vec(),
            }) {
                return Ok(());
            }
        }
        let mut epoch = epoch;
        let output = {
            let (env, stream, peer, workspace) = (
                self.env.clone(),
                stream.clone(),
                peer.to_owned(),
                workspace.clone(),
            );
            let _ = sub.set_read_timeout(Some(WATCH_EVERY));
            thread::spawn(move || {
                let mut epoch = epoch;
                while !stream.done.load(Ordering::SeqCst) {
                    match read_frame::<_, HolderResponse>(&mut sub) {
                        Ok(HolderResponse {
                            body: HolderResponseBody::Output { data, .. },
                            ..
                        }) => {
                            for chunk in data.chunks(MAX_CHUNK_BYTES) {
                                if !stream.send(&FromHost::Output {
                                    data: chunk.to_vec(),
                                }) {
                                    return stream.close(CloseReason::Requested);
                                }
                            }
                        }
                        Ok(HolderResponse {
                            body: HolderResponseBody::Exited { .. },
                            ..
                        }) => return stream.close(CloseReason::Exited),
                        Ok(_) => {}
                        Err(FrameError::Io(e))
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => return stream.close(CloseReason::Exited),
                    }
                    // Access moves only when the epoch does: look again then, and not before.
                    if let Ok(now) = env.epoch()
                        && now != epoch
                    {
                        epoch = now;
                        if let Err(why) = env
                            .access(&peer, &workspace)
                            .map(|a| still_ok(a, mode))
                            .unwrap_or(Err(CloseReason::AccessRevoked))
                        {
                            return stream.close(why);
                        }
                    }
                }
            })
        };
        let mut seq = status.last_input_seq;
        let mut id = 10u64;
        loop {
            let message = match read_frame::<_, ToHost>(&mut reader) {
                Ok(m) => m,
                Err(FrameError::Closed) | Err(FrameError::Io(_)) => break,
                Err(_) => {
                    stream.close(CloseReason::Violation);
                    break;
                }
            };
            if message.check().is_err() {
                stream.close(CloseReason::Violation);
                break;
            }
            // Look again before acting if the epoch moved since the last look.
            if let Ok(now) = self.env.epoch()
                && now != epoch
            {
                epoch = now;
                let access = self.env.access(peer, &workspace).unwrap_or(None);
                if let Err(why) = still_ok(access, mode) {
                    stream.close(why);
                    break;
                }
            }
            match message {
                ToHost::Input { data } => {
                    let Some(grant_id) = grant.clone() else {
                        // An observer that types has broken the contract.
                        stream.close(CloseReason::Violation);
                        break;
                    };
                    seq += 1;
                    id += 1;
                    let body = HolderRequestBody::Write {
                        input_seq: seq,
                        data,
                        grant_id: Some(grant_id),
                    };
                    match holder_call(&mut ctrl, id, body) {
                        Ok(HolderResponseBody::Done | HolderResponseBody::Duplicate) => {}
                        // The holder refuses input from a grant that was revoked.
                        Ok(HolderResponseBody::Error { .. }) => {
                            stream.close(CloseReason::WriteRevoked);
                            break;
                        }
                        _ => {
                            stream.close(CloseReason::HostStopping);
                            break;
                        }
                    }
                }
                // Only a writer sizes the terminal: a watcher must not reshape what someone else uses.
                ToHost::Resize { cols, rows } if mode == Mode::Write => {
                    id += 1;
                    let _ = holder_call(&mut ctrl, id, HolderRequestBody::Resize { rows, cols });
                }
                ToHost::Resize { .. } => {}
                ToHost::Close {} => {
                    stream.close(CloseReason::Requested);
                    break;
                }
                // A second `open` on a stream that is already open.
                ToHost::Open { .. } | ToHost::List {} => {
                    stream.close(CloseReason::Violation);
                    break;
                }
            }
        }
        stream.close(CloseReason::Requested);
        let _ = output.join();
        Ok(())
    }
}

/// A place among the terminals one peer holds open, given back when dropped.
struct Slot<E: Env> {
    host: Arc<Host<E>>,
    peer: String,
}

impl<E: Env> Slot<E> {
    fn take(host: &Arc<Host<E>>, peer: &str) -> Option<Self> {
        let mut open = host.open.lock().unwrap_or_else(|e| e.into_inner());
        let n = open.entry(peer.to_owned()).or_insert(0);
        if *n >= MAX_OPEN_PER_PEER {
            return None;
        }
        *n += 1;
        Some(Self {
            host: host.clone(),
            peer: peer.to_owned(),
        })
    }
}

impl<E: Env> Drop for Slot<E> {
    fn drop(&mut self) {
        let mut open = self.host.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = open.get_mut(&self.peer) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.peer);
            }
        }
    }
}

struct WriterGuard<E: Env> {
    host: Arc<Host<E>>,
    session: SessionId,
    lease_epoch: u64,
}

impl<E: Env> Drop for WriterGuard<E> {
    fn drop(&mut self) {
        self.host
            .writers
            .release_writer(self.session, self.lease_epoch);
    }
}

struct Cleanup<E: Env> {
    env: Arc<E>,
    session: SessionId,
    grant: Option<String>,
}

impl<E: Env> Drop for Cleanup<E> {
    fn drop(&mut self) {
        if let Some(grant) = &self.grant {
            self.env.revoke_writer(self.session, grant);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_local::{Envelope, ListenerKey};
    use poimen_protocol::holder::HolderStatus;
    use poimen_protocol::terminal::MAX_OPEN_PER_PEER;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicU64;

    const PEER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// What the fake holder saw, and what it should push.
    #[derive(Default)]
    struct HolderLog {
        writes: Mutex<Vec<(Vec<u8>, Option<String>)>>,
        resizes: Mutex<Vec<(u16, u16)>>,
        /// Grants the holder would still honour.
        live: Mutex<Vec<String>>,
        push: Mutex<Vec<UnixStream>>,
    }

    /// A holder that speaks the real protocol: credentialed hello, status, subscribe (snapshot,
    /// then pushed output), and writes that are refused when their grant is not live.
    fn fake_holder(dir: &std::path::Path, session: SessionId, log: Arc<HolderLog>) {
        let path = dir.join("holder.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let key = Arc::new(ListenerKey::publish(&path).unwrap());
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let (key, log) = (key.clone(), log.clone());
                thread::spawn(move || {
                    let hello: Envelope<HolderRequest> = match read_frame(&mut conn) {
                        Ok(h) => h,
                        Err(_) => return,
                    };
                    if !key.accepts(&hello) {
                        return;
                    }
                    let reply = |c: &mut UnixStream, id, body| {
                        write_frame(c, &HolderResponse { id, body }).unwrap()
                    };
                    reply(
                        &mut conn,
                        hello.request.id,
                        HolderResponseBody::HelloOk {
                            version: 1,
                            child_pid: 4242,
                        },
                    );
                    let _ = session;
                    while let Ok(req) = read_frame::<_, HolderRequest>(&mut conn) {
                        match req.body {
                            HolderRequestBody::Status => {
                                let status =
                                    serde_json::from_value::<HolderStatus>(serde_json::json!({
                                        "child_pid": 4242, "rows": 24, "cols": 80,
                                        "output_offset": 0, "last_input_seq": 0, "exit": null
                                    }))
                                    .unwrap();
                                reply(&mut conn, req.id, HolderResponseBody::Status { status });
                            }
                            HolderRequestBody::Subscribe { .. } => {
                                reply(
                                    &mut conn,
                                    req.id,
                                    HolderResponseBody::Snapshot {
                                        offset: 0,
                                        data: b"$ ".to_vec(),
                                    },
                                );
                                log.push.lock().unwrap().push(conn.try_clone().unwrap());
                            }
                            HolderRequestBody::Write { data, grant_id, .. } => {
                                let live = grant_id
                                    .as_ref()
                                    .is_some_and(|g| log.live.lock().unwrap().contains(g));
                                if live {
                                    log.writes.lock().unwrap().push((data, grant_id));
                                    reply(&mut conn, req.id, HolderResponseBody::Done);
                                } else {
                                    reply(
                                        &mut conn,
                                        req.id,
                                        HolderResponseBody::Error {
                                            code: poimen_protocol::ErrorCode::PermissionDenied,
                                            message: "no live writer grant".into(),
                                        },
                                    );
                                }
                            }
                            HolderRequestBody::Resize { rows, cols } => {
                                log.resizes.lock().unwrap().push((rows, cols));
                                reply(&mut conn, req.id, HolderResponseBody::Done);
                            }
                            _ => reply(&mut conn, req.id, HolderResponseBody::Done),
                        }
                    }
                });
            }
        });
    }

    struct FakeEnv {
        dir: PathBuf,
        session: SessionId,
        access: Mutex<HashMap<String, Access>>,
        epoch: AtomicU64,
        log: Arc<HolderLog>,
        revoked: Mutex<Vec<String>>,
        /// When set, the peer's access is taken back right after the next time it is read.
        revoke_after_read: AtomicBool,
    }

    impl Env for FakeEnv {
        fn access(&self, peer: &str, workspace: &str) -> io::Result<Option<Access>> {
            let read = (workspace == "w1")
                .then(|| self.access.lock().unwrap().get(peer).copied())
                .flatten();
            if self.revoke_after_read.swap(false, Ordering::SeqCst) {
                self.access.lock().unwrap().remove(peer);
                self.epoch.fetch_add(1, Ordering::SeqCst);
            }
            Ok(read)
        }
        fn epoch(&self) -> io::Result<u64> {
            Ok(self.epoch.load(Ordering::SeqCst))
        }
        fn running(&self) -> Vec<Whereabouts> {
            let w = |t: &str, ws: &str, tab: &str, pane: &str| Whereabouts {
                target: t.into(),
                workspace: ws.into(),
                tab: tab.into(),
                pane: pane.into(),
            };
            vec![
                w("term-2", "w1", "t1", "p2"),
                w("term-1", "w1", "t1", "p1"),
                w("hidden", "w2", "t3", "p9"),
            ]
        }
        fn resolve(&self, target: &str) -> Option<Target> {
            (target == "term-1").then(|| Target {
                session: self.session,
                dir: self.dir.clone(),
                workspace: "w1".into(),
            })
        }
        fn grant_writer(&self, _: SessionId, peer: &str) -> io::Result<String> {
            let id = format!("peer-{}", &peer[..4]);
            self.log.live.lock().unwrap().push(id.clone());
            Ok(id)
        }
        fn revoke_writer(&self, _: SessionId, grant: &str) {
            self.log.live.lock().unwrap().retain(|g| g != grant);
            self.revoked.lock().unwrap().push(grant.to_owned());
        }
    }

    struct Rig {
        env: Arc<FakeEnv>,
        host: Arc<Host<FakeEnv>>,
        dir: PathBuf,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn rig(access: Option<Access>) -> Rig {
        let dir = std::env::temp_dir().join(format!("poimen-th-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&dir).unwrap();
        let session: SessionId = "s1".parse().unwrap();
        let log = Arc::new(HolderLog::default());
        fake_holder(&dir, session, log.clone());
        let env = Arc::new(FakeEnv {
            dir: dir.clone(),
            session,
            access: Mutex::new(access.map(|a| (PEER.to_string(), a)).into_iter().collect()),
            epoch: AtomicU64::new(1),
            log,
            revoked: Mutex::new(vec![]),
            revoke_after_read: AtomicBool::new(false),
        });
        Rig {
            host: Host::new(env.clone()),
            env,
            dir,
        }
    }

    /// Start a stream: the test is the peer, the host serves the other end.
    fn connect(rig: &Rig) -> UnixStream {
        let (peer, host_end) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let host = rig.host.clone();
        thread::spawn(move || host.serve(PEER, host_end));
        peer
    }

    fn open(mode: Mode) -> ToHost {
        ToHost::Open {
            target: "term-1".into(),
            mode,
            cols: 80,
            rows: 24,
        }
    }

    fn next(s: &mut UnixStream) -> FromHost {
        read_frame(s).expect("the host closed without a message")
    }

    /// Read until the stream says why it ended.
    fn closed_with(s: &mut UnixStream) -> CloseReason {
        loop {
            match read_frame::<_, FromHost>(s) {
                Ok(FromHost::Closed { reason }) => return reason,
                Ok(_) => {}
                Err(e) => panic!("ended without a reason: {e:?}"),
            }
        }
    }

    /// The fake holder registers a subscriber just after it answers the subscribe, so a test that
    /// has already seen the first bytes may still be a moment ahead of it.
    fn subscribers(rig: &Rig, at_least: usize) {
        wait("the holder registered the subscribers", || {
            rig.env.log.push.lock().unwrap().len() >= at_least
        });
    }

    fn push(rig: &Rig, bytes: &[u8]) {
        subscribers(rig, 1);
        let mut subs = rig.env.log.push.lock().unwrap();
        let sub = subs.last_mut().expect("nobody subscribed yet");
        write_frame(
            sub,
            &HolderResponse {
                id: 0,
                body: HolderResponseBody::Output {
                    offset: 0,
                    data: bytes.to_vec(),
                },
            },
        )
        .unwrap();
    }

    fn wait(what: &str, mut ok: impl FnMut() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while !ok() {
            assert!(std::time::Instant::now() < end, "timed out: {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_listing_has_only_the_terminals_of_workspaces_the_peer_may_open() {
        let r = rig(Some(Access::Write));
        let mut s = connect(&r);
        write_frame(&mut s, &ToHost::List {}).unwrap();
        let FromHost::Listing { terminals } = next(&mut s) else {
            panic!("no listing")
        };
        // w2 is not granted: it is not even named. The rest comes in a fixed order.
        let got: Vec<_> = terminals
            .iter()
            .map(|t| (t.target.as_str(), t.access))
            .collect();
        assert_eq!(got, [("term-1", Access::Write), ("term-2", Access::Write)]);
        // The stream ends after the one answer.
        assert!(read_frame::<_, FromHost>(&mut s).is_err());
        // Without any access the answer is an empty list, the same as nothing running.
        let r = rig(None);
        let mut s = connect(&r);
        write_frame(&mut s, &ToHost::List {}).unwrap();
        assert_eq!(next(&mut s), FromHost::Listing { terminals: vec![] });
        assert_eq!(r.host.open_count(PEER), 0);
    }

    #[test]
    fn refusals_say_the_same_for_a_missing_terminal_and_a_missing_grant() {
        let rig = rig(Some(Access::Observe));
        // Asking to type with watch-only access.
        let mut s = connect(&rig);
        write_frame(&mut s, &open(Mode::Write)).unwrap();
        assert_eq!(
            next(&mut s),
            FromHost::Refused {
                reason: Refusal::ReadOnly
            }
        );
        // A terminal that does not exist.
        let mut s = connect(&rig);
        let missing = ToHost::Open {
            target: "nope".into(),
            mode: Mode::Observe,
            cols: 80,
            rows: 24,
        };
        write_frame(&mut s, &missing).unwrap();
        let nothing = next(&mut s);
        assert_eq!(
            nothing,
            FromHost::Refused {
                reason: Refusal::NoAccess
            }
        );
        // A terminal that exists, for a peer with no grant: the very same answer.
        let rig2 = rig_without_access();
        let mut s = connect(&rig2);
        write_frame(&mut s, &open(Mode::Observe)).unwrap();
        assert_eq!(next(&mut s), nothing);
        // Not an open, a bad size, a bad name.
        for bad in [
            ToHost::Close {},
            ToHost::Open {
                target: "term-1".into(),
                mode: Mode::Observe,
                cols: 0,
                rows: 24,
            },
            ToHost::Open {
                target: "../x".into(),
                mode: Mode::Observe,
                cols: 80,
                rows: 24,
            },
        ] {
            let mut s = connect(&rig);
            write_frame(&mut s, &bad).unwrap();
            assert_eq!(
                next(&mut s),
                FromHost::Refused {
                    reason: Refusal::Malformed
                },
                "{bad:?}"
            );
        }
        assert_eq!(rig.host.open_count(PEER), 0);
    }

    fn rig_without_access() -> Rig {
        rig(None)
    }

    #[test]
    fn a_watcher_sees_the_screen_and_the_output_and_can_never_type_or_resize() {
        let rig = rig(Some(Access::Observe));
        let mut s = connect(&rig);
        write_frame(&mut s, &open(Mode::Observe)).unwrap();
        assert_eq!(
            next(&mut s),
            FromHost::Opened {
                mode: Mode::Observe,
                cols: 80,
                rows: 24
            }
        );
        assert_eq!(
            next(&mut s),
            FromHost::Output {
                data: b"$ ".to_vec()
            }
        );
        push(&rig, b"ls\r\n");
        assert_eq!(
            next(&mut s),
            FromHost::Output {
                data: b"ls\r\n".to_vec()
            }
        );
        // Resizing is ignored: the terminal is somebody else's.
        write_frame(
            &mut s,
            &ToHost::Resize {
                cols: 100,
                rows: 30,
            },
        )
        .unwrap();
        thread::sleep(Duration::from_millis(150));
        assert!(rig.env.log.resizes.lock().unwrap().is_empty());
        // Typing is a violation: the stream ends and nothing reached the holder.
        write_frame(
            &mut s,
            &ToHost::Input {
                data: b"rm -rf /\r".to_vec(),
            },
        )
        .unwrap();
        assert_eq!(closed_with(&mut s), CloseReason::Violation);
        assert!(rig.env.log.writes.lock().unwrap().is_empty());
        wait("the slot is given back", || rig.host.open_count(PEER) == 0);
    }

    #[test]
    fn a_writer_types_under_a_grant_of_its_own_and_gives_it_back() {
        let rig = rig(Some(Access::Write));
        let mut s = connect(&rig);
        write_frame(&mut s, &open(Mode::Write)).unwrap();
        assert_eq!(
            next(&mut s),
            FromHost::Opened {
                mode: Mode::Write,
                cols: 80,
                rows: 24
            }
        );
        write_frame(
            &mut s,
            &ToHost::Input {
                data: b"echo hi\r".to_vec(),
            },
        )
        .unwrap();
        write_frame(
            &mut s,
            &ToHost::Resize {
                cols: 100,
                rows: 30,
            },
        )
        .unwrap();
        wait("the holder saw the keys", || {
            !rig.env.log.writes.lock().unwrap().is_empty()
        });
        let writes = rig.env.log.writes.lock().unwrap().clone();
        assert_eq!(
            writes,
            vec![(b"echo hi\r".to_vec(), Some("peer-aaaa".to_string()))]
        );
        wait("the resize", || {
            rig.env.log.resizes.lock().unwrap().as_slice() == [(30, 100)]
        });
        write_frame(&mut s, &ToHost::Close {}).unwrap();
        assert_eq!(closed_with(&mut s), CloseReason::Requested);
        wait("the grant is revoked", || {
            rig.env.revoked.lock().unwrap().len() == 1
        });
        assert!(rig.env.log.live.lock().unwrap().is_empty());
    }

    #[test]
    fn taking_access_back_cuts_the_stream_and_says_which_part() {
        // Typing taken back, watching kept: the stream ends so the peer can open it again to watch.
        let rig = rig(Some(Access::Write));
        let mut s = connect(&rig);
        write_frame(&mut s, &open(Mode::Write)).unwrap();
        assert!(matches!(next(&mut s), FromHost::Opened { .. }));
        rig.env
            .access
            .lock()
            .unwrap()
            .insert(PEER.into(), Access::Observe);
        rig.env.epoch.fetch_add(1, Ordering::SeqCst);
        assert_eq!(closed_with(&mut s), CloseReason::WriteRevoked);
        wait("the grant is revoked", || {
            rig.env.revoked.lock().unwrap().len() == 1
        });

        // Everything taken back, while the terminal is quiet and the peer says nothing.
        let rig = rig_with(Access::Observe);
        let mut s = connect(&rig);
        write_frame(&mut s, &open(Mode::Observe)).unwrap();
        assert!(matches!(next(&mut s), FromHost::Opened { .. }));
        rig.env.access.lock().unwrap().remove(PEER);
        rig.env.epoch.fetch_add(1, Ordering::SeqCst);
        assert_eq!(closed_with(&mut s), CloseReason::AccessRevoked);

        // Keys sent after the grant is gone never reach the terminal, even if the stream has not
        // noticed yet: the holder refuses them.
        let rig = rig_with(Access::Write);
        let mut s = connect(&rig);
        write_frame(&mut s, &open(Mode::Write)).unwrap();
        assert!(matches!(next(&mut s), FromHost::Opened { .. }));
        rig.env.log.live.lock().unwrap().clear();
        write_frame(
            &mut s,
            &ToHost::Input {
                data: b"x".to_vec(),
            },
        )
        .unwrap();
        assert_eq!(closed_with(&mut s), CloseReason::WriteRevoked);
        assert!(rig.env.log.writes.lock().unwrap().is_empty());
    }

    #[test]
    fn access_taken_back_just_after_it_was_read_is_still_noticed() {
        let rig = rig(Some(Access::Observe));
        rig.env.revoke_after_read.store(true, Ordering::SeqCst);
        let mut s = connect(&rig);
        write_frame(&mut s, &open(Mode::Observe)).unwrap();
        // The host read Observe, which was true when it opened, and the world changed right then.
        assert!(matches!(next(&mut s), FromHost::Opened { .. }));
        assert_eq!(closed_with(&mut s), CloseReason::AccessRevoked);
    }

    fn rig_with(access: Access) -> Rig {
        rig(Some(access))
    }

    #[test]
    fn a_peer_holds_a_bounded_number_of_terminals_and_the_program_ending_ends_the_stream() {
        let rig = rig(Some(Access::Observe));
        let mut open_streams = Vec::new();
        for _ in 0..MAX_OPEN_PER_PEER {
            let mut s = connect(&rig);
            write_frame(&mut s, &open(Mode::Observe)).unwrap();
            assert!(matches!(next(&mut s), FromHost::Opened { .. }));
            open_streams.push(s);
        }
        let mut one_more = connect(&rig);
        write_frame(&mut one_more, &open(Mode::Observe)).unwrap();
        assert_eq!(
            next(&mut one_more),
            FromHost::Refused {
                reason: Refusal::TooMany
            }
        );
        // Closing one makes room.
        let mut first = open_streams.remove(0);
        write_frame(&mut first, &ToHost::Close {}).unwrap();
        assert_eq!(closed_with(&mut first), CloseReason::Requested);
        wait("a slot is free", || {
            rig.host.open_count(PEER) < MAX_OPEN_PER_PEER
        });
        // The shell exiting ends the others, with the reason.
        subscribers(&rig, open_streams.len());
        {
            let mut subs = rig.env.log.push.lock().unwrap();
            for sub in subs.iter_mut() {
                let _ = write_frame(
                    sub,
                    &HolderResponse {
                        id: 0,
                        body: HolderResponseBody::Exited {
                            exit: poimen_protocol::ExitInfo::Code(0),
                            drain: None,
                        },
                    },
                );
            }
        }
        for mut s in open_streams {
            assert_eq!(closed_with(&mut s), CloseReason::Exited);
        }
    }
}
