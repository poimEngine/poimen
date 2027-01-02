//! One holder serves one session over a Unix socket (see `docs/protocol/holder.md`).

mod cleanup;
mod frames;
mod identity;
mod input;
mod subscription;
use crate::process_scope::{ProcessScope, ScopeMode};
use crate::pty::{Input, Pty, Readiness, Size};
use poimen_domain::session::SessionId;
use poimen_domain::topology::PaneContext;
use poimen_protocol::holder::*;
use poimen_protocol::{
    ErrorCode, ExitInfo, FrameError, MAX_FRAME_LEN, negotiate, read_frame, write_frame,
};
use poimen_vt::{Color as VtColor, Screen as VtScreen};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use subscription::{Mailbox, Subscription};

pub struct Config {
    pub session: SessionId,
    /// The session directory. Created `0700` if missing; the socket and `meta.json` go here.
    pub dir: PathBuf,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub size: Size,
    /// How long to keep answering after the child ended, so the daemon can read its exit status.
    pub linger: Duration,
    /// Authoritative `POIMEN_*` topology context injected into the child PTY and recorded in `meta.json`.
    pub context: Option<PaneContext>,
    /// Optional non-authoritative environment variables (e.g. `POIMEN_ROLE`, `POIMEN_SKILLS_DIR`).
    pub extra_env: BTreeMap<String, String>,
}

const DEFAULT_SCROLLBACK_LINES: usize = 10_000;

struct State {
    output_revision: u64,
    waiters: usize,
    history: crate::history::History,
    ring: Vec<u8>,
    /// Offset of the first byte in `ring`; `ring_start + ring.len()` is the next byte's offset.
    ring_start: u64,
    screen: VtScreen,
    exit: Option<ExitInfo>,
    drain: Option<DrainInfo>,
    subscribers: Vec<Arc<Mailbox>>,
    activity: crate::activity::HolderActivityTracker,
}

impl State {
    fn focus(&mut self) -> io::Result<()> {
        self.history.focus(&mut self.screen)
    }

    fn reclaim(&mut self, generation: u64, revision: u64, action: HistoryAction) -> io::Result<()> {
        if self.exit.is_some() {
            return Err(io::Error::other("session ended"));
        }
        self.history
            .reclaim(&mut self.screen, generation, revision, action)
    }

    fn next_offset(&self) -> u64 {
        self.ring_start + self.ring.len() as u64
    }

    fn append(&mut self, data: &[u8]) {
        self.history.touch();
        self.screen.feed(data);
        self.keep(data);
        self.activity.observe_bytes(data);
        let now = Instant::now();
        if self.activity.should_sample_screen(now) {
            let lines: Vec<String> = self
                .screen
                .snapshot_at(0)
                .lines
                .iter()
                .map(|r| r.plain_text())
                .collect();
            self.activity.observe_screen(&lines, now);
        }
        for subscriber in &self.subscribers {
            subscriber.push(data);
        }
    }

    fn keep(&mut self, data: &[u8]) {
        self.ring.extend_from_slice(data);
        if self.ring.len() > RING_BYTES {
            let drop = self.ring.len() - RING_BYTES;
            self.ring.drain(..drop);
            self.ring_start += drop as u64;
        }
    }
}

struct Shared {
    output_changed: Condvar,
    key: poimen_local::ListenerKey,
    identity: identity::Identity,
    state: Mutex<State>,
    pty: Mutex<Pty>,
    /// Present when the session has no terminal.
    frames: Option<frames::Frames>,
    input: input::Ingress,
    scope: ProcessScope,
    session: SessionId,
    child_pid: u32,
    dir: PathBuf,
    cleanup: Mutex<cleanup::Stop>,
    stop: AtomicBool,
    shutdown: AtomicBool,
    /// Bytes of session output read so far (not the stderr log), to count what arrives after the exit.
    read_bytes: AtomicU64,
}

/// How long the holder waits for the terminal to close after the child exits.
const DRAIN_DEADLINE: Duration = Duration::from_millis(500);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn exit_info(e: crate::pty::ExitInfo) -> ExitInfo {
    match e.signal_number {
        Some(sig) => ExitInfo::Signal(sig),
        None => ExitInfo::Code(e.code as i32),
    }
}

