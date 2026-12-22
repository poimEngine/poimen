//! One holder serves one session over a Unix socket (see `docs/protocol/holder.md`).

use crate::access::InputGate;
use crate::process_scope::{ProcessScope, ScopeMode};
use crate::pty::{Pty, Size};
use poimen_domain::session::SessionId;
use poimen_domain::topology::PaneContext;
use poimen_protocol::holder::*;
use poimen_protocol::{
    ErrorCode, ExitInfo, FrameError, MAX_FRAME_LEN, negotiate, read_frame, write_frame,
};
use poimen_vt::{Color as VtColor, Screen as VtScreen};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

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

#[derive(Debug)]
enum Push {
    Output { offset: u64, data: Vec<u8> },
    Exited(ExitInfo),
}

const DEFAULT_SCROLLBACK_LINES: usize = 10_000;

struct State {
    history: crate::history::History,
    ring: Vec<u8>,
    /// Offset of the first byte in `ring`; `ring_start + ring.len()` is the next byte's offset.
    ring_start: u64,
    screen: VtScreen,
    last_input_seq: u64,
    exit: Option<ExitInfo>,
    subscribers: Vec<Sender<Push>>,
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
        let offset = self.next_offset();
        self.history.touch();
        self.screen.feed(data);
        self.ring.extend_from_slice(data);
        if self.ring.len() > RING_BYTES {
            let drop = self.ring.len() - RING_BYTES;
            self.ring.drain(..drop);
            self.ring_start += drop as u64;
        }
        for chunk_start in (0..data.len()).step_by(MAX_CHUNK_BYTES) {
            let chunk = &data[chunk_start..(chunk_start + MAX_CHUNK_BYTES).min(data.len())];
            let msg = || Push::Output {
                offset: offset + chunk_start as u64,
                data: chunk.to_vec(),
            };
            self.subscribers.retain(|s| s.send(msg()).is_ok());
        }
    }
}

struct Shared {
    key: poimen_local::ListenerKey,
    state: Mutex<State>,
    pty: Mutex<Pty>,
    input: Mutex<crate::pty::Input>,
    access: Mutex<InputGate>,
    scope: ProcessScope,
    session: SessionId,
    child_pid: u32,
    stop: AtomicBool,
    shutdown: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn exit_info(e: crate::pty::ExitInfo) -> ExitInfo {
    match e.signal_number {
        Some(sig) => ExitInfo::Signal(sig),
        None => ExitInfo::Code(e.code as i32),
    }
}

fn record_exit(shared: &Shared, exit: ExitInfo) {
    let mut st = lock(&shared.state);
    if st.exit.is_some() {
        return;
    }
    st.exit = Some(exit);
    st.subscribers
        .retain(|s| s.send(Push::Exited(exit)).is_ok());
}

fn write_meta(
    dir: &Path,
    session: SessionId,
    child_pid: u32,
    context: Option<&PaneContext>,
) -> io::Result<()> {
    let mut meta = serde_json::json!({
        "session": session.to_string(),
        "holder_pid": std::process::id(),
        "child_pid": child_pid,
    });
    if let Some(ctx) = context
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
    let tmp = dir.join("meta.json.tmp");
    let final_path = dir.join("meta.json");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(meta.to_string().as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &final_path)?;
    Ok(())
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
    let history = crate::history::History::new(store)?;
    poimen_local::ensure_owned_dir(&cfg.dir, poimen_local::current_uid())?;
    poimen_local::reject_links(&cfg.dir)?;
    let sock = cfg.dir.join("holder.sock");
    // Only the daemon may retire stale sessions. Never unlink a live listener.
    let listener = UnixListener::bind(&sock)?;
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
    let key = poimen_local::ListenerKey::publish(&sock)?;
    listener.set_nonblocking(true)?;

    let (pty, mut reader, input) = match Pty::spawn_with_context_and_env(
        &cfg.program,
        &cfg.args,
        cfg.cwd.as_deref(),
        cfg.size,
        cfg.context.as_ref(),
        &cfg.extra_env,
    ) {
        Ok(spawned) => spawned,
        Err(e) => {
            let _ = fs::remove_file(&sock);
            return Err(e);
        }
    };
    let child_pid = pty.pid();
    let scope = ProcessScope::attach(cfg.session, child_pid, ScopeMode::Auto);
    if let Err(e) = write_meta(&cfg.dir, cfg.session, child_pid, cfg.context.as_ref()) {
        scope.remove_empty_cgroup();
        let _ = fs::remove_file(&sock);
        return Err(e);
    }

    let shared = Arc::new(Shared {
        key,
        state: Mutex::new(State {
            history,
            ring: Vec::new(),
            ring_start: 0,
            screen: VtScreen::new(cfg.size.rows, cfg.size.cols, DEFAULT_SCROLLBACK_LINES),
            last_input_seq: 0,
            exit: None,
            subscribers: Vec::new(),
        }),
        pty: Mutex::new(pty),
        input: Mutex::new(input),
        access: Mutex::new(InputGate::new()),
        scope,
        session: cfg.session,
        child_pid,
        stop: AtomicBool::new(false),
        shutdown: AtomicBool::new(false),
    });

    // Drain the PTY into the ring no matter who is listening, so a slow client never blocks the child.
    let (eof_tx, eof_rx) = mpsc::channel::<()>();
    let s = shared.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => lock(&s.state).append(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = eof_tx.send(());
    });