fn record_exit(shared: &Shared, exit: ExitInfo, drain: Option<DrainInfo>) {
    let mut st = lock(&shared.state);
    if st.exit.is_some() {
        return;
    }
    st.exit = Some(exit);
    st.drain = drain;
    st.output_revision += 1;
    shared.output_changed.notify_all();
    shared.input.close();
    for subscriber in &st.subscribers {
        subscriber.exit(exit, drain);
    }
}

fn write_meta(
    file: &mut poimen_local::RuntimeFile,
    cfg: &Config,
    child_pid: u32,
) -> io::Result<()> {
    let mut meta = serde_json::json!({
        "session": cfg.session.to_string(),
        "holder_pid": std::process::id(),
        "child_pid": child_pid,
    });
    if let Some(ctx) = &cfg.context
        && let Some(obj) = meta.as_object_mut()
    {
        obj.insert("machine".into(), serde_json::json!(ctx.machine.to_string()));
        obj.insert(
            "workspace".into(),
            serde_json::json!(ctx.workspace.to_string()),
        );
        obj.insert("tab".into(), serde_json::json!(ctx.tab.to_string()));
        obj.insert("pane".into(), serde_json::json!(ctx.pane.to_string()));
    }
    file.publish_new(cfg.dir.join("meta.json"), meta.to_string().as_bytes())
}

fn rollback_start(shared: &Shared, error: io::Error) -> io::Error {
    shared.shutdown.store(true, Ordering::SeqCst);
    shared.input.close();
    let (outcome, exit) = shared.scope.cleanup(&shared.pty, Duration::from_secs(2));
    if exit.is_none() || !outcome.surviving_pids.is_empty() {
        return io::Error::new(
            error.kind(),
            format!(
                "{error}; startup cleanup incomplete (survivors={}, child_exit={})",
                outcome.surviving_pids.len(),
                exit.is_some()
            ),
        );
    }
    error
}

/// Run the holder until the session ends. Returns after the child exited and the linger time passed,
/// or after a `terminate` request.
pub fn serve(cfg: Config) -> io::Result<()> {
    serve_with_history(cfg, None)
}

pub fn serve_with_history(
    cfg: Config,
    store: Option<Box<dyn poimen_local::history::HistoryStore>>,
) -> io::Result<()> {
    serve_with_publisher(cfg, store, None, write_meta)
}

/// Run an agent on pipes instead of a PTY and keep what it sends in `journal`,
/// a private directory outside the runtime directory, which is often in memory.
pub fn serve_frames(cfg: Config, journal: &std::path::Path) -> io::Result<()> {
    serve_frames_with_budget(cfg, journal, None)
}

pub fn serve_frames_with_budget(
    cfg: Config,
    journal: &std::path::Path,
    buffer_bytes: Option<u64>,
) -> io::Result<()> {
    serve_with_publisher(cfg, None, Some((journal, buffer_bytes)), write_meta)
}

/// Read until the end, a shutdown or, once `ended`, until nothing is left.
/// Why a reader stopped: the terminal closed, someone still holds it open, or reading failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PumpEnd {
    Closed,
    HeldOpen,
    Failed,
}

fn pump(
    shared: &Shared,
    mut reader: impl Read,
    readiness: &Readiness,
    ended: impl Fn() -> bool,
    mut sink: impl FnMut(&[u8]),
) -> PumpEnd {
    let mut buf = [0u8; 8192];
    loop {
        // Look first: output written just before the exit is then still read.
        let last = ended();
        match reader.read(&mut buf) {
            Ok(0) => return PumpEnd::Closed,
            Ok(n) => sink(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // No byte now, yet the terminal is open: a descendant may still hold it.
                if last || shared.shutdown.load(Ordering::Acquire) {
                    return PumpEnd::HeldOpen;
                }
                if readiness.wait(libc::POLLIN).is_err() {
                    return PumpEnd::Failed;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Linux reports a PTY whose last writer closed as EIO: that is the end of output.
            Err(e) if e.raw_os_error() == Some(libc::EIO) => return PumpEnd::Closed,
            Err(_) => return PumpEnd::Failed,
        }
    }
}

/// The drain outcome once the child has exited: the reader's own end, or held open when it did
/// not end within the deadline.
fn drain_info(end: Result<PumpEnd, mpsc::RecvTimeoutError>, bytes_after_exit: u64) -> DrainInfo {
    let outcome = match end {
        Ok(PumpEnd::Closed) => DrainOutcome::Complete,
        Ok(PumpEnd::HeldOpen) | Err(mpsc::RecvTimeoutError::Timeout) => DrainOutcome::HeldOpen,
        Ok(PumpEnd::Failed) | Err(mpsc::RecvTimeoutError::Disconnected) => DrainOutcome::Error,
    };
    DrainInfo {
        outcome,
        bytes_after_exit,
    }
}

fn serve_with_publisher(
    cfg: Config,
    store: Option<Box<dyn poimen_local::history::HistoryStore>>,
    journal: Option<(&std::path::Path, Option<u64>)>,
    publish: impl FnOnce(&mut poimen_local::RuntimeFile, &Config, u32) -> io::Result<()>,
) -> io::Result<()> {
    if fit_geometry(cfg.size.rows, cfg.size.cols) != (cfg.size.rows, cfg.size.cols) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid initial terminal geometry",
        ));
    }
    let history = crate::history::History::new(store)?;
    poimen_local::ensure_owned_dir(&cfg.dir, poimen_local::current_uid())?;
    poimen_local::reject_links(&cfg.dir)?;
    let identity = identity::Identity::publish(&cfg.dir)?;
    let sock = cfg.dir.join("holder.sock");
    // Only the daemon may retire stale sessions. Never unlink a live listener.
    let (listener, _socket) = poimen_local::SocketPath::bind(sock.clone())?;
    let (key, _auth) = poimen_local::ListenerKey::publish_scoped(&sock)?;
    if cfg.dir.join("meta.json").try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "session metadata already exists",
        ));
    }
    let mut metadata = poimen_local::RuntimeFile::create(cfg.dir.join("meta.json.tmp"))?;

    // Keep double-forked descendants attached to this holder's lineage so
    // `setsid()` + reparenting cannot escape pane/holder confinement.
    #[cfg(target_os = "linux")]
    unsafe {
        let _ = libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }

    let frames = journal
        .map(|(dir, bytes)| frames::Frames::create(dir, bytes))
        .transpose()?;
    // Reader, writer and, without a terminal, the agent's own log.
    let (pty, reader, input, log): (Pty, Box<dyn Read + Send>, Input, _) = if frames.is_some() {
        let (pty, pipes) = Pty::spawn_piped(
            &cfg.program,
            &cfg.args,
            cfg.cwd.as_deref(),
            cfg.context.as_ref(),
            &cfg.extra_env,
        )?;
        let ready = (|| {
            Ok::<_, io::Error>((
                Readiness::of(pipes.stdout.as_fd())?,
                Readiness::of(pipes.stdin.as_fd())?,
                Readiness::of(pipes.stderr.as_fd())?,
            ))
        })();
        (
            pty,
            Box::new(pipes.stdout),
            Box::new(pipes.stdin),
            Some((pipes.stderr, ready)),
        )
    } else {
        let (pty, reader, input) = Pty::spawn_with_context_and_env(
            &cfg.program,
            &cfg.args,
            cfg.cwd.as_deref(),
            cfg.size,
            cfg.context.as_ref(),
            &cfg.extra_env,
        )?;
        (pty, reader, input, None)
    };
    let child_pid = pty.pid();
    let scope = ProcessScope::attach(cfg.session, child_pid, ScopeMode::Auto);

    let shared = Arc::new(Shared {
        output_changed: Condvar::new(),
        key,
        identity,
        state: Mutex::new(State {
            output_revision: 0,
            waiters: 0,
            history,
            ring: Vec::new(),
            ring_start: 0,
            screen: VtScreen::new(cfg.size.rows, cfg.size.cols, DEFAULT_SCROLLBACK_LINES),
            exit: None,
            drain: None,
            subscribers: Vec::new(),
            activity: crate::activity::HolderActivityTracker::new(),
        }),
        pty: Mutex::new(pty),
        frames,
        input: input::Ingress::default(),
        scope,
        session: cfg.session,
        child_pid,
        dir: cfg.dir.clone(),
        cleanup: Mutex::default(),
        stop: AtomicBool::new(false),
        shutdown: AtomicBool::new(false),
        read_bytes: AtomicU64::new(0),
    });

    // Until the listener is serving, this function owns rollback of the
    // freshly attached scope. A late daemon probe timeout is a different case.
    let abort = |error| rollback_start(&shared, error);
    let (readable, writable, log) = match log {
        Some((stderr, ready)) => {
            let (stdout, stdin, log) = ready.map_err(abort)?;
            (Arc::new(stdout), Arc::new(stdin), Some((stderr, log)))
        }
        None => {
            let both = Arc::new(lock(&shared.pty).nonblocking().map_err(abort)?);
            (both.clone(), both, None)
        }
    };
    let writer = input::start(shared.clone(), input, writable).map_err(abort)?;
    // Drain the PTY into the ring no matter who is listening, so a slow client never blocks the child.
    let (eof_tx, eof_rx) = mpsc::channel::<PumpEnd>();
    let s = shared.clone();
    thread::Builder::new()
        .spawn(move || {
            let ended = || lock(&s.state).exit.is_some();
            let end = match &s.frames {
                Some(frames) => {
                    let end = pump(&s, reader, &readable, ended, |data| {
                        s.read_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                        frames.append(&s, data)
                    });
                    frames.close();
                    end
                }
                None => pump(
                    &s,
                    reader,
                    &readable,
                    || false,
                    |data| {
                        s.read_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                        let mut state = lock(&s.state);
                        state.append(data);
                        state.output_revision += 1;
                        s.output_changed.notify_all();
                    },
                ),
            };
            let _ = eof_tx.send(end);
        })
        .map_err(abort)?;

    // Its last bytes are available as a snapshot. It is never read as frames.
    if let Some((stderr, readiness)) = log {
        let s = shared.clone();
        thread::Builder::new()
            .spawn(move || {
                let ended = || lock(&s.state).exit.is_some();
                let _ = pump(&s, stderr, &readiness, ended, |data| {
                    lock(&s.state).keep(data)
                });
            })
            .map_err(abort)?;
    }

    publish(&mut metadata, &cfg, child_pid).map_err(abort)?;
    let s = shared.clone();
    let accept_thread = thread::Builder::new()
        .spawn(move || {
            while !s.shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        if conn.set_nonblocking(false).is_err() {
                            continue;
                        }
                        let s = s.clone();
                        let _ = thread::Builder::new().spawn(move || handle(s, conn));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        poimen_local::wait_client(&listener, Duration::from_millis(10));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
        .map_err(abort)?;

    // Wait for the child, then let output finish and tell subscribers.
    let mut ended_at: Option<Instant> = None;
    loop {
        thread::sleep(Duration::from_millis(25));
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        // An explicit stop owns the child exit until its whole scope is clear.
        let cleanup = lock(&shared.cleanup);
        if cleanup.started() {
            continue;
        }
        if ended_at.is_none() {
            let status = lock(&shared.pty).try_wait()?;
            if let Some(e) = status {
                // Give the reader a moment to reach EOF; a descendant holding the PTY open must not hang us.
                let seen = shared.read_bytes.load(Ordering::Relaxed);
                let end = eof_rx.recv_timeout(DRAIN_DEADLINE);
                let after = shared.read_bytes.load(Ordering::Relaxed) - seen;
                record_exit(&shared, exit_info(e), Some(drain_info(end, after)));
                ended_at = Some(Instant::now());
            }
        } else if shared.frames.as_ref().is_some_and(|f| !f.drained()) {
            // The daemon may be down. Only this process has the last frames.
            ended_at = Some(Instant::now());
        } else if ended_at.is_some_and(|t| t.elapsed() >= cfg.linger) {
            break;
        }
    }

    shared.shutdown.store(true, Ordering::SeqCst);
    shared.input.close();
    let _ = writer.join();
    lock(&shared.state).subscribers.clear();
    lock(&shared.state).history.discard_on_exit();
    let _ = accept_thread.join();

    shared.scope.remove_empty_cgroup();
    Ok(())
}

fn reply(w: &Mutex<UnixStream>, id: u64, body: HolderResponseBody) -> Result<(), FrameError> {
    let mut socket = lock(w);
    if matches!(body, HolderResponseBody::HelloOk { .. }) {
        return write_frame(
            &mut *socket,
            &poimen_protocol::HelloResponse {
                capabilities: vec![WAIT_REVISION.into()],
                response: HolderResponse { id, body },
            },
        );
    }
    match write_frame(&mut *socket, &HolderResponse { id, body }) {
        Err(FrameError::TooLarge(_)) => write_frame(
            &mut *socket,
            &HolderResponse {
                id,
                body: error(ErrorCode::FrameTooLarge, "response exceeds frame budget"),
            },
        ),
        other => other,
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> HolderResponseBody {
    HolderResponseBody::Error {
        code,
        message: message.into(),
    }
}

fn handle(shared: Arc<Shared>, conn: UnixStream) {
    let Ok(confined) = poimen_local::peer_lineage(&conn, poimen_local::current_uid())
        .and_then(|lineage| shared.identity.confined(&lineage, shared.child_pid))
    else {
        return;
    };
    let Ok(mut r) = conn.try_clone() else {
        return;
    };
    if conn
        .set_write_timeout(Some(Duration::from_millis(500)))
        .is_err()
    {
        return;
    }
    let w = Arc::new(Mutex::new(conn));
    let mut subscription = None;
    let mut greeted = false;
    let mut draft = frames::Draft::default();
    loop {
        let envelope: poimen_local::Envelope<HolderRequest> = match read_frame(&mut r) {
            Ok(r) => r,
            Err(FrameError::Json(e)) => {
                let _ = reply(&w, 0, error(ErrorCode::InvalidRequest, e.to_string()));
                continue;
            }
            Err(FrameError::TooLarge(_)) => {
                let _ = reply(
                    &w,
                    0,
                    error(ErrorCode::FrameTooLarge, "frame over the limit; closing"),
                );
                return;
            }
            Err(_) => return,
        };
        let authenticated = shared.key.accepts(&envelope);
        let req = envelope.request;
        let id = req.id;
        let body = match req.body {
            HolderRequestBody::Hello { versions, session } => match negotiate(&versions) {
                None => error(
                    ErrorCode::UnsupportedVersion,
                    "this holder speaks version 1",
                ),
                Some(_) if session != shared.session => error(
                    ErrorCode::UnknownSession,
                    format!("this holder serves {}, not {session}", shared.session),
                ),
                Some(_) if !authenticated => {
                    greeted = false;
                    error(
                        ErrorCode::PermissionDenied,
                        "missing or invalid holder credential",
                    )
                }
                Some(version) => {
                    greeted = true;
                    HolderResponseBody::HelloOk {
                        version,
                        child_pid: shared.child_pid,
                    }
                }
            },
            _ if !greeted => error(ErrorCode::HandshakeRequired, "send hello first"),
            HolderRequestBody::GrantAccess { .. }
            | HolderRequestBody::RevokeAccess { .. }
            | HolderRequestBody::ReclaimHistory { .. }
            | HolderRequestBody::RestoreHistory
            | HolderRequestBody::TerminalReply { .. }
            | HolderRequestBody::Write { grant_id: None, .. }
            | HolderRequestBody::Terminate
            | HolderRequestBody::Resize { .. }
                if confined =>
            {
                error(
                    ErrorCode::PermissionDenied,
                    "PTY child cannot act as holder owner",
                )
            }
            HolderRequestBody::ReadFrame { .. }
            | HolderRequestBody::ConfirmFrames { .. }
            | HolderRequestBody::WriteFrame { .. }
            | HolderRequestBody::FrameStatus
            | HolderRequestBody::Snapshot
                if confined
                    && (shared.frames.is_some()
                        || !matches!(req.body, HolderRequestBody::Snapshot)) =>
            {
                error(
                    ErrorCode::PermissionDenied,
                    "a managed process cannot read or answer an agent's messages",
                )
            }
            HolderRequestBody::Write { .. }
            | HolderRequestBody::TerminalReply { .. }
            | HolderRequestBody::GrantAccess { .. }
            | HolderRequestBody::Resize { .. }
            | HolderRequestBody::Screen
            | HolderRequestBody::ScreenAt { .. }
            | HolderRequestBody::FindHistory { .. }
            | HolderRequestBody::Subscribe { .. }
            | HolderRequestBody::ReclaimHistory { .. }
            | HolderRequestBody::RestoreHistory
                if shared.frames.is_some() =>
            {
                error(ErrorCode::InvalidState, "the session has no terminal")
            }
            HolderRequestBody::Status => status(&shared),
            HolderRequestBody::FrameStatus => with_frames(&shared, |f| f.status()),
            HolderRequestBody::ConfirmFrames { seq } => with_frames(&shared, |f| f.confirm(seq)),
            HolderRequestBody::ReadFrame {
                seq,
                offset,
                wait_ms,
            } => with_frames(&shared, |f| f.read(&r, seq, offset, wait_ms)),
            HolderRequestBody::WriteFrame {
                input_seq,
                offset,
                data,
                last,
            } => with_frames(&shared, |_| {
                draft.add(&shared, input_seq, offset, data, last)
            }),
            HolderRequestBody::ReclaimHistory {
                generation,
                revision,
                action,
            } => match lock(&shared.state).reclaim(generation, revision, action) {
                Ok(()) => HolderResponseBody::Done,
                Err(e) => error(ErrorCode::InvalidState, e.to_string()),
            },
            HolderRequestBody::RestoreHistory => match lock(&shared.state).focus() {
                Ok(()) => HolderResponseBody::Done,
                Err(e) => error(ErrorCode::InvalidState, e.to_string()),
            },
            HolderRequestBody::Write {
                input_seq,
                data,
                grant_id,
            } => {
                let result = shared.input.submit(Some(input_seq), data, grant_id);
                if matches!(result, HolderResponseBody::Done) {
                    let mut st = lock(&shared.state);
                    st.history.touch();
                    st.activity.on_user_input();
                }
                result
            }
            HolderRequestBody::TerminalReply { data } => shared.input.submit(None, data, None),
            HolderRequestBody::GrantAccess { ref grant_id, .. }
            | HolderRequestBody::RevokeAccess { ref grant_id }
                if grant_id.len() > 256 =>
            {
                error(ErrorCode::InvalidRequest, "grant ID exceeds 256 bytes")
            }
            HolderRequestBody::GrantAccess { grant_id, role } => {
                if shared.input.grant(grant_id, role) {
                    HolderResponseBody::Done
                } else {
                    error(
                        ErrorCode::PermissionDenied,
                        "grant revoked or role mismatch",
                    )
                }
            }
            HolderRequestBody::RevokeAccess { grant_id } => {
                shared.input.revoke(&grant_id);
                HolderResponseBody::Done
            }
            HolderRequestBody::Resize { rows, cols }
                if fit_geometry(rows, cols) != (rows, cols) =>
            {
                error(ErrorCode::InvalidRequest, "invalid terminal geometry")
            }
            HolderRequestBody::Resize { rows, cols } => {
                let pty = lock(&shared.pty);
                let mut state = lock(&shared.state);
                match state.focus().and_then(|_| pty.resize(Size { rows, cols })) {
                    Ok(()) => {
                        state.screen.resize(rows, cols);
                        state.output_revision += 1;
                        shared.output_changed.notify_all();
                        HolderResponseBody::Done
                    }
                    Err(e) => error(ErrorCode::Internal, e.to_string()),
                }
            }
            HolderRequestBody::Terminate => {
                let result = cleanup::terminate(&shared);
                let complete = matches!(result, HolderResponseBody::Done);
                let r = reply(&w, id, result);
                if complete {
                    shared.stop.store(true, Ordering::SeqCst);
                }
                if r.is_err() {
                    return;
                }
                continue;
            }
            HolderRequestBody::Snapshot => {
                let st = lock(&shared.state);
                let skip = st.ring.len().saturating_sub(MAX_CHUNK_BYTES);
                HolderResponseBody::Snapshot {
                    offset: st.ring_start + skip as u64,
                    data: st.ring[skip..].to_vec(),
                }
            }
            HolderRequestBody::WaitRevision { after, timeout_ms } => {
                wait_revision(&shared, &r, after, timeout_ms)
            }
            HolderRequestBody::Screen => build_screen_response(&shared, id, None),
            HolderRequestBody::ScreenAt { scroll } => {
                build_screen_response(&shared, id, Some(scroll))
            }
            HolderRequestBody::FindHistory { pattern, max } => {
                let st = lock(&shared.state);
                match st.screen.find(&pattern, max as usize) {
                    Ok(lines) => HolderResponseBody::HistoryMatches {
                        lines,
                        history_lines: st.screen.scrollback_lines() as u32,
                    },
                    Err(e) => error(ErrorCode::InvalidRequest, format!("invalid pattern: {e}")),
                }
            }
            HolderRequestBody::Subscribe { from } => {
                // Join the previous stream before a new snapshot can be written.
                drop(subscription.take());
                match Subscription::open(&shared, &w, id, from) {
                    Ok(next) => subscription = next,
                    Err(_) => return,
                }
                continue;
            }
        };
        let sent = match body {
            HolderResponseBody::HelloOk { .. } if shared.frames.is_some() => write_frame(
                &mut *lock(&w),
                &poimen_protocol::HelloResponse {
                    capabilities: vec![WAIT_REVISION.into(), FRAMES.into()],
                    response: HolderResponse { id, body },
                },
            ),
            body => reply(&w, id, body),
        };
        if sent.is_err() {
            return;
        }
    }
}

fn with_frames(
    shared: &Shared,
    act: impl FnOnce(&frames::Frames) -> HolderResponseBody,
) -> HolderResponseBody {
    match &shared.frames {
        Some(frames) => act(frames),
        None => error(ErrorCode::InvalidState, "the session has a terminal"),
    }
}

/// The revision and the predicate are protected by the same mutex as
/// screen and ring updates. No worker, output subscription or frame queue
/// is allocated for a waiter. A disconnected peer is retired within 100 ms.
fn wait_revision(
    shared: &Shared,
    conn: &UnixStream,
    after: Option<u64>,
    timeout_ms: u32,
) -> HolderResponseBody {
    if timeout_ms > MAX_REVISION_WAIT_MS {
        return error(ErrorCode::InvalidRequest, "revision wait too long");
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
    let mut state = lock(&shared.state);
    if state.waiters >= 64 {
        return error(ErrorCode::ResourceCapacity, "too many revision waits");
    }
    state.waiters += 1;
    while Some(state.output_revision) == after && state.exit.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || poimen_local::disconnected(conn).unwrap_or(true) {
            break;
        }
        let (next, _) = shared
            .output_changed
            .wait_timeout(state, left.min(Duration::from_millis(100)))
            .unwrap_or_else(|e| e.into_inner());
        state = next;
    }
    state.waiters -= 1;
    HolderResponseBody::Revision {
        revision: state.output_revision,
        exited: state.exit.is_some(),
    }
}

fn map_vt_color(c: VtColor) -> ScreenColor {
    match c {
        VtColor::Default => ScreenColor::Default,
        VtColor::Indexed(index) => ScreenColor::Indexed { index },
        VtColor::Rgb(r, g, b) => ScreenColor::Rgb { r, g, b },
    }
}

/// `scroll: None` answers `screen`; `Some(n)` answers `history` from `n` lines up.
fn build_screen_response(shared: &Shared, id: u64, scroll: Option<u32>) -> HolderResponseBody {
    let (snap, output_offset, history_lines) = {
        let st = lock(&shared.state);
        let (rows, cols) = st.screen.size();
        if fit_geometry(rows, cols) != (rows, cols) {
            return error(ErrorCode::InvalidState, "invalid screen geometry");
        }
        let history_lines = st.screen.scrollback_lines();
        let snap = st.screen.snapshot_at(scroll.unwrap_or(0) as usize);
        (snap, st.next_offset(), history_lines)
    };
    let wrap = |screen: ScreenSnapshot| match scroll {
        None => HolderResponseBody::Screen { screen },
        Some(n) => HolderResponseBody::History {
            screen,
            scroll: n.min(history_lines as u32),
            history_lines: history_lines as u32,
        },
    };
    let lines: Vec<ScreenRow> = snap
        .lines
        .iter()
        .map(|row| ScreenRow {
            runs: row
                .runs
                .iter()
                .map(|r| ScreenRun {
                    text: r.text.clone(),
                    fg: map_vt_color(r.style.fg),
                    bg: map_vt_color(r.style.bg),
                    flags: r.style.flags,
                })
                .collect(),
        })
        .collect();
    let mut screen = ScreenSnapshot {
        seq: snap.seq,
        output_offset,
        rows: snap.rows,
        cols: snap.cols,
        cursor_row: snap.cursor_row,
        cursor_col: snap.cursor_col,
        cursor_visible: snap.cursor_visible,
        alt_screen: snap.alt_screen,
        mouse_reporting: snap.mouse_reporting,
        mouse_sgr: snap.mouse_sgr,
        lines,
    };
    let body = wrap(screen.clone());
    let fits = serde_json::to_vec(&HolderResponse { id, body })
        .map(|v| v.len() <= MAX_FRAME_LEN)
        .unwrap_or(false);
    if !fits {
        // Preserve the text, strip styling first. If even the plain screen
        // is too large, reply() returns a typed error on the same connection.
        screen.lines = snap
            .lines
            .iter()
            .map(|row| {
                let text = row.plain_text();
                let runs = if text.is_empty() {
                    Vec::new()
                } else {
                    vec![ScreenRun {
                        text,
                        fg: ScreenColor::Default,
                        bg: ScreenColor::Default,
                        flags: 0,
                    }]
                };
                ScreenRow { runs }
            })
            .collect();
    }
    wrap(screen)
}

fn status(shared: &Shared) -> HolderResponseBody {
    let size = match lock(&shared.pty).size() {
        Ok(s) => s,
        Err(_) if shared.frames.is_some() => Size { rows: 0, cols: 0 },
        Err(e) => return error(ErrorCode::Internal, e.to_string()),
    };
    let (output_offset, last_input_seq, exit, drain, scrollback_bytes, history, activity) = {
        let mut st = lock(&shared.state);
        let now = Instant::now();
        let activity = if shared.frames.is_none() {
            let lines: Vec<String> = st
                .screen
                .snapshot_at(0)
                .lines
                .iter()
                .map(|r| r.plain_text())
                .collect();
            let exit = st.exit;
            st.activity.evaluate(exit, Some(&lines), now)
        } else {
            let exit = st.exit;
            st.activity.evaluate(exit, None, now)
        };
        (
            st.next_offset(),
            shared.input.last_seq(),
            st.exit,
            st.drain,
            st.screen
                .estimated_scrollback_bytes()
                .saturating_add(st.ring.len() as u64),
            st.history.info(&st.screen),
            Some(activity),
        )
    };
    let tel = shared.scope.telemetry(scrollback_bytes);
    HolderResponseBody::Status {
        status: HolderStatus {
            // Without it no policy tries to compact a terminal that is not there.
            history: shared.frames.is_none().then(|| Box::new(history)),
            child_pid: shared.child_pid,
            rows: size.rows,
            cols: size.cols,
            output_offset,
            last_input_seq,
            exit,
            drain,
            rss_bytes: tel.rss_bytes,
            cgroup_memory_bytes: tel.cgroup_memory_bytes,
            scrollback_bytes: Some(tel.scrollback_bytes),
            descendant_count: Some(tel.descendant_count),
            cleanup_capability: Some(tel.capability),
            activity,
        },
    }
}

#[cfg(test)]
#[test]
fn metadata_collision_after_spawn_reaps_the_child_and_preserves_the_new_file() {
    use std::fs;
    let dir = std::env::temp_dir().join(format!("ph-late-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let cfg = Config {
        session: SessionId::new(1),
        dir: dir.clone(),
        program: "sleep".into(),
        args: vec!["10".into()],
        cwd: None,
        size: Size { rows: 24, cols: 80 },
        linger: Duration::ZERO,
        context: None,
        extra_env: Default::default(),
    };
    let mut child = None;
    let path = dir.join("meta.json");
    let result = serve_with_publisher(cfg, None, None, |file, cfg, pid| {
        child = Some(pid);
        fs::write(&path, "other")?;
        write_meta(file, cfg, pid)
    });
    let pid = child.expect("must reach post-spawn publication");
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    // SAFETY: waitpid with WNOHANG and no status output probes only this child.
    let wait = unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(wait, -1);
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert_eq!(fs::read(&path).unwrap(), b"other");
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[cfg(test)]
#[test]
fn the_drain_outcome_follows_how_the_reader_ended() {
    use mpsc::RecvTimeoutError::{Disconnected, Timeout};
    let outcome = |end| drain_info(end, 7).outcome;
    assert_eq!(outcome(Ok(PumpEnd::Closed)), DrainOutcome::Complete);
    assert_eq!(outcome(Ok(PumpEnd::HeldOpen)), DrainOutcome::HeldOpen);
    // No end before the deadline: something still holds the terminal.
    assert_eq!(outcome(Err(Timeout)), DrainOutcome::HeldOpen);
    assert_eq!(outcome(Ok(PumpEnd::Failed)), DrainOutcome::Error);
    assert_eq!(outcome(Err(Disconnected)), DrainOutcome::Error);
    assert_eq!(drain_info(Ok(PumpEnd::Closed), 7).bytes_after_exit, 7);
}