    let s = shared.clone();
    let accept_thread = thread::spawn(move || {
        while !s.shutdown.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((conn, _)) => {
                    if conn.set_nonblocking(false).is_err() {
                        continue;
                    }
                    let s = s.clone();
                    thread::spawn(move || handle(s, conn));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    // Wait for the child, then let output finish and tell subscribers.
    let mut ended_at: Option<Instant> = None;
    loop {
        thread::sleep(Duration::from_millis(25));
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        if ended_at.is_none() {
            let status = lock(&shared.pty).try_wait()?;
            if let Some(e) = status {
                // Give the reader a moment to reach EOF; a descendant holding the PTY open must not hang us.
                let _ = eof_rx.recv_timeout(Duration::from_millis(500));
                record_exit(&shared, exit_info(e));
                ended_at = Some(Instant::now());
            }
        } else if ended_at.is_some_and(|t| t.elapsed() >= cfg.linger) {
            break;
        }
    }

    shared.shutdown.store(true, Ordering::SeqCst);
    lock(&shared.state).subscribers.clear();
    lock(&shared.state).history.discard_on_exit();
    let _ = accept_thread.join();

    shared.scope.remove_empty_cgroup();
    let _ = fs::remove_file(&sock);
    let _ = fs::remove_file(cfg.dir.join("meta.json"));
    Ok(())
}

fn reply(w: &Mutex<UnixStream>, id: u64, body: HolderResponseBody) -> Result<(), FrameError> {
    write_frame(&mut *lock(w), &HolderResponse { id, body })
}

fn error(code: ErrorCode, message: impl Into<String>) -> HolderResponseBody {
    HolderResponseBody::Error {
        code,
        message: message.into(),
    }
}

fn handle(shared: Arc<Shared>, conn: UnixStream) {
    let Ok(peer_sid) = poimen_local::peer_session(&conn, poimen_local::current_uid()) else {
        return;
    };
    let Ok(mut r) = conn.try_clone() else {
        return;
    };
    let w = Arc::new(Mutex::new(conn));
    let mut greeted = false;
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
                if peer_sid == shared.child_pid =>
            {
                error(
                    ErrorCode::PermissionDenied,
                    "PTY child cannot act as holder owner",
                )
            }
            HolderRequestBody::Status => status(&shared),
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
            } => write_input(&shared, input_seq, &data, grant_id.as_deref()),
            HolderRequestBody::TerminalReply { data } => write_terminal_reply(&shared, &data),
            HolderRequestBody::GrantAccess { grant_id, role } => {
                if lock(&shared.access).grant(grant_id, role) {
                    HolderResponseBody::Done
                } else {
                    error(
                        ErrorCode::PermissionDenied,
                        "grant revoked or role mismatch",
                    )
                }
            }
            HolderRequestBody::RevokeAccess { grant_id } => {
                let _ = lock(&shared.access).revoke(&grant_id);
                HolderResponseBody::Done
            }
            HolderRequestBody::Resize { rows, cols } => {
                let pty = lock(&shared.pty);
                let mut state = lock(&shared.state);
                match state.focus().and_then(|_| pty.resize(Size { rows, cols })) {
                    Ok(()) => {
                        state.screen.resize(rows, cols);
                        HolderResponseBody::Done
                    }
                    Err(e) => error(ErrorCode::Internal, e.to_string()),
                }
            }
            HolderRequestBody::Terminate => {
                terminate_session(&shared);
                let r = reply(&w, id, HolderResponseBody::Done);
                // The loop in `serve` sees the child gone and ends after the linger time; stop now instead.
                shared.stop.store(true, Ordering::SeqCst);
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
            HolderRequestBody::Screen => build_screen_response(&shared, id),
            HolderRequestBody::Subscribe { from } => {
                let (tx, rx) = mpsc::channel();
                // Replay and registration under one lock: no byte is missed or sent twice.
                let ((offset, data), exit) = {
                    let mut st = lock(&shared.state);
                    // A missing archive must not prevent access to the live shell.
                    let _ = st.focus();
                    let replay = match from {
                        Some(f) => {
                            let start = f.clamp(st.ring_start, st.next_offset());
                            (start, st.ring[(start - st.ring_start) as usize..].to_vec())
                        }
                        None => (st.next_offset(), Vec::new()),
                    };
                    let exit = st.exit;
                    if exit.is_none() {
                        st.subscribers.push(tx);
                    }
                    (replay, exit)
                };
                let first_len = data.len().min(MAX_CHUNK_BYTES);
                if reply(
                    &w,
                    id,
                    HolderResponseBody::Snapshot {
                        offset,
                        data: data[..first_len].to_vec(),
                    },
                )
                .is_err()
                {
                    return;
                }
                for pos in (first_len..data.len()).step_by(MAX_CHUNK_BYTES) {
                    let end = (pos + MAX_CHUNK_BYTES).min(data.len());
                    if reply(
                        &w,
                        0,
                        HolderResponseBody::Output {
                            offset: offset + pos as u64,
                            data: data[pos..end].to_vec(),
                        },
                    )
                    .is_err()
                    {
                        return;
                    }
                }
                if let Some(exit) = exit {
                    let _ = reply(&w, 0, HolderResponseBody::Exited { exit });
                    continue;
                }
                let w2 = w.clone();
                thread::spawn(move || {
                    for push in rx {
                        let body = match push {
                            Push::Output { offset, data } => {
                                HolderResponseBody::Output { offset, data }
                            }
                            Push::Exited(exit) => HolderResponseBody::Exited { exit },
                        };
                        if reply(&w2, 0, body).is_err() {
                            return;
                        }
                    }
                });
                continue;
            }
        };
        if reply(&w, id, body).is_err() {
            return;
        }
    }
}

fn map_vt_color(c: VtColor) -> ScreenColor {
    match c {
        VtColor::Default => ScreenColor::Default,
        VtColor::Indexed(index) => ScreenColor::Indexed { index },
        VtColor::Rgb(r, g, b) => ScreenColor::Rgb { r, g, b },
    }
}

fn build_screen_response(shared: &Shared, id: u64) -> HolderResponseBody {
    let (snap, output_offset) = {
        let st = lock(&shared.state);
        (st.screen.snapshot(), st.next_offset())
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
    let body = HolderResponseBody::Screen {
        screen: screen.clone(),
    };
    let fits = serde_json::to_vec(&HolderResponse { id, body })
        .map(|v| v.len() <= MAX_FRAME_LEN)
        .unwrap_or(false);
    if !fits {
        // Pathological rainbow screen exceeds MAX_FRAME_LEN: fall back to plain runs per row so
        // the frame always fits without dropping text.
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
    HolderResponseBody::Screen { screen }
}

fn status(shared: &Shared) -> HolderResponseBody {
    let size = match lock(&shared.pty).size() {
        Ok(s) => s,
        Err(e) => return error(ErrorCode::Internal, e.to_string()),
    };
    let (output_offset, last_input_seq, exit, scrollback_bytes, history) = {
        let st = lock(&shared.state);
        (
            st.next_offset(),
            st.last_input_seq,
            st.exit,
            st.screen
                .estimated_scrollback_bytes()
                .saturating_add(st.ring.len() as u64),
            st.history.info(&st.screen),
        )
    };
    let tel = shared.scope.telemetry(scrollback_bytes);
    HolderResponseBody::Status {
        status: HolderStatus {
            history: Some(Box::new(history)),
            child_pid: shared.child_pid,
            rows: size.rows,
            cols: size.cols,
            output_offset,
            last_input_seq,
            exit,
            rss_bytes: tel.rss_bytes,
            cgroup_memory_bytes: tel.cgroup_memory_bytes,
            scrollback_bytes: Some(tel.scrollback_bytes),
            descendant_count: Some(tel.descendant_count),
            cleanup_capability: Some(tel.capability),
        },
    }
}

fn write_input(
    shared: &Shared,
    input_seq: u64,
    data: &[u8],
    grant_id: Option<&str>,
) -> HolderResponseBody {
    if input_seq == 0 {
        return error(ErrorCode::InvalidRequest, "input_seq must be at least 1");
    }
    if grant_id.is_some()
        && let Err(rej) = lock(&shared.access).check_write(grant_id)
    {
        return error(ErrorCode::PermissionDenied, rej.to_string());
    }
    // Serialize writers via `input` without holding `state` across the PTY write, so output draining cannot deadlock.
    let mut input = lock(&shared.input);
    // Re-check live grant immediately before committing to the PTY so a revocation while queued
    // cancels uncommitted input cleanly.
    if grant_id.is_some()
        && let Err(rej) = lock(&shared.access).check_write(grant_id)
    {
        return error(ErrorCode::PermissionDenied, rej.to_string());
    }
    {
        let st = lock(&shared.state);
        if input_seq <= st.last_input_seq {
            return HolderResponseBody::Duplicate;
        }
        if st.exit.is_some() {
            return error(ErrorCode::InvalidState, "the child has ended");
        }
    }
    match input.write_all(data).and_then(|_| input.flush()) {
        Ok(()) => {
            let mut state = lock(&shared.state);
            state.history.touch();
            state.last_input_seq = input_seq;
            HolderResponseBody::Done
        }
        Err(e) => error(ErrorCode::Internal, e.to_string()),
    }
}

/// Separate internal path for terminal-generated replies (e.g. DSR/DA), never blocked by writer revocation.
fn write_terminal_reply(shared: &Shared, data: &[u8]) -> HolderResponseBody {
    if data.is_empty() {
        return HolderResponseBody::Done;
    }
    let mut input = lock(&shared.input);
    if lock(&shared.state).exit.is_some() {
        return error(ErrorCode::InvalidState, "the child has ended");
    }
    match input.write_all(data).and_then(|_| input.flush()) {
        Ok(()) => HolderResponseBody::Done,
        Err(e) => error(ErrorCode::Internal, e.to_string()),
    }
}

/// Terminate only the processes attributable to this session's `ProcessScope` and reap the direct child.
fn terminate_session(shared: &Shared) {
    let (_outcome, exit) = shared.scope.cleanup(&shared.pty, Duration::from_secs(2));
    if let Some(e) = exit {
        record_exit(shared, exit_info(e));
    }
}
