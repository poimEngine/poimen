//! Runtime backend connecting the interactive TUI to the per-user daemon and active holders.

use crate::activity::{ActivityTracker, AgentActivity, pane_has_pending_wait};
use crate::commands::{PaletteCommand, RenameLevel, parse_command};
use crate::event_loop::{FrameScheduler, IDLE_TIMER_INTERVAL, UiWakeup, WakeResult, WakeupSender};
use crate::focus::{Action, FocusMode, InputRouter};
use crate::git_changes::{
    ChangesLoader, ChangesRequest, collect_worktree_changes, commit_worktree, flatten_change_items,
    next_hunk_line, prev_hunk_line,
};
use crate::layout::close::ClosePrompt;
use crate::layout::dialog;
use crate::layout::{
    FleetView, HistoryView, HitAction, LayoutMetrics, MachineOverlayRow, OverlayMode,
    RoleOverlayRow, SessionNames, SessionSummary, SkillOverlayRow, ViewState, render_with_layout,
};
use crate::mouse::encode_pty_mouse;
use crate::network::{self, Effect, Screen, Tab, Update};
use crate::selection::{CellPos, PaneSelection};
use crate::split::{PaneLayout, SplitAxis};
use crate::workspace_tree::{Directory, TreeRow, build_tab_bar};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use poimen_config::{
    Config, Current, MachinePresence, PermissionCeiling, RoleResourceTier, RoleSpec, config_root,
    create_skill_file, is_command_on_path, load_skill_catalog, mutate_role_skill_in_toml,
    mutate_skills_list_in_toml, probe_machine_presence, project_skills_dir,
    resolve_vendor_for_role, upsert_role_in_toml, user_file, user_skills_dir, validate_slug,
};
use poimen_daemon::{current_uid, query_status, read_meta, session_dir, socket_path};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{PaneId, TabId, WorkspaceId};
use poimen_local::write_request;
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody, ScreenSnapshot,
};
use poimen_protocol::v2::Uuid;
use poimen_protocol::{
    AgentInfo, FrameError, MessageKindInfo, Request, RequestBody, Response, ResponseBody,
    StateInfo, WaitInfo, read_frame,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Stdout};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

struct DaemonConn {
    stream: UnixStream,
    next_id: u64,
    pending_directory: Option<Directory>,
    /// When any client last looked at each session (#71), from the latest list.
    seen: BTreeMap<SessionId, u64>,
    /// Background canonical activity last reported by each session's holder via the daemon (#642).
    reported_activity: BTreeMap<SessionId, poimen_protocol::SessionActivity>,
    coordination: bool,
    close_empty: bool,
}

impl DaemonConn {
    fn connect_or_spawn(runtime_dir: &Path, poimen_exe: &Path) -> Result<Self, String> {
        let sock = socket_path(runtime_dir);
        if UnixStream::connect(&sock).is_err() {
            spawn_daemon_detached(poimen_exe, runtime_dir)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while UnixStream::connect(&sock).is_err() {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "daemon did not start listening at {}",
                        sock.display()
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
        Self::connect(&sock)
    }

    fn connect(sock: &Path) -> Result<Self, String> {
        let stream = UnixStream::connect(sock)
            .map_err(|e| format!("cannot connect to daemon at {}: {e}", sock.display()))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        let mut conn = Self {
            stream,
            next_id: 1,
            pending_directory: None,
            seen: BTreeMap::new(),
            reported_activity: BTreeMap::new(),
            coordination: false,
            close_empty: false,
        };
        match conn.call(RequestBody::Hello { versions: vec![1] })? {
            ResponseBody::HelloOk { version: 1 } => Ok(conn),
            other => Err(format!("daemon handshake failed: {other:?}")),
        }
    }

    fn call(&mut self, body: RequestBody) -> Result<ResponseBody, String> {
        poimen_protocol::collect_pages(body, |request| self.call_page(request))
    }

    fn call_page(&mut self, body: RequestBody) -> Result<ResponseBody, String> {
        let id = self.next_id;
        self.next_id += 1;
        let hello = matches!(body, RequestBody::Hello { .. });
        if matches!(body, RequestBody::CreateAgent { .. }) && !self.coordination {
            return Err("agent coordination requires an updated daemon".into());
        }
        write_request(&mut self.stream, &Request { id, body })
            .map_err(|e| format!("daemon write failed: {e:?}"))?;
        let res: Response = if hello {
            let greeting: poimen_protocol::HelloResponse =
                read_frame(&mut self.stream).map_err(|e| format!("daemon read failed: {e:?}"))?;
            self.close_empty = greeting
                .capabilities
                .iter()
                .any(|c| c == poimen_protocol::CLOSE_EMPTY);
            self.coordination = greeting
                .capabilities
                .iter()
                .any(|c| c == poimen_protocol::coordination::COORDINATION);
            greeting.response
        } else {
            read_frame(&mut self.stream).map_err(|e| format!("daemon read failed: {e:?}"))?
        };
        if res.id != id {
            return Err("daemon response id mismatch".into());
        }
        Ok(res.body)
    }
}

fn spawn_daemon_detached(poimen_exe: &Path, runtime_dir: &Path) -> Result<(), String> {
    let mut args = vec![
        "--runtime-dir".to_string(),
        runtime_dir.display().to_string(),
        "daemon".to_string(),
    ];
    if poimen_config::safe_mode() {
        args.insert(0, "--safe-mode".to_string());
    }
    let mut setsid = Command::new("setsid");
    setsid
        .arg(poimen_exe)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match setsid.spawn() {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut cmd = Command::new(poimen_exe);
            cmd.args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            cmd.spawn()
                .map(|_| ())
                .map_err(|e| format!("failed to launch poimen daemon: {e}"))
        }
        Err(e) => Err(format!("failed to launch poimen daemon via setsid: {e}")),
    }
}

enum HolderSignal {
    Dirty,
    Disconnected,
    Exited,
}

/// Active connection to one session's holder: one control socket for Screen/Write/Resize and
/// one lightweight subscriber socket that pushes `Dirty` notifications on live PTY output.
struct ActiveHolder {
    ctrl: UnixStream,
    next_req_id: u64,
    next_input_seq: u64,
    last_size: (u16, u16),
    last_memory_bytes: Option<u64>,
    supports_history: bool,
    sub_socket: UnixStream,
    signals: Receiver<HolderSignal>,
}

impl ActiveHolder {
    fn connect(
        runtime_dir: &Path,
        session: SessionId,
        wakeup: Option<WakeupSender>,
    ) -> Result<Self, String> {
        let sock_path = session_dir(runtime_dir, session).join("holder.sock");
        let mut ctrl = UnixStream::connect(&sock_path)
            .map_err(|e| format!("cannot connect to holder {session}: {e}"))?;
        ctrl.set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        ctrl.set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;

        holder_hello(&mut ctrl, session)?;
        let status = match holder_call(&mut ctrl, 2, HolderRequestBody::Status)? {
            HolderResponseBody::Status { status } => status,
            other => return Err(format!("unexpected holder status: {other:?}")),
        };

        let mut sub_read = UnixStream::connect(&sock_path)
            .map_err(|e| format!("cannot subscribe to holder {session}: {e}"))?;
        sub_read
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        holder_hello(&mut sub_read, session)?;
        match holder_call(
            &mut sub_read,
            2,
            HolderRequestBody::Subscribe { from: None },
        )? {
            HolderResponseBody::Snapshot { .. } => {}
            HolderResponseBody::Error { message, .. } => return Err(message),
            _ => return Err("missing initial holder snapshot".to_string()),
        }
        sub_read.set_read_timeout(None).map_err(|e| e.to_string())?;

        let sub_socket = sub_read
            .try_clone()
            .map_err(|e| format!("clone subscribe socket: {e}"))?;
        // One pending repaint covers every output chunk up to the next Screen.
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            loop {
                match read_frame::<_, HolderResponse>(&mut sub_read) {
                    Ok(HolderResponse {
                        body: HolderResponseBody::Output { .. },
                        ..
                    }) => match tx.try_send(HolderSignal::Dirty) {
                        Ok(()) | Err(mpsc::TrySendError::Full(_)) => {
                            if let Some(w) = &wakeup {
                                w.wake();
                            }
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                    },
                    Ok(HolderResponse {
                        body: HolderResponseBody::Exited { .. },
                        ..
                    }) => {
                        let _ = tx.send(HolderSignal::Exited);
                        if let Some(w) = &wakeup {
                            w.wake();
                        }
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        let _ = tx.send(HolderSignal::Disconnected);
                        if let Some(w) = &wakeup {
                            w.wake();
                        }
                        break;
                    }
                }
            }
        });

        let last_memory_bytes = status.cgroup_memory_bytes.or(status.rss_bytes);
        Ok(Self {
            ctrl,
            next_req_id: 10,
            next_input_seq: status.last_input_seq + 1,
            last_size: (status.rows, status.cols),
            last_memory_bytes,
            supports_history: status.history.is_some(),
            sub_socket,
            signals: rx,
        })
    }

    fn refresh_memory_bytes(&mut self) -> Option<u64> {
        let id = self.next_req_id;
        self.next_req_id += 1;
        if let Ok(HolderResponseBody::Status { status }) =
            holder_call(&mut self.ctrl, id, HolderRequestBody::Status)
        {
            self.last_memory_bytes = status.cgroup_memory_bytes.or(status.rss_bytes);
        }
        self.last_memory_bytes
    }

    fn restore_history(&mut self) -> Result<(), String> {
        if !self.supports_history {
            return Ok(());
        }
        let id = self.next_req_id;
        self.next_req_id += 1;
        match holder_call(&mut self.ctrl, id, HolderRequestBody::RestoreHistory)? {
            HolderResponseBody::Error {
                code: poimen_protocol::ErrorCode::InvalidRequest,
                ..
            }
            | HolderResponseBody::Done => Ok(()),
            HolderResponseBody::Error { message, .. } => Err(message),
            other => Err(format!("unexpected history reply: {other:?}")),
        }
    }

    fn fetch_screen(&mut self) -> Result<ScreenSnapshot, String> {
        let id = self.next_req_id;
        self.next_req_id += 1;
        match holder_call(&mut self.ctrl, id, HolderRequestBody::Screen)? {
            HolderResponseBody::Screen { screen } => Ok(screen),
            other => Err(format!("unexpected screen reply: {other:?}")),
        }
    }

    /// The screen `scroll` lines up, with the clamped scroll and the history size.
    fn fetch_history(&mut self, scroll: u32) -> Result<(ScreenSnapshot, u32, u32), String> {
        let id = self.next_req_id;
        self.next_req_id += 1;
        match holder_call(&mut self.ctrl, id, HolderRequestBody::ScreenAt { scroll })? {
            HolderResponseBody::History {
                screen,
                scroll,
                history_lines,
            } => Ok((screen, scroll, history_lines)),
            HolderResponseBody::Error {
                code: poimen_protocol::ErrorCode::InvalidRequest,
                ..
            } => Err(NO_HISTORY.to_string()),
            HolderResponseBody::Error { message, .. } => Err(message),
            other => Err(format!("unexpected history reply: {other:?}")),
        }
    }

    fn find_history(&mut self, pattern: &str) -> Result<(Vec<i32>, u32), String> {
        let id = self.next_req_id;
        self.next_req_id += 1;
        let body = HolderRequestBody::FindHistory {
            pattern: pattern.to_string(),
            max: HISTORY_MATCHES,
        };
        match holder_call(&mut self.ctrl, id, body)? {
            HolderResponseBody::HistoryMatches {
                lines,
                history_lines,
            } => Ok((lines, history_lines)),
            HolderResponseBody::Error {
                code: poimen_protocol::ErrorCode::InvalidRequest,
                message,
            } if message.starts_with("invalid pattern") => Err(message),
            HolderResponseBody::Error {
                code: poimen_protocol::ErrorCode::InvalidRequest,
                ..
            } => Err(NO_HISTORY.to_string()),
            HolderResponseBody::Error { message, .. } => Err(message),
            other => Err(format!("unexpected search reply: {other:?}")),
        }
    }

    fn write_input(&mut self, data: Vec<u8>) -> Result<(), String> {
        let id = self.next_req_id;
        self.next_req_id += 1;
        let seq = self.next_input_seq;
        self.next_input_seq += 1;
        match holder_call(
            &mut self.ctrl,
            id,
            HolderRequestBody::Write {
                input_seq: seq,
                data,
                grant_id: None,
            },
        )? {
            HolderResponseBody::Done | HolderResponseBody::Duplicate => Ok(()),
            HolderResponseBody::Error { code, message } => {
                Err(format!("write failed ({code:?}): {message}"))
            }
            other => Err(format!("unexpected write reply: {other:?}")),
        }
    }

    fn resize_if_needed(&mut self, rows: u16, cols: u16) -> Result<bool, String> {
        let (rows, cols) = poimen_protocol::holder::fit_geometry(rows, cols);
        if self.last_size == (rows, cols) {
            return Ok(false);
        }
        let id = self.next_req_id;
        self.next_req_id += 1;
        match holder_call(&mut self.ctrl, id, HolderRequestBody::Resize { rows, cols })? {
            HolderResponseBody::Done => {
                self.last_size = (rows, cols);
                Ok(true)
            }
            other => Err(format!("resize failed: {other:?}")),
        }
    }
}

impl Drop for ActiveHolder {
    fn drop(&mut self) {
        let _ = self.sub_socket.shutdown(Shutdown::Both);
    }
}

fn holder_hello(stream: &mut UnixStream, session: SessionId) -> Result<(), String> {
    match holder_call(
        stream,
        1,
        HolderRequestBody::Hello {
            versions: vec![1],
            session,
        },
    )? {
        HolderResponseBody::HelloOk { version: 1, .. } => Ok(()),
        other => Err(format!("holder hello failed: {other:?}")),
    }
}

/// Sessions started before #461 run a holder that cannot read its history.
const NO_HISTORY: &str = "this pane cannot show its history; restart the session to enable it";
const HISTORY_MATCHES: u16 = 1000;

/// Fetch what the pane shows: its history view when one is open, otherwise the live screen.
/// An open history view moves up with new output, so the lines on screen stay put.
fn refresh_screen(
    h: &mut ActiveHolder,
    sid: SessionId,
    state: &mut ViewState,
) -> Result<(), String> {
    let Some(view) = state.history.as_mut().filter(|v| v.sid == sid) else {
        state.screens.insert(sid, h.fetch_screen()?);
        return Ok(());
    };
    let (mut screen, mut scroll, mut lines) = h.fetch_history(view.scroll)?;
    // Hold the view still, even at the bottom: `G` is how to follow live output again.
    if view.history_lines > 0 && lines > view.history_lines {
        (screen, scroll, lines) = h.fetch_history(view.scroll + (lines - view.history_lines))?;
    }
    view.scroll = scroll;
    view.history_lines = lines;
    // Show the current match in reverse video.
    let top = lines.saturating_sub(scroll);
    if let Some(&line) = view.current.and_then(|i| view.matches.get(i))
        && let Some(row) = line
            .checked_sub(top)
            .and_then(|r| screen.lines.get_mut(r as usize))
    {
        for run in &mut row.runs {
            run.flags |= poimen_protocol::holder::SCREEN_FLAG_INVERSE;
        }
    }
    state.screens.insert(sid, screen);
    Ok(())
}

/// Open the history view on the focused pane unless it already is open there.
fn open_history(
    state: &mut ViewState,
    holders: &BTreeMap<SessionId, ActiveHolder>,
) -> Result<SessionId, String> {
    let sid = state.panes.focused().ok_or("no focused pane")?;
    if state.history.as_ref().is_some_and(|v| v.sid == sid) {
        return Ok(sid);
    }
    if !holders.contains_key(&sid) {
        return Err("the focused pane is not connected".to_string());
    }
    if state.screens.get(&sid).is_some_and(|s| s.alt_screen) {
        return Err("a full-screen program (vim, less, htop) keeps no history here".to_string());
    }
    state.history = Some(HistoryView::new(sid));
    Ok(sid)
}

fn holder_call(
    stream: &mut UnixStream,
    id: u64,
    body: HolderRequestBody,
) -> Result<HolderResponseBody, String> {
    write_request(stream, &HolderRequest { id, body })
        .map_err(|e| format!("holder write failed: {e:?}"))?;
    match read_frame::<_, HolderResponse>(stream) {
        Ok(res) => Ok(res.body),
        Err(FrameError::Closed) => Err("holder closed connection".to_string()),
        Err(e) => Err(format!("holder read failed: {e:?}")),
    }
}

/// Non-blocking heuristic for terminals known to support the Kitty keyboard enhancement
/// protocol (`CSI > 1 u` / `CSI < u`). Avoids synchronous CSI queries that can stall inside
/// headless/E2E PTY harnesses (#639).
fn supports_kitty_keyboard_env() -> bool {
    if std::env::var("POIMEN_NO_KITTY_KEYBOARD")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return false;
    }
    if std::env::var_os("KITTY_WINDOW_ID").is_some_and(|v| !v.is_empty())
        || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("WEZTERM_EXECUTABLE").is_some_and(|v| !v.is_empty())
    {
        return true;
    }
    if let Ok(tp) = std::env::var("TERM_PROGRAM") {
        let low = tp.to_ascii_lowercase();
        if matches!(
            low.as_str(),
            "ghostty" | "wezterm" | "iterm.app" | "rio" | "alacritty" | "kitty" | "foot"
        ) {
            return true;
        }
    }
    if let Ok(term) = std::env::var("TERM") {
        let low = term.to_ascii_lowercase();
        if low.contains("kitty")
            || low.contains("ghostty")
            || low.contains("foot")
            || low.contains("wezterm")
            || low.contains("alacritty")
        {
            return true;
        }
    }
    false
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    mouse_enabled: bool,
    /// Whether pasted text comes whole instead of as keys. Only the chat uses it.
    paste: bool,
    /// Whether Kitty keyboard enhancement (`DISAMBIGUATE_ESCAPE_CODES`) is currently pushed (#639).
    keyboard_enhanced: bool,
}

impl TerminalGuard {
    fn enter(mouse_enabled: bool) -> Result<Self, String> {
        enable_raw_mode().map_err(|e| format!("enable raw mode: {e}"))?;
        let mut stdout = io::stdout();
        if let Err(e) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(format!("enter alternate screen: {e}"));
        }
        if mouse_enabled && let Err(e) = execute!(stdout, EnableMouseCapture) {
            let _ = execute!(stdout, LeaveAlternateScreen);
            let _ = disable_raw_mode();
            return Err(format!("enable mouse capture: {e}"));
        }
        let keyboard_enhanced = if supports_kitty_keyboard_env() {
            execute!(
                stdout,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        } else {
            false
        };
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(e) => {
                if keyboard_enhanced {
                    let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
                }
                if mouse_enabled {
                    let _ = execute!(io::stdout(), DisableMouseCapture);
                }
                let _ = disable_raw_mode();
                let _ = execute!(io::stdout(), LeaveAlternateScreen);
                return Err(format!("init terminal: {e}"));
            }
        };
        Ok(Self {
            terminal,
            mouse_enabled,
            paste: false,
            keyboard_enhanced,
        })
    }

    /// Give OpenSSH the operator's terminal for host keys, passwords and
    /// resizing. The mesh proxy also needs the operator's daemon access.
    fn run_ssh(self, mut command: Command) -> Result<(Self, String), String> {
        let mouse = self.mouse_enabled;
        drop(self);
        let status = command.status();
        let guard = Self::enter(mouse)?;
        let message = match status {
            Ok(s) if s.success() => "SSH session ended.".into(),
            Ok(s) => format!("SSH ended with {s}. Check terminal output."),
            Err(e) => format!("Cannot start SSH: {e}"),
        };
        Ok((guard, message))
    }

    fn set_paste(&mut self, whole: bool) {
        if self.paste == whole {
            return;
        }
        let backend = self.terminal.backend_mut();
        let ok = if whole {
            execute!(backend, EnableBracketedPaste).is_ok()
        } else {
            execute!(backend, DisableBracketedPaste).is_ok()
        };
        if ok {
            self.paste = whole;
        }
    }

    fn set_mouse_enabled(&mut self, enabled: bool) {
        if self.mouse_enabled == enabled {
            return;
        }
        let ok = if enabled {
            execute!(self.terminal.backend_mut(), EnableMouseCapture).is_ok()
        } else {
            execute!(self.terminal.backend_mut(), DisableMouseCapture).is_ok()
        };
        if ok {
            self.mouse_enabled = enabled;
        }
    }

    /// Suspend the TUI cleanly, open `$VISUAL`/`$EDITOR`/`vi` on a private `0600` temp file,
    /// read back the edited text, and restore the TUI terminal state (#556, #557).
    fn edit_in_external_editor(&mut self, initial: &str, suffix: &str) -> Result<String, String> {
        use std::os::unix::fs::OpenOptionsExt;
        let tmp_dir = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = tmp_dir.join(format!(
            "poimen-edit-{}-{nanos}-{suffix}",
            std::process::id()
        ));
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| format!("create editor temp file: {e}"))?;
            use std::io::Write;
            f.write_all(initial.as_bytes())
                .map_err(|e| format!("write editor temp file: {e}"))?;
        }
        let editor = std::env::var("VISUAL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("EDITOR")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| "vi".into());
        let parts: Vec<&str> = editor.split_whitespace().collect();
        let (prog, args) = parts
            .split_first()
            .map(|(p, a)| (*p, a))
            .unwrap_or(("vi", &[]));

        let had_paste = self.paste;
        let had_mouse = self.mouse_enabled;
        let had_keyboard = self.keyboard_enhanced;
        self.set_paste(false);
        if had_keyboard {
            let _ = execute!(self.terminal.backend_mut(), PopKeyboardEnhancementFlags);
            self.keyboard_enhanced = false;
        }
        if had_mouse {
            let _ = execute!(self.terminal.backend_mut(), DisableMouseCapture);
        }
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();

        let status = std::process::Command::new(prog)
            .args(args)
            .arg(&path)
            .status();

        let _ = enable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), EnterAlternateScreen);
        if had_mouse {
            let _ = execute!(self.terminal.backend_mut(), EnableMouseCapture);
        }
        if had_keyboard {
            self.keyboard_enhanced = execute!(
                self.terminal.backend_mut(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok();
        }
        if had_paste {
            self.set_paste(true);
        }
        let _ = self.terminal.clear();

        let result = match status {
            Ok(s) if s.success() => {
                std::fs::read_to_string(&path).map_err(|e| format!("read edited file: {e}"))
            }
            Ok(s) => Err(format!("editor exited with status {s}")),
            Err(e) => Err(format!("failed to launch {prog}: {e}")),
        };
        let _ = std::fs::remove_file(&path);
        result
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.set_paste(false);
        if self.keyboard_enhanced {
            let _ = execute!(self.terminal.backend_mut(), PopKeyboardEnhancementFlags);
            self.keyboard_enhanced = false;
        }
        if self.mouse_enabled {
            let _ = execute!(self.terminal.backend_mut(), DisableMouseCapture);
        }
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sh".to_string())
}

enum MetaCommand {
    SyncGen(u64),
    MarkSeen(SessionId),
    Shutdown,
}

struct MetaSnapshot {
    generation: u64,
    sessions: Vec<SessionSummary>,
    directory: Option<Directory>,
    seen: BTreeMap<SessionId, u64>,
    reported_activity: BTreeMap<SessionId, poimen_protocol::SessionActivity>,
    waits: Vec<WaitInfo>,
}

/// Runs periodic daemon metadata refreshes (`load_sessions`, `read_proc_table`, `load_waits`,
/// `MarkSeen`) on a dedicated background thread so the UI render loop never stalls on socket or
/// `/proc` I/O (#641).
struct MetaPoller {
    cmd_tx: mpsc::Sender<MetaCommand>,
    snap_rx: Receiver<MetaSnapshot>,
    generation: u64,
}

impl MetaPoller {
    fn spawn(runtime_dir: PathBuf, wakeup: WakeupSender) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<MetaCommand>();
        let (snap_tx, snap_rx) = mpsc::channel::<MetaSnapshot>();
        let _ = thread::Builder::new()
            .name("poimen-tui-meta".into())
            .spawn(move || {
                let sock = socket_path(&runtime_dir);
                let mut bg_daemon: Option<DaemonConn> = DaemonConn::connect(&sock).ok();
                let mut cached_sessions: Vec<SessionSummary> = Vec::new();
                let mut current_gen: u64 = 0;
                let mut next_poll = Instant::now() + IDLE_TIMER_INTERVAL;

                loop {
                    let wait = next_poll.saturating_duration_since(Instant::now());
                    match cmd_rx.recv_timeout(wait) {
                        Ok(MetaCommand::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                            break;
                        }
                        Ok(MetaCommand::SyncGen(generation)) => {
                            current_gen = current_gen.max(generation);
                            continue;
                        }
                        Ok(MetaCommand::MarkSeen(session)) => {
                            if bg_daemon.is_none() {
                                bg_daemon = DaemonConn::connect(&sock).ok();
                            }
                            if let Some(conn) = bg_daemon.as_mut()
                                && conn.call(RequestBody::MarkSeen { session }).is_err()
                            {
                                bg_daemon = None;
                            }
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }

                    // Drain any commands queued right before we start polling so `current_gen`
                    // reflects the latest local UI mutation.
                    let mut stop = false;
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            MetaCommand::Shutdown => {
                                stop = true;
                                break;
                            }
                            MetaCommand::SyncGen(generation) => {
                                current_gen = current_gen.max(generation);
                            }
                            MetaCommand::MarkSeen(session) => {
                                if bg_daemon.is_none() {
                                    bg_daemon = DaemonConn::connect(&sock).ok();
                                }
                                if let Some(conn) = bg_daemon.as_mut()
                                    && conn.call(RequestBody::MarkSeen { session }).is_err()
                                {
                                    bg_daemon = None;
                                }
                            }
                        }
                    }
                    if stop {
                        break;
                    }

                    next_poll = Instant::now() + IDLE_TIMER_INTERVAL;
                    if bg_daemon.is_none() {
                        bg_daemon = DaemonConn::connect(&sock).ok();
                    }
                    let Some(conn) = bg_daemon.as_mut() else {
                        continue;
                    };
                    match load_sessions(conn, &runtime_dir, &cached_sessions) {
                        Ok(sessions) => {
                            let waits = load_waits(conn, &sessions);
                            let directory = conn.pending_directory.take();
                            let seen = conn.seen.clone();
                            let reported_activity = conn.reported_activity.clone();
                            cached_sessions = sessions.clone();
                            if snap_tx
                                .send(MetaSnapshot {
                                    generation: current_gen,
                                    sessions,
                                    directory,
                                    seen,
                                    reported_activity,
                                    waits,
                                })
                                .is_err()
                            {
                                break;
                            }
                            wakeup.wake();
                        }
                        Err(_) => {
                            bg_daemon = None;
                        }
                    }
                }
            });
        Self {
            cmd_tx,
            snap_rx,
            generation: 0,
        }
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let _ = self.cmd_tx.send(MetaCommand::SyncGen(self.generation));
    }

    fn mark_seen(&self, session: SessionId) {
        let _ = self.cmd_tx.send(MetaCommand::MarkSeen(session));
    }

    fn try_recv(&self) -> Option<MetaSnapshot> {
        self.snap_rx.try_recv().ok()
    }
}

impl Drop for MetaPoller {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(MetaCommand::Shutdown);
    }
}

fn host_label() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_string())
}

fn load_sessions(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    previous: &[SessionSummary],
) -> Result<Vec<SessionSummary>, String> {
    let prev_map: BTreeMap<SessionId, (Option<u64>, AgentActivity)> = previous
        .iter()
        .map(|s| (s.id, (s.memory_bytes, s.activity)))
        .collect();

    let agents: Vec<AgentInfo> = match daemon.call(RequestBody::ListAgents { workspace: None }) {
        Ok(ResponseBody::Agents { agents }) => agents,
        _ => Vec::new(),
    };
    let agent_by_session: BTreeMap<SessionId, &AgentInfo> =
        agents.iter().map(|a| (a.session, a)).collect();

    let proc_table = crate::marks::read_proc_table();
    let labels: BTreeMap<String, String> = match daemon.call(RequestBody::ListLabels) {
        Ok(ResponseBody::Labels { labels }) => labels,
        _ => BTreeMap::new(),
    };

    if let Ok(ResponseBody::Topology { entries, .. }) =
        daemon.call(RequestBody::ListTopology { cursor: None })
    {
        daemon.pending_directory = Some(
            entries
                .into_iter()
                .map(|node| {
                    let key = node
                        .tab
                        .map_or_else(|| node.workspace.to_string(), |t| t.to_string());
                    (node, labels.get(&key).cloned())
                })
                .collect(),
        );
    }
    match daemon.call(RequestBody::List)? {
        ResponseBody::Sessions { sessions } => Ok({
            daemon.seen = sessions
                .iter()
                .filter_map(|s| Some((s.id, s.seen_at_ms?)))
                .collect();
            daemon.reported_activity = sessions
                .iter()
                .filter_map(|s| Some((s.id, s.activity?)))
                .collect();
            sessions
                .into_iter()
                .filter(|s| {
                    matches!(
                        s.state,
                        StateInfo::Running | StateInfo::Starting | StateInfo::Stopping
                    )
                })
                .map(|s| {
                    let child_pid = if matches!(s.state, StateInfo::Starting) {
                        None
                    } else {
                        read_meta(&session_dir(runtime_dir, s.id))
                            .ok()
                            .map(|m| m.child_pid)
                    };
                    let (workspace, tab, pane_id) = match s.topology {
                        Some(t) => (Some(t.workspace), Some(t.tab), Some(t.pane.to_string())),
                        None => (None, None, None),
                    };
                    let initial_activity = s
                        .activity
                        .map(AgentActivity::from)
                        .unwrap_or(AgentActivity::UnknownStale);
                    let (memory_bytes, activity) = prev_map
                        .get(&s.id)
                        .copied()
                        .unwrap_or((None, initial_activity));
                    let agent = agent_by_session.get(&s.id).copied();
                    let names = SessionNames {
                        workspace: workspace.and_then(|w| labels.get(&w.to_string()).cloned()),
                        tab: tab.and_then(|t| labels.get(&t.to_string()).cloned()),
                        pane: pane_id.as_ref().and_then(|p| labels.get(p).cloned()),
                    };
                    let mark = match agent.and_then(|a| a.provider.as_deref()) {
                        Some(p) => Some(crate::marks::provider_mark(p)),
                        None => child_pid
                            .and_then(|pid| crate::marks::foreground_mark(pid, &proc_table)),
                    };
                    SessionSummary {
                        id: s.id,
                        state: s.state,
                        attached_clients: s.attached_clients,
                        child_pid,
                        workspace,
                        tab,
                        pane_id,
                        memory_bytes,
                        agent_name: agent.map(|a| a.name.clone()),
                        agent_role: agent.and_then(|a| a.role.clone()),
                        agent_provider: agent.and_then(|a| a.provider.clone()),
                        activity,
                        names,
                        mark,
                    }
                })
                .collect()
        }),
        other => Err(format!("unexpected list reply: {other:?}")),
    }
}

/// The other machines of the network, or why there are none to show. Never an error dialog: the
/// Hosts modal always opens, with a line saying what to do.
fn load_fleet(daemon: &mut DaemonConn) -> FleetView {
    match daemon.call(RequestBody::MeshFleet) {
        Ok(ResponseBody::MeshFleet { rows }) if rows.is_empty() => FleetView {
            rows,
            note: Some("No peers. Open Network to create, join or pair (poimen mesh).".into()),
        },
        Ok(ResponseBody::MeshFleet { rows }) => FleetView { rows, note: None },
        Ok(ResponseBody::Error { message, .. }) => FleetView {
            rows: Vec::new(),
            note: Some(message),
        },
        Ok(_) | Err(_) => FleetView {
            rows: Vec::new(),
            note: Some("the daemon does not report the network".into()),
        },
    }
}

/// The machines waiting for a person to let them in; empty when the link is off.
fn load_pending(daemon: &mut DaemonConn) -> Vec<poimen_protocol::PendingJoinInfo> {
    match daemon.call(RequestBody::MeshPending) {
        Ok(ResponseBody::MeshPending { rows }) => rows,
        _ => Vec::new(),
    }
}

/// Best-effort non-blocking write to the local OS clipboard (`pbcopy`, `wl-copy`, `xclip`/`xsel`)
/// so copying works even in terminals that disable OSC 52 (#640).
fn spawn_local_clipboard_copy(text: String) {
    if std::env::var("POIMEN_NO_SYSTEM_CLIPBOARD")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return;
    }
    let candidate: Option<(&'static str, &'static [&'static str])> = if cfg!(target_os = "macos") {
        Some(("pbcopy", &[]))
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        && is_command_on_path("wl-copy")
    {
        Some(("wl-copy", &[]))
    } else if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        if is_command_on_path("xclip") {
            Some(("xclip", &["-selection", "clipboard"]))
        } else if is_command_on_path("xsel") {
            Some(("xsel", &["--clipboard", "--input"]))
        } else {
            None
        }
    } else {
        None
    };
    let Some((prog, args)) = candidate else {
        return;
    };
    let _ = thread::Builder::new()
        .name("poimen-clipboard".into())
        .spawn(move || {
            use std::io::Write;
            if let Ok(mut child) = Command::new(prog)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                let _ = child.wait();
            }
        });
}

fn copy_to_terminal(output: &mut impl io::Write, text: String) -> String {
    use crossterm::clipboard::CopyToClipboard;
    let chars = text.chars().count();
    spawn_local_clipboard_copy(text.clone());
    match execute!(output, CopyToClipboard::to_clipboard_from(text)) {
        Ok(()) => format!("Copied {chars} chars to clipboard (OSC 52)."),
        Err(e) => e.to_string(),
    }
}

/// Approve or deny the request whose ID and code the user confirmed; returns what to tell the user.
fn answer_pending(daemon: &mut DaemonConn, who: &str, approve: bool) -> String {
    let body = if approve {
        RequestBody::MeshApprove {
            who: who.to_owned(),
        }
    } else {
        RequestBody::MeshDeny {
            who: who.to_owned(),
        }
    };
    let code = who.rsplit('@').next().unwrap_or(who);
    match daemon.call(body) {
        Ok(ResponseBody::Error { message, .. }) => message,
        Ok(_) if approve => format!("approved {code}"),
        Ok(_) => format!("denied {code}"),
        Err(e) => e.to_string(),
    }
}

/// `answer_pending`, then bring the open Hosts modal up to date.
fn answer_and_refresh(daemon: &mut DaemonConn, state: &mut ViewState, who: &str, approve: bool) {
    state.network.note = answer_pending(daemon, who, approve);
    state.pending_confirm = None;
    refresh_network(daemon, state);
}

/// The clients of every workspace in the tree, read again while their tab is open.
fn refresh_clients(socket: &Path, state: &mut ViewState) -> bool {
    use poimen_protocol::clients::Manage;
    use poimen_sdk::{
        ControlClient,
        control::{Operation, Reply},
    };
    let workspaces: Vec<String> = state
        .tree_rows()
        .iter()
        .filter_map(|r| match r {
            TreeRow::Workspace { id, .. } => Some(id.to_string()),
            _ => None,
        })
        .collect();
    let until = Instant::now() + Duration::from_secs(2);
    let read = || -> Result<Vec<poimen_protocol::clients::Grant>, String> {
        let mut client = ControlClient::connect_until(socket, until).map_err(|e| e.to_string())?;
        let mut all = Vec::new();
        for workspace in workspaces {
            let list = Operation::ClientManage {
                workspace,
                command: Manage::List,
            };
            match client.call_until(list, until).map_err(|e| e.to_string())? {
                Reply::Clients { entries, .. } => all.extend(entries),
                _ => return Err("unexpected reply".into()),
            }
        }
        Ok(all)
    };
    let (clients, note) = match read() {
        Ok(clients) => (clients, String::new()),
        Err(e) => (Vec::new(), format!("Cannot list clients: {e}")),
    };
    let ids = |v: &[poimen_protocol::clients::Grant]| {
        v.iter()
            .map(|g| (g.id, g.version, g.state))
            .collect::<Vec<_>>()
    };
    let changed =
        ids(&clients) != ids(&state.network.clients) || note != state.network.clients_note;
    state.network.clients = clients;
    state.network.clients_note = note;
    if state.network.tab == network::Tab::Clients {
        state.overlay_selected = state
            .overlay_selected
            .min(state.network.clients.len().saturating_sub(1));
    }
    changed
}

/// Take a client's access back; its connections close at once.
fn revoke_client(socket: &Path, workspace: String, id: poimen_protocol::v2::Uuid) -> String {
    use poimen_protocol::clients::Manage;
    use poimen_sdk::{ControlClient, control::Operation};
    let until = Instant::now() + Duration::from_secs(5);
    let revoke = Operation::ClientManage {
        workspace,
        command: Manage::Revoke { id },
    };
    match ControlClient::connect_until(socket, until).and_then(|mut c| c.call_until(revoke, until))
    {
        Ok(_) => "Client revoked. Its connections are closed.".into(),
        Err(e) => format!("Could not revoke the client: {e}"),
    }
}

fn refresh_network(daemon: &mut DaemonConn, state: &mut ViewState) -> bool {
    let fleet = load_fleet(daemon);
    let pending = load_pending(daemon);
    let (status, role) = match daemon.call(RequestBody::MeshStatus) {
        Ok(ResponseBody::MeshNetwork {
            network_id, role, ..
        }) => {
            let status = network_id.map_or_else(
                || "No network yet. Choose Create or Join.".into(),
                |id| format!("{id}  |  {role}"),
            );
            (status, Some(role))
        }
        _ if !state.network.mesh.enabled => ("Link off. Enable it in Settings.".into(), None),
        _ => ("Link unavailable. Run diagnostics.".into(), None),
    };
    state.network.role = role;
    let changed =
        fleet != state.fleet || pending != state.pending || status != state.network.status;
    state.network.status = status;
    state.fleet = fleet;
    network::replace_pending(state, pending);
    changed
}

/// Start opening `session` on the machine whose id starts with `machine` (it must name exactly
/// one machine of the network). Returns the modal's title and where the result will arrive.
fn open_remote(
    daemon: &mut DaemonConn,
    machine: &str,
    session: &str,
    write: bool,
) -> Result<
    (
        String,
        mpsc::Receiver<Result<crate::remote::RemoteTerm, String>>,
    ),
    String,
> {
    if machine.len() < 4 {
        return Err("give at least 4 characters of the machine id (see the Hosts modal)".into());
    }
    let fleet = load_fleet(daemon);
    let mut found = fleet.rows.iter().filter(|r| r.id.starts_with(machine));
    let (Some(row), None) = (found.next(), found.next()) else {
        return Err(format!(
            "{machine} does not name exactly one machine of the network"
        ));
    };
    let peer = row.id.clone();
    let (door, ticket) = match daemon.call(RequestBody::TerminalTicket { peer: peer.clone() }) {
        Ok(ResponseBody::TerminalTicket { path, ticket }) => (path, ticket),
        Ok(ResponseBody::Error { message, .. }) => return Err(message),
        Ok(other) => return Err(format!("unexpected reply: {other:?}")),
        Err(e) => return Err(e),
    };
    let (w, h) = crossterm::terminal::size().unwrap_or((80, 24));
    let (cols, rows) = crate::layout::remote_fit(w, h);
    let title = format!(
        "{} {} {} - Ctrl-\\ leaves",
        &peer[..12.min(peer.len())],
        session,
        if write { "[WRITE]" } else { "[WATCH]" }
    );
    Ok((
        title,
        crate::remote::start(door, ticket, peer, session.to_string(), write, cols, rows),
    ))
}

/// Start the remote terminal modal for `session` on `machine` and say so in `state`.
fn begin_remote(
    daemon: &mut DaemonConn,
    state: &mut ViewState,
    pending: &mut Option<mpsc::Receiver<Result<crate::remote::RemoteTerm, String>>>,
    machine: &str,
    session: &str,
    write: bool,
) {
    match open_remote(daemon, machine, session, write) {
        Ok((title, rx)) => {
            state.remote = crate::layout::RemoteView {
                title,
                machine: machine.to_string(),
                screen: None,
                note: "connecting...".into(),
                writable: false,
                assignment_phase: None,
            };
            *pending = Some(rx);
            state.overlay = OverlayMode::Remote;
            state.overlay_selected = 0;
        }
        Err(e) => state.status_message = Some(e),
    }
}

/// What Enter or a click does on a remote row of the sidebar: a machine folds or unfolds; a
/// terminal asks to be opened (watching, or typing when that machine allows it). Returns the
/// terminal to open, `(machine, target, write)`.
fn activate_remote_row(state: &mut ViewState, row: &TreeRow) -> Option<(String, String, bool)> {
    match row {
        TreeRow::Machine { id, collapsed, .. } => {
            if *collapsed {
                state.remote_tree.collapsed.remove(id);
            } else {
                state.remote_tree.collapsed.insert(id.clone());
            }
            None
        }
        TreeRow::RemotePane {
            machine,
            target,
            write,
            ..
        } => Some((machine.clone(), target.clone(), *write)),
        _ => None,
    }
}

/// Keeps the sidebar's remote part current: every few seconds, while the sidebar is open, it looks
/// at which machines are online and asks each what it lets this one open. The asking happens in
/// threads; the answers are picked up here.
struct RemotePoller {
    answers_tx: mpsc::Sender<crate::remote_tree::Answer>,
    answers: mpsc::Receiver<crate::remote_tree::Answer>,
    asking: BTreeSet<String>,
    last: Option<Instant>,
}

impl RemotePoller {
    const EVERY: Duration = Duration::from_secs(5);

    fn new() -> Self {
        let (answers_tx, answers) = mpsc::channel();
        Self {
            answers_tx,
            answers,
            asking: BTreeSet::new(),
            last: None,
        }
    }

    /// Returns whether the sidebar changed.
    fn tick(&mut self, daemon: &mut DaemonConn, state: &mut ViewState) -> bool {
        let mut changed = false;
        while let Ok(a) = self.answers.try_recv() {
            self.asking.remove(&a.0);
            let (tx, rx) = mpsc::channel();
            let _ = tx.send(a);
            changed |= crate::remote_tree::apply(&mut state.remote_tree, &rx);
        }
        if !state.sidebar_open || self.last.is_some_and(|t| t.elapsed() < Self::EVERY) {
            return changed;
        }
        if state.remote_tree.hidden {
            // Nothing is asked while the machines are hidden; what was known is dropped.
            let had = !state.remote_tree.machines.is_empty();
            state.remote_tree.machines.clear();
            return changed || had;
        }
        self.last = Some(Instant::now());
        let fleet = load_fleet(daemon);
        changed |= crate::remote_tree::follow_fleet(&mut state.remote_tree, &fleet.rows);
        for m in &state.remote_tree.machines {
            if !self.asking.insert(m.id.clone()) {
                continue;
            }
            let (door, ticket) =
                match daemon.call(RequestBody::TerminalTicket { peer: m.id.clone() }) {
                    Ok(ResponseBody::TerminalTicket { path, ticket }) => (path, ticket),
                    _ => {
                        self.asking.remove(&m.id);
                        continue;
                    }
                };
            let (id, tx) = (m.id.clone(), self.answers_tx.clone());
            thread::spawn(move || {
                let _ = tx.send((
                    id,
                    poimen_daemon::terminal_client::Remote::list(&door, &ticket),
                ));
            });
        }
        changed
    }
}

fn load_waits(daemon: &mut DaemonConn, sessions: &[SessionSummary]) -> Vec<WaitInfo> {
    let workspaces: BTreeSet<WorkspaceId> = sessions.iter().filter_map(|s| s.workspace).collect();
    let mut all = Vec::new();
    for ws in workspaces {
        if let Ok(ResponseBody::Waits { waits }) = daemon.call(RequestBody::ListWaits {
            workspace: ws,
            waiter: None,
        }) {
            all.extend(waits);
        }
    }
    all
}

type CreatedSessionTuple = (
    SessionId,
    Option<WorkspaceId>,
    Option<TabId>,
    Option<PaneId>,
);

fn create_shell_session(
    daemon: &mut DaemonConn,
    cfg: &Config,
    workspace: Option<WorkspaceId>,
    tab: Option<TabId>,
) -> Result<CreatedSessionTuple, String> {
    let (program, args) = if let Some(ref name) = cfg.session.default_shell_profile
        && let Some(profile) = cfg.shell_profiles.get(name)
    {
        (profile.program.clone(), profile.args.clone())
    } else {
        (default_shell(), Vec::new())
    };
    create_command_session(daemon, program, args, workspace, tab)
}

fn create_command_session(
    daemon: &mut DaemonConn,
    program: String,
    args: Vec<String>,
    workspace: Option<WorkspaceId>,
    tab: Option<TabId>,
) -> Result<CreatedSessionTuple, String> {
    create_command_session_with_env(
        daemon,
        program,
        args,
        None,
        workspace,
        tab,
        BTreeMap::new(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn create_command_session_with_env(
    daemon: &mut DaemonConn,
    program: String,
    args: Vec<String>,
    cwd_override: Option<PathBuf>,
    workspace: Option<WorkspaceId>,
    tab: Option<TabId>,
    extra_env: BTreeMap<String, String>,
    policy: Option<poimen_protocol::coordination::AgentPolicy>,
) -> Result<CreatedSessionTuple, String> {
    let cwd = cwd_override
        .or_else(|| std::env::current_dir().ok())
        .map(|p| p.display().to_string());
    let request = match policy {
        Some(policy) => RequestBody::CreateAgent {
            policy: Box::new(policy),
            program,
            args,
            cwd,
            workspace,
            tab,
            extra_env,
        },
        None => RequestBody::Create {
            program,
            args,
            cwd,
            workspace,
            tab,
            request_id: None,
            extra_env,
        },
    };
    match daemon.call(request)? {
        ResponseBody::Created { info } => {
            let (ws, t, p) = match info.topology {
                Some(topo) => (Some(topo.workspace), Some(topo.tab), Some(topo.pane)),
                None => (None, None, None),
            };
            Ok((info.id, ws, t, p))
        }
        ResponseBody::Error { code, message } => {
            Err(format!("create failed ({code:?}): {message}"))
        }
        other => Err(format!("unexpected create reply: {other:?}")),
    }
}

fn create_new_workspace_with_shell(
    daemon: &mut DaemonConn,
    cfg: &Config,
) -> Result<(SessionId, WorkspaceId, TabId), String> {
    let ws = match daemon.call(RequestBody::CreateWorkspace)? {
        ResponseBody::WorkspaceCreated { workspace } => workspace,
        ResponseBody::Error { code, message } => {
            return Err(format!("create workspace failed ({code:?}): {message}"));
        }
        other => return Err(format!("unexpected create_workspace reply: {other:?}")),
    };
    let tab = match daemon.call(RequestBody::CreateTab { workspace: ws })? {
        ResponseBody::TabCreated { tab } => tab,
        ResponseBody::Error { code, message } => {
            return Err(format!("create tab failed ({code:?}): {message}"));
        }
        other => return Err(format!("unexpected create_tab reply: {other:?}")),
    };
    let (sid, _, _, _) = create_shell_session(daemon, cfg, Some(ws), Some(tab))?;
    Ok((sid, ws, tab))
}

fn create_new_tab_with_shell(
    daemon: &mut DaemonConn,
    cfg: &Config,
    workspace: WorkspaceId,
) -> Result<(SessionId, TabId), String> {
    let tab = match daemon.call(RequestBody::CreateTab { workspace })? {
        ResponseBody::TabCreated { tab } => tab,
        ResponseBody::Error { code, message } => {
            return Err(format!("create tab failed ({code:?}): {message}"));
        }
        other => return Err(format!("unexpected create_tab reply: {other:?}")),
    };
    let (sid, _, _, _) = create_shell_session(daemon, cfg, Some(workspace), Some(tab))?;
    Ok((sid, tab))
}

fn build_tab_layout_from_sessions(sessions: &[SessionSummary], tab: TabId) -> PaneLayout {
    let mut ids = sessions.iter().filter(|s| s.tab == Some(tab)).map(|s| s.id);
    let Some(first) = ids.next() else {
        return PaneLayout::empty();
    };
    let mut layout = PaneLayout::single(first);
    for sid in ids {
        layout.split_focused(SplitAxis::Vertical, sid);
    }
    layout
}

fn switch_to_tab(
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
    target_tab: TabId,
    focus_session: Option<SessionId>,
) {
    if let Some(cur_tab) = state.active_tab
        && cur_tab != target_tab
        && state.panes.pane_count() > 0
    {
        tab_layouts.insert(cur_tab, state.panes.clone());
    }
    let mut next_layout = tab_layouts
        .remove(&target_tab)
        .unwrap_or_else(|| build_tab_layout_from_sessions(&state.sessions, target_tab));

    // Ensure every live session belonging to `target_tab` is present and remove dead leaves.
    let tab_sessions: BTreeSet<SessionId> = state
        .sessions
        .iter()
        .filter(|s| s.tab == Some(target_tab))
        .map(|s| s.id)
        .collect();
    for leaf in next_layout.leaves() {
        if !tab_sessions.contains(&leaf) {
            next_layout.remove_session(leaf);
        }
    }
    for &sid in &tab_sessions {
        if !next_layout.leaves().contains(&sid) {
            if next_layout.pane_count() == 0 {
                next_layout = PaneLayout::single(sid);
            } else {
                next_layout.split_focused(SplitAxis::Vertical, sid);
            }
        }
    }

    if let Some(target_sid) = focus_session {
        next_layout.focus_session(target_sid);
    }

    state.active_workspace = Some(target_tab.workspace());
    state.active_tab = Some(target_tab);
    state.panes = next_layout;
    state.collapsed_workspaces.remove(&target_tab.workspace());
    state.collapsed_tabs.remove(&target_tab);
    sync_selected_to_focused(state);
}

/// Ask the terminal for a notification (OSC 9) that `s` needs the user. Only its name goes out,
/// never what is on its screen.
fn notify_attention(s: &SessionSummary) {
    use std::io::Write;
    let name = s
        .agent_name
        .clone()
        .or_else(|| s.names.pane.clone())
        .or_else(|| s.pane_id.clone())
        .unwrap_or_else(|| s.id.to_string());
    let name: String = name
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(40)
        .collect();
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]9;poimen: {name} needs you\x07");
    let _ = out.flush();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttentionActionKind {
    Open,
    Approve,
    Reply,
}

fn refresh_attention_inbox(
    state: &mut ViewState,
    chat_docks: &BTreeMap<Option<WorkspaceId>, crate::chat::ChatDock>,
) {
    let chat_signals: Vec<crate::attention::ChatAttentionSignal> = chat_docks
        .values()
        .flat_map(crate::chat::ChatDock::pending_attention_items)
        .collect();
    let work_waiting = if !state.work.workspace.is_empty()
        && state.work.title.to_ascii_lowercase().contains("question")
    {
        Some((state.work.workspace.as_str(), state.work.title.as_str()))
    } else {
        None
    };
    let mut threads = Vec::new();
    for (&ws, dock) in chat_docks {
        threads.extend(dock.thread_summaries(ws));
    }
    state.sidebar.chat_threads = threads;
    state
        .sidebar
        .prune_and_wake(&state.sessions, Instant::now());
    state.attention.rebuild(
        &state.sessions,
        &state.unseen_attention,
        &chat_signals,
        work_waiting,
        &state.pending,
    );
}

#[allow(clippy::too_many_arguments)]
fn activate_attention_item(
    daemon: &mut DaemonConn,
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
    tracker: &mut ActivityTracker,
    router: &mut InputRouter,
    want_chat: &mut Option<(
        Option<String>,
        Option<poimen_protocol::v2::threads::ThreadAccount>,
        Option<Uuid>,
    )>,
    work: &mut Option<crate::work::Console>,
    runtime_dir: &Path,
    active_cfg: &Config,
    visible_index: usize,
    kind: AttentionActionKind,
) {
    let Some(item) = state
        .attention
        .visible_items()
        .get(visible_index)
        .cloned()
        .cloned()
    else {
        return;
    };
    match item.target {
        crate::attention::AttentionTarget::PtySession(sid) => {
            state.overlay = OverlayMode::None;
            focus_session_anywhere(state, tab_layouts, sid, tracker);
            router.focus = FocusMode::Pty;
            state.status_message = Some(match kind {
                AttentionActionKind::Approve => {
                    format!("focused {sid} to review and approve prompt")
                }
                AttentionActionKind::Reply => format!("focused {sid} to reply"),
                AttentionActionKind::Open => format!("jumped to attention {sid}"),
            });
        }
        crate::attention::AttentionTarget::ChatThread {
            workspace,
            thread,
            is_permission,
        } => {
            state.overlay = OverlayMode::None;
            *want_chat = Some((Some(workspace), None, Some(thread)));
            router.focus = FocusMode::Pty;
            state.status_message = Some(match (kind, is_permission) {
                (AttentionActionKind::Approve, true) => {
                    "opened permission preview in chat to confirm".into()
                }
                (AttentionActionKind::Reply, _) => "opened chat thread to reply".into(),
                _ => format!("opened chat thread {}", item.source),
            });
        }
        crate::attention::AttentionTarget::WorkWorkspace { workspace } => {
            let active_cwd = active_workspace_cwd(state);
            let target_ws = workspace.parse().ok().or(state.active_workspace);
            match crate::work::Console::open(
                runtime_dir,
                target_ws,
                active_cwd,
                active_cfg,
                &[],
                &mut state.work,
            ) {
                Ok(console) => {
                    *work = Some(console);
                    state.overlay = OverlayMode::Work;
                    state.overlay_selected = 0;
                }
                Err(e) => {
                    state.status_message = Some(e);
                }
            }
        }
        crate::attention::AttentionTarget::NetworkJoin { who } => {
            state.overlay = OverlayMode::Machines;
            state.network.tab = network::Tab::Requests;
            refresh_network(daemon, state);
            state.pending_confirm = Some(who);
            state.overlay_selected = state.network.initial_row();
            state.status_message = Some(match kind {
                AttentionActionKind::Approve => {
                    "review comparison code and confirm approval in Network".into()
                }
                _ => "opened pending network join request".into(),
            });
        }
    }
}

fn focus_session_anywhere(
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
    sid: SessionId,
    tracker: &mut ActivityTracker,
) {
    if let Some(s) = state.session_by_id(sid).cloned() {
        if let Some(tab) = s.tab {
            if state.active_tab != Some(tab) {
                switch_to_tab(state, tab_layouts, tab, Some(sid));
            } else {
                state.panes.focus_session(sid);
                sync_selected_to_focused(state);
            }
        } else {
            state.panes.focus_session(sid);
            sync_selected_to_focused(state);
        }
        tracker.mark_seen(sid);
        state.unseen_attention = tracker.unseen_sessions().clone();
    }
}

fn active_workspace_cwd(state: &ViewState) -> Option<PathBuf> {
    let focused = state.panes.focused();
    let pid = focused
        .and_then(|sid| state.sessions.iter().find(|s| s.id == sid))
        .and_then(|s| s.child_pid)
        .or_else(|| {
            state
                .sessions
                .iter()
                .find(|s| s.workspace == state.active_workspace && s.child_pid.is_some())
                .and_then(|s| s.child_pid)
        })?;
    poimen_local::process::working_dir(pid).filter(|p| p.is_dir())
}

fn format_catalog_lines(rows: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for row in rows {
        for line in row.split('\n') {
            let safe: Vec<char> = line
                .trim_end_matches('\r')
                .chars()
                .filter(|c| {
                    !c.is_control()
                        && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
                .collect();
            if safe.is_empty() {
                out.push(String::new());
                continue;
            }
            for part in safe.chunks(54) {
                out.push(part.iter().collect());
            }
        }
    }
    out
}

fn catalog_command(
    root: &Path,
    args: &[String],
    review: poimen_config::catalog::Review<'_>,
) -> Result<poimen_config::catalog::Report, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    poimen_config::catalog::run(root, &cwd, args, review)
}

fn detect_project_config() -> Option<PathBuf> {
    let p = std::env::current_dir()
        .ok()?
        .join(".poimen")
        .join("config.toml");
    p.exists().then_some(p)
}

fn load_initial_config() -> (
    Option<PathBuf>,
    Option<PathBuf>,
    u32,
    Option<Current>,
    Option<String>,
) {
    let euid = current_uid().unwrap_or(0);
    let project = detect_project_config();
    let root = config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .ok();
    let Some(ref root_path) = root else {
        return (None, project, euid, None, None);
    };
    match Current::load(root_path, project.as_deref(), euid) {
        Ok(cur) => (root, project, euid, Some(cur), None),
        Err(e) => (
            root,
            project,
            euid,
            None,
            Some(format!("config error: {e}")),
        ),
    }
}

fn sync_selected_to_focused(state: &mut ViewState) {
    if let Some(focused) = state.panes.focused()
        && let Some(pos) = state.sessions.iter().position(|s| s.id == focused)
    {
        state.selected = pos;
        if let Some(ws) = state.sessions[pos].workspace {
            state.active_workspace = Some(ws);
        }
        if let Some(tab) = state.sessions[pos].tab {
            state.active_tab = Some(tab);
        }
    } else if state.selected >= state.sessions.len() {
        state.selected = state.sessions.len().saturating_sub(1);
    }
}

/// Launch the interactive TUI workspace with Herdr-style multi-workspace/multi-tab layouts,
/// Neo-tree Workspace explorer, live Agents panel, LazyVim leader/command palette, and clickable mouse support.
pub fn run_tui(runtime_dir: &Path, poimen_exe: &Path, ascii_only: bool) -> Result<(), String> {
    let runtime_dir = PathBuf::from(runtime_dir);
    let (cfg_root, mut project_cfg, euid, mut current_cfg, startup_cfg_err) = load_initial_config();
    let initial_cfg = current_cfg
        .as_ref()
        .map(|c| c.get().config.clone())
        .unwrap_or_default();

    let mut daemon = DaemonConn::connect_or_spawn(&runtime_dir, poimen_exe)?;
    let mut sessions = load_sessions(&mut daemon, &runtime_dir, &[])?;
    if sessions.is_empty() {
        let _ = create_shell_session(&mut daemon, &initial_cfg, None, None)?;
        sessions = load_sessions(&mut daemon, &runtime_dir, &[])?;
    }

    let state_path = crate::persistence::state_path_for(&runtime_dir);
    let mut restored_state = state_path
        .as_deref()
        .and_then(crate::persistence::load_state);
    if let Some(saved) = restored_state.as_mut() {
        saved.reconcile_for_live_sessions(&sessions);
    }

    let initial_tab = restored_state
        .as_ref()
        .and_then(|s| s.active_tab)
        .or_else(|| sessions.first().and_then(|s| s.tab));
    let initial_ws = restored_state
        .as_ref()
        .and_then(|s| s.active_workspace)
        .or_else(|| initial_tab.map(|t| t.workspace()))
        .or_else(|| sessions.first().and_then(|s| s.workspace));
    let mut tab_layouts: BTreeMap<TabId, PaneLayout> = restored_state
        .as_ref()
        .map(|s| s.tab_layouts.clone())
        .unwrap_or_default();
    let initial_panes = match initial_tab {
        Some(tab) => tab_layouts
            .remove(&tab)
            .unwrap_or_else(|| build_tab_layout_from_sessions(&sessions, tab)),
        None => restored_state
            .as_ref()
            .and_then(|s| s.active_panes.clone())
            .or_else(|| sessions.first().map(|s| PaneLayout::single(s.id)))
            .unwrap_or_else(PaneLayout::empty),
    };
    let initial_sidebar_open = restored_state
        .as_ref()
        .map(|s| s.sidebar_open)
        .unwrap_or(initial_cfg.tui.sidebar_open);
    let initial_collapsed_ws = restored_state
        .as_ref()
        .map(|s| s.collapsed_workspaces.clone())
        .unwrap_or_default();
    let initial_collapsed_tabs = restored_state
        .as_ref()
        .map(|s| s.collapsed_tabs.clone())
        .unwrap_or_default();
    let initial_ro_panes = restored_state
        .as_ref()
        .map(|s| s.read_only_panes.clone())
        .unwrap_or_default();
    let restored_chats = restored_state.take().map(|s| s.chats).unwrap_or_default();

    let mut router = InputRouter::from_keymap(initial_cfg.keymap.clone());
    let mut state = ViewState {
        host_label: host_label(),
        sessions,
        selected: 0,
        panes: initial_panes,
        focus: router.focus,
        prefix_armed: router.prefix_armed,
        sidebar_open: initial_sidebar_open,
        screens: BTreeMap::new(),
        status_message: startup_cfg_err,
        ascii_only,
        tui: initial_cfg.tui.clone(),
        theme: initial_cfg.theme.clone(),
        keymap: initial_cfg.keymap.clone(),
        active_workspace: initial_ws,
        active_tab: initial_tab,
        directory: daemon.pending_directory.take().unwrap_or_default(),
        agent_offset: None,
        tree_selected: 0,
        remote_tree: Default::default(),
        collapsed_workspaces: initial_collapsed_ws,
        collapsed_tabs: initial_collapsed_tabs,
        unseen_attention: BTreeSet::new(),
        leader_seq: String::new(),
        command_input: String::new(),
        filter_input: String::new(),
        overlay: OverlayMode::None,
        overlay_selected: 0,
        role_rows: Vec::new(),
        skill_rows: Vec::new(),
        read_only_panes: initial_ro_panes,
        change_groups: Vec::new(),
        selected_diff_lines: Vec::new(),
        changes: Default::default(),
        fleet: Default::default(),
        pending: Vec::new(),
        pending_confirm: None,
        network: Default::default(),
        plugins: Default::default(),
        remote: Default::default(),
        machine_rows: Vec::new(),
        work: Default::default(),
        catalog_lines: Vec::new(),
        catalog_pending: None,
        history: None,
        selection: None,
        attention: Default::default(),
        sidebar: Default::default(),
        summary: Default::default(),
        pattern_rows: Vec::new(),
    };
    sync_selected_to_focused(&mut state);
    refresh_roles_and_skills_rows(&mut state, &initial_cfg, cfg_root.as_deref());

    let mut holders: BTreeMap<SessionId, ActiveHolder> = BTreeMap::new();
    let mut last_pane_sizes: BTreeMap<SessionId, (u16, u16)> = BTreeMap::new();
    let mut dirty_panes: BTreeSet<SessionId> = BTreeSet::new();
    let mut tracker = ActivityTracker::default();
    // False until the first look at the sessions, so a launch does not notify about old news.
    let mut attention_ready = false;
    let mut last_layout = LayoutMetrics::default();
    let mut last_terminal_area = ratatui::layout::Rect::default();
    let mut actions: Option<crate::layout::actions::Menu> = None;
    let mut closing: Option<ClosePrompt> = None;
    let mut rename_error: Option<String> = None;
    let mut guard = TerminalGuard::enter(initial_cfg.tui.mouse)?;

    let mut work: Option<crate::work::Console> = None;
    let mut patterns_studio: Option<crate::patterns_studio::PatternsStudio> = None;
    let mut roles_skills_studio: Option<crate::roles_skills_studio::RolesSkillsStudio> = None;
    let mut ops_studio: Option<crate::ops_studio::OpsStudio> = None;
    let mut accounts_studio: Option<crate::accounts_studio::AccountsStudio> = None;
    let (accounts_tx, accounts_rx) = mpsc::channel::<AccountsUpdate>();
    let mut config_studio: Option<crate::config_studio::ConfigStudio> = None;
    let mut last_config_error: Option<String> = state.status_message.clone();
    let mut fanout: Option<crate::fanout::FanoutStudio> = None;
    let (fanout_tx, fanout_rx) = mpsc::channel::<crate::fanout::FanoutUpdate>();
    let mut fanout_refreshed = Instant::now();
    let ui_wakeup = UiWakeup::new().map_err(|e| format!("init ui wakeup: {e}"))?;
    let wakeup_tx = ui_wakeup.sender();
    let mut changes_loader = ChangesLoader::new();
    changes_loader.set_wakeup(wakeup_tx.clone());
    let mut meta_poller = MetaPoller::spawn(runtime_dir.clone(), wakeup_tx.clone());
    let mut frame_sched = FrameScheduler::new(Instant::now());
    let mut pending_rpc_check: Option<u64> = None;
    // It stays when it is closed, with the messages that were not sent.
    let mut chat_docks: BTreeMap<Option<WorkspaceId>, crate::chat::ChatDock> = BTreeMap::new();
    if !restored_chats.is_empty() {
        let socket = poimen_daemon::socket_path(&runtime_dir);
        let fallback_cwd = active_workspace_cwd(&state)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        for saved_chat in restored_chats {
            let ws_key = saved_chat.workspace.parse::<WorkspaceId>().ok();
            let dock = chat_docks.entry(ws_key).or_insert_with(|| {
                crate::chat::ChatDock::new(socket.clone(), state.host_label.clone())
            });
            dock.restore_persisted(&saved_chat, fallback_cwd.clone(), &initial_cfg);
        }
    }
    let mut last_persisted_snapshot: Option<crate::persistence::TuiPersistedState> = None;
    let mut last_persist_at = Instant::now();
    // The workspace, the account, and a thread to open at once.
    let mut want_chat: Option<(
        Option<String>,
        Option<poimen_protocol::v2::threads::ThreadAccount>,
        Option<Uuid>,
    )> = None;
    let mut notices = crate::plugins::Notices::default();
    notices.poll(&mut |r| daemon.call(r)); // from here on, everything is news
    let mut remote_term: Option<crate::remote::RemoteTerm> = None;
    let mut remote_poller = RemotePoller::new();
    let mut network_job: Option<Receiver<Update>> = None;
    let mut host_probes: Option<Receiver<(usize, MachinePresence)>> = None;
    let mut want_remote: Option<(String, String, bool)> = None;
    let mut remote_pending: Option<mpsc::Receiver<Result<crate::remote::RemoteTerm, String>>> =
        None;
    let mut needs_draw = true;
    let mut drain_input = false;
    let mut committing: Option<Receiver<Result<String, String>>> = None;
    let mut last_meta_refresh = Instant::now();
    let mut last_history_focus = None;
    let mut pane_drag: Option<Vec<bool>> = None;
    let mut dock_drag: Option<Vec<bool>> = None;

    loop {
        if let Some(before) = pending_rpc_check.take()
            && daemon.next_id != before
        {
            meta_poller.invalidate();
        }
        // Reconcile connected holders with the set of sessions visible in the active tab's pane layout.
        let desired_panes: BTreeSet<SessionId> = if chat_docks
            .get(&state.active_workspace)
            .is_none_or(|d| d.has_shell())
        {
            state.panes.leaves().into_iter().collect()
        } else {
            BTreeSet::new()
        };
        let stale_holders: Vec<SessionId> = holders
            .keys()
            .copied()
            .filter(|id| !desired_panes.contains(id))
            .collect();
        for id in stale_holders {
            holders.remove(&id);
            last_pane_sizes.remove(&id);
            dirty_panes.remove(&id);
            let _ = daemon.call(RequestBody::Detach { session: id });
            needs_draw = true;
        }
        for &id in &desired_panes {
            if let std::collections::btree_map::Entry::Vacant(slot) = holders.entry(id) {
                // A directory alone cannot turn an uncertain start into a live pane.
                if !state
                    .sessions
                    .iter()
                    .any(|s| s.id == id && s.state == StateInfo::Running)
                    || !matches!(daemon.call(RequestBody::Attach {session:id}), Ok(ResponseBody::Attached{info}) if info.id==id)
                {
                    continue;
                }
                match ActiveHolder::connect(&runtime_dir, id, Some(wakeup_tx.clone())) {
                    Ok(mut h) => {
                        if let Some(&(rows, cols)) = last_pane_sizes.get(&id)
                            && rows > 0
                            && cols > 0
                        {
                            let _ = h.resize_if_needed(rows, cols);
                        }
                        if let Err(e) = refresh_screen(&mut h, id, &mut state) {
                            state.status_message = Some(e);
                        }
                        if let Some(s) = state.sessions.iter_mut().find(|s| s.id == id) {
                            s.memory_bytes = h.last_memory_bytes;
                        }
                        slot.insert(h);
                    }
                    Err(e) => {
                        let _ = daemon.call(RequestBody::Detach { session: id });
                        state.status_message = Some(e);
                    }
                }
                needs_draw = true;
            }
        }

        let focused = state.panes.focused();
        if state
            .history
            .as_ref()
            .is_some_and(|v| Some(v.sid) != focused)
        {
            if let Some(view) = state.history.take() {
                dirty_panes.insert(view.sid);
            }
            if router.focus == FocusMode::History {
                router.focus = FocusMode::Pty;
            }
            needs_draw = true;
        }
        if last_history_focus != focused {
            last_history_focus = focused;
            if let Some(id) = focused
                && let Some(h) = holders.get_mut(&id)
            {
                if let Err(message) = h.restore_history() {
                    state.status_message = Some(message);
                }
                dirty_panes.insert(id);
                needs_draw = true;
            }
        }

        let committed = committing.as_ref().and_then(|end| end.try_recv().ok());
        if let Some(end) = committed {
            committing = None;
            refresh_changes_modal(&runtime_dir, &mut state, &mut changes_loader, false);
            state.status_message = Some(match end {
                Ok(summary) => format!("git commit: {summary}"),
                Err(e) => format!("commit failed: {e}"),
            });
            needs_draw = true;
        }
        while let Some(update) = changes_loader.try_recv() {
            let (changed, want_diff, want_list, msg) = changes_loader.apply_update(
                update,
                &mut state.change_groups,
                &mut state.selected_diff_lines,
                &mut state.overlay_selected,
                &mut state.changes,
            );
            if let Some(msg) = msg {
                state.status_message = Some(msg);
            }
            if want_diff {
                refresh_selected_diff(&runtime_dir, &mut state, &mut changes_loader);
            }
            if want_list {
                let cwd = changes_loader.last_cwd().to_path_buf();
                let base = changes_loader.last_base_rev().map(str::to_owned);
                refresh_changes_in(
                    &runtime_dir,
                    &mut state,
                    &mut changes_loader,
                    false,
                    &cwd,
                    base,
                    None,
                );
            }
            needs_draw |= changed;
        }

        // Drain holder dirty/exit signals across ALL visible panes so unfocused splits stay live.
        let mut exited_sessions = Vec::new();
        let mut reconnect = Vec::new();
        for (&sid, h) in &mut holders {
            if let Ok(sig) = h.signals.try_recv() {
                match sig {
                    HolderSignal::Dirty => {
                        dirty_panes.insert(sid);
                    }
                    HolderSignal::Disconnected => {
                        let id = h.next_req_id;
                        h.next_req_id += 1;
                        // A slow output stream can be closed while the child is
                        // still running. Reattach on the next loop and redraw.
                        match holder_call(&mut h.ctrl, id, HolderRequestBody::Status) {
                            Ok(HolderResponseBody::Status { status }) if status.exit.is_none() => {
                                reconnect.push(sid)
                            }
                            _ => exited_sessions.push(sid),
                        }
                    }
                    HolderSignal::Exited => {
                        exited_sessions.push(sid);
                    }
                }
            }
        }
        for sid in reconnect {
            holders.remove(&sid);
            dirty_panes.remove(&sid);
            let _ = daemon.call(RequestBody::Detach { session: sid });
            needs_draw = true;
        }
        if !exited_sessions.is_empty() {
            for sid in exited_sessions {
                let _ = daemon.call(RequestBody::Detach { session: sid });
                holders.remove(&sid);
                state.screens.remove(&sid);
                last_pane_sizes.remove(&sid);
                dirty_panes.remove(&sid);
                state.panes.remove_session(sid);
                for layout in tab_layouts.values_mut() {
                    layout.remove_session(sid);
                }
            }
            if let Ok(fresh) = load_sessions(&mut daemon, &runtime_dir, &state.sessions) {
                state.sessions = fresh;
                meta_poller.invalidate();
                if state.panes.pane_count() == 0
                    && let Some(first) = state.sessions.first().cloned()
                {
                    if let Some(tab) = first.tab {
                        switch_to_tab(&mut state, &mut tab_layouts, tab, Some(first.id));
                    } else {
                        state.panes = PaneLayout::single(first.id);
                    }
                }
                sync_selected_to_focused(&mut state);
            }
            state.status_message = Some("session exited".to_string());
            needs_draw = true;
        } else if frame_sched.should_refresh_dirty(!dirty_panes.is_empty(), Instant::now()) {
            let to_refresh: Vec<SessionId> = dirty_panes.iter().copied().collect();
            dirty_panes.clear();
            for sid in to_refresh {
                if let Some(h) = holders.get_mut(&sid)
                    && let Err(e) = refresh_screen(h, sid, &mut state)
                {
                    if state.history.as_ref().is_some_and(|v| v.sid == sid) {
                        state.history = None;
                        router.focus = FocusMode::Pty;
                    }
                    state.status_message = Some(e);
                }
            }
            needs_draw = true;
            frame_sched.mark_refreshed(Instant::now());
        }

        // Apply completed background daemon metadata snapshots without blocking the render thread (#641).
        while let Some(mut snap) = meta_poller.try_recv() {
            if snap.generation < meta_poller.generation() {
                continue;
            }
            let now = Instant::now();
            let prev_local: BTreeMap<SessionId, (Option<u64>, AgentActivity)> = state
                .sessions
                .iter()
                .map(|s| (s.id, (s.memory_bytes, s.activity)))
                .collect();
            for s in &mut snap.sessions {
                if let Some(&(mem, act)) = prev_local.get(&s.id) {
                    s.memory_bytes = mem;
                    s.activity = act;
                }
            }
            if snap.sessions.len() != state.sessions.len()
                || snap.sessions.iter().zip(&state.sessions).any(|(a, b)| {
                    a.id != b.id
                        || a.state != b.state
                        || a.child_pid != b.child_pid
                        || a.agent_name != b.agent_name
                        || a.mark != b.mark
                        || a.names != b.names
                })
            {
                state.sessions = snap.sessions;
                needs_draw = true;
            }
            if let Some(directory) = snap.directory
                && state.directory != directory
            {
                state.directory = directory;
                needs_draw = true;
            }
            daemon.seen = snap.seen;
            daemon.reported_activity = snap.reported_activity;

            let focused_id = state.panes.focused();
            let live_ids: BTreeSet<SessionId> = state.sessions.iter().map(|s| s.id).collect();
            tracker.prune(&live_ids);
            for s in &mut state.sessions {
                let has_wait = pane_has_pending_wait(s.pane_id.as_deref(), &snap.waits);
                // A pane outside the active tab keeps its last screen, but it is frozen, not evidence.
                let screen = holders
                    .contains_key(&s.id)
                    .then(|| state.screens.get(&s.id))
                    .flatten();
                let reported = daemon.reported_activity.get(&s.id).copied();
                let act = tracker.observe_with_reported(
                    s.id,
                    &s.state,
                    screen,
                    reported,
                    has_wait,
                    focused_id == Some(s.id),
                    now,
                );
                if s.activity != act {
                    s.activity = act;
                    needs_draw = true;
                }
            }
            // What another client already looked at is not new here either (#71).
            for s in &state.sessions {
                if let Some(&at) = daemon.seen.get(&s.id) {
                    tracker.apply_seen(s.id, at);
                }
            }
            for session in tracker.take_seen_here() {
                meta_poller.mark_seen(session);
            }
            let entered = tracker.take_entered();
            // The first look at the sessions is not news: only what starts waiting afterwards is.
            if attention_ready && state.tui.attention_notify {
                for sid in entered {
                    if let Some(s) = state.session_by_id(sid)
                        && tracker.unseen_sessions().contains(&sid)
                    {
                        notify_attention(s);
                    }
                }
            }
            attention_ready = true;
            let new_unseen = tracker.unseen_sessions().clone();
            if state.unseen_attention != new_unseen {
                state.unseen_attention = new_unseen;
                needs_draw = true;
            }
        }

        // Periodic lightweight local UI checks (every 1.5s): focused holder memory + active overlays.
        if last_meta_refresh.elapsed() >= IDLE_TIMER_INTERVAL {
            let now = Instant::now();
            if let Some(fid) = state.panes.focused()
                && let Some(h) = holders.get_mut(&fid)
            {
                let mem = h.refresh_memory_bytes();
                if let Some(s) = state.sessions.iter_mut().find(|s| s.id == fid)
                    && s.memory_bytes != mem
                {
                    s.memory_bytes = mem;
                    needs_draw = true;
                }
            }
            needs_draw |= remote_poller.tick(&mut daemon, &mut state);
            // Presence and age move on their own: keep the open Hosts modal current.
            if state.overlay == OverlayMode::Machines {
                needs_draw |= refresh_network(&mut daemon, &mut state);
                if state.network.tab == network::Tab::Clients {
                    let socket = poimen_daemon::socket_path(&runtime_dir);
                    needs_draw |= refresh_clients(&socket, &mut state);
                }
            }
            if state.overlay == OverlayMode::Plugins {
                let before = state.plugins.clone();
                state.plugins.refresh(&mut |r| daemon.call(r));
                needs_draw |= before != state.plugins;
            }
            if let Some(notice) = notices.poll(&mut |r| daemon.call(r)) {
                state.status_message = Some(notice);
                needs_draw = true;
            }
            if let Some(path) = state_path.as_deref()
                && last_persist_at.elapsed() >= Duration::from_secs(5)
            {
                let snap = snapshot_tui_state(&state, &tab_layouts, &chat_docks);
                if last_persisted_snapshot.as_ref() != Some(&snap) {
                    let _ = crate::persistence::save_state_atomic(path, &snap);
                    last_persisted_snapshot = Some(snap);
                }
                last_persist_at = now;
            }
            last_meta_refresh = now;
        }

        if let Some(directory) = daemon.pending_directory.take()
            && state.directory != directory
        {
            state.directory = directory;
            needs_draw = true;
        }
        if state.overlay != OverlayMode::Work {
            if work.take().is_some() {
                state.work = Default::default();
            }
        } else if let Some(console) = &mut work {
            needs_draw |= console.tick(&mut state.work, &mut state.overlay_selected);
        }
        if let Some((name, account, thread)) = want_chat.take() {
            needs_draw = true;
            let config = current_cfg.as_ref().map(|c| c.get().config.clone());
            let named = name.map(|n| n.parse::<WorkspaceId>());
            match named.transpose().map(|n| n.or(state.active_workspace)) {
                Err(_) => state.status_message = Some("usage: :chat [workspace]".into()),
                Ok(None) => state.status_message = Some("no workspace, use :chat w1".into()),
                Ok(Some(workspace)) => {
                    if Some(workspace) != state.active_workspace {
                        let tab = state
                            .sessions
                            .iter()
                            .filter(|s| s.workspace == Some(workspace))
                            .find_map(|s| s.tab)
                            .or_else(|| {
                                state
                                    .directory
                                    .keys()
                                    .filter(|entry| entry.workspace == workspace)
                                    .find_map(|e| e.tab)
                            });
                        if let Some(tab) = tab {
                            switch_to_tab(&mut state, &mut tab_layouts, tab, None);
                        } else {
                            if let Some(tab) = state.active_tab.take() {
                                tab_layouts.insert(tab, std::mem::take(&mut state.panes));
                            }
                            state.panes = PaneLayout::default();
                            state.active_workspace = Some(workspace);
                        }
                    }
                    let cwd = active_workspace_cwd(&state).or_else(|| std::env::current_dir().ok());
                    let socket = poimen_daemon::socket_path(&runtime_dir);
                    let dock = chat_docks.entry(state.active_workspace).or_insert_with(|| {
                        crate::chat::ChatDock::new(socket, state.host_label.clone())
                    });
                    dock.browse(
                        workspace.to_string(),
                        cwd.unwrap_or_default(),
                        &config.unwrap_or_default(),
                        account,
                    );
                    if let Some(thread) = thread {
                        dock.enter(thread);
                    }
                    router.focus = FocusMode::Pty;
                    router.prefix_armed = false;
                    state.overlay = OverlayMode::None;
                    guard.set_paste(true);
                }
            }
        }
        for (workspace, dock) in &mut chat_docks {
            needs_draw |= dock.tick() && *workspace == state.active_workspace;
        }
        if let Some((machine, target, write)) = want_remote.take() {
            begin_remote(
                &mut daemon,
                &mut state,
                &mut remote_pending,
                &machine,
                &target,
                write,
            );
            needs_draw = true;
        }
        if state.overlay != OverlayMode::Remote {
            // Leaving the modal leaves the terminal (it keeps running on its machine).
            remote_term = None;
            remote_pending = None;
        } else {
            if let Some(rx) = &remote_pending {
                match rx.try_recv() {
                    Ok(Ok(term)) => {
                        state.remote.writable = term.writable();
                        state.remote.note.clear();
                        remote_term = Some(term);
                        remote_pending = None;
                        needs_draw = true;
                    }
                    Ok(Err(e)) => {
                        state.remote.note = e;
                        remote_pending = None;
                        needs_draw = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => remote_pending = None,
                }
            }
            if let Some(term) = &mut remote_term {
                if let Ok((w, h)) = crossterm::terminal::size() {
                    let (cols, rows) = crate::layout::remote_fit(w, h);
                    term.fit(cols, rows);
                }
                if let Some(screen) = term.take_screen() {
                    state.remote.screen = Some(screen);
                    needs_draw = true;
                }
                if let Some(why) = term.ended()
                    && !state.remote.note.starts_with(&why)
                {
                    state.remote.note = format!("{why} - Ctrl-\\ to leave");
                    needs_draw = true;
                }
            }
        }
        if state.overlay != OverlayMode::Machines {
            state.network.screen = Screen::Menu;
            state.pending_confirm = None;
            host_probes = None;
        } else if state.network.tab == Tab::Hosts
            && host_probes.is_none()
            && state.machine_rows.len() > 1
            && let Some(cfg) = &current_cfg
        {
            host_probes = Some(probe_hosts(&cfg.get().config));
        }
        if let Some(rx) = &host_probes {
            for (index, presence) in rx.try_iter() {
                if let Some(row) = state.machine_rows.get_mut(index) {
                    row.presence = presence;
                    needs_draw = true;
                }
            }
        }
        if let Some(studio) = accounts_studio.as_mut() {
            needs_draw |= studio.poll_login();
            for upd in accounts_rx.try_iter() {
                needs_draw = true;
                match upd {
                    AccountsUpdate::Quota(Ok(reports)) => studio.apply_quota_reports(reports),
                    AccountsUpdate::Quota(Err(e)) => studio.apply_quota_error(e),
                    AccountsUpdate::History(period, Ok(history)) => {
                        studio.apply_history_report(period, history)
                    }
                    AccountsUpdate::History(_, Err(e)) => studio.apply_history_error(e),
                }
            }
        } else {
            for _ in accounts_rx.try_iter() {}
        }
        if let Some(studio) = fanout.as_mut() {
            for update in fanout_rx.try_iter() {
                needs_draw = true;
                studio.apply(update);
            }
            // No watch resource: look again every 2 s while it is open.
            if let Some(id) = studio.shown().map(|f| f.fanout)
                && fanout_refreshed.elapsed() >= Duration::from_secs(2)
            {
                fanout_refreshed = Instant::now();
                crate::fanout::spawn(
                    poimen_daemon::socket_path(&runtime_dir),
                    fanout_tx.clone(),
                    crate::fanout::FanoutUpdate::Info,
                    move |c, until| poimen_sdk::fanout::get(c, id, until),
                );
            }
        } else {
            // A publication outlives the view: say how it ended.
            for update in fanout_rx.try_iter() {
                if let crate::fanout::FanoutUpdate::Picked(_, result) = update {
                    needs_draw = true;
                    state.status_message = Some(match result {
                        Ok((_, url)) => format!("fan-out published {url}"),
                        Err(e) => format!("fan-out pick: {e}"),
                    });
                }
            }
        }
        guard.set_paste(
            actions.is_some()
                || closing.is_some()
                || router.editing_label()
                || state.overlay == OverlayMode::Machines
                || accounts_studio.is_some()
                || fanout.is_some()
                || chat_docks
                    .get(&state.active_workspace)
                    .is_some_and(|dock| dock.focused()),
        );
        if let Some(job) = &network_job {
            let update = match job.try_recv() {
                Ok(update) => Some(update),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Update::Done("Network worker stopped.".into()))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(update) = update {
                needs_draw = true;
                if !matches!(update, Update::Code(_)) {
                    network_job = None;
                }
                if let Screen::Busy(message) = &mut state.network.screen {
                    match update {
                        Update::Code(code) => {
                            *message = format!(
                                "Compare code {code} on the other machine. Waiting for approval..."
                            )
                        }
                        Update::Report(title, text, copy) => {
                            state.network.report(title, text, copy)
                        }
                        Update::Done(message) => {
                            state.network.screen = Screen::Menu;
                            state.network.note = message;
                            refresh_network(&mut daemon, &mut state);
                            state.overlay_selected = state.network.initial_row();
                        }
                    }
                } else if let Update::Done(message) = update {
                    state.status_message = Some(message);
                }
            }
        }
        state.focus = router.focus;
        state.prefix_armed = router.prefix_armed;
        state.leader_seq = router.leader_seq.clone();
        state.command_input = router.command_line();
        state.filter_input = router.filter_input.clone();
        {
            let before_count = state.attention.active_count();
            let before_threads = state.sidebar.chat_threads.clone();
            refresh_attention_inbox(&mut state, &chat_docks);
            if state.attention.active_count() != before_count
                || state.sidebar.chat_threads != before_threads
            {
                needs_draw = true;
            }
        }

        if needs_draw {
            if state.tree_selected > 0 && matches!(router.focus, FocusMode::Nav | FocusMode::Filter)
            {
                state.tree_selected = state
                    .tree_selected
                    .min(state.tree_rows().len().saturating_sub(1));
            }
            state.overlay_selected = state
                .overlay_selected
                .min(state.overlay_len().saturating_sub(1));
            let mut layout_metrics = LayoutMetrics::default();
            guard
                .terminal
                .draw(|f| {
                    last_terminal_area = f.area();
                    let ascii = state.effective_ascii();
                    let active_thread = chat_docks
                        .get(&state.active_workspace)
                        .is_some_and(|dock| dock.active_thread());
                    let mut tool_area = || crate::layout::tool_area(f, &state, active_thread);
                    if let Some(studio) = fanout.as_ref() {
                        let area = tool_area();
                        studio.render(f, area, ascii);
                    } else if let Some(studio) = accounts_studio.as_mut() {
                        let area = tool_area();
                        studio.render(f, area, ascii);
                    } else if let Some(studio) = config_studio.as_mut() {
                        let area = tool_area();
                        let mut live_cfg = current_cfg
                            .as_ref()
                            .map(|c| c.get().config.clone())
                            .unwrap_or_default();
                        live_cfg.theme = state.theme.clone();
                        live_cfg.keymap = state.keymap.clone();
                        live_cfg.tui = state.tui.clone();
                        studio.render(f, area, &live_cfg, ascii);
                    } else if let Some(rs_studio) = roles_skills_studio.as_ref() {
                        let area = tool_area();
                        rs_studio.render(f, area, ascii);
                    } else if let Some(ops) = ops_studio.as_ref() {
                        let area = tool_area();
                        ops.render(f, area, ascii);
                    } else if let Some(studio) = patterns_studio.as_mut() {
                        let area = tool_area();
                        studio.render(f, area, ascii);
                    } else {
                        layout_metrics = if actions.is_none()
                            && closing.is_none()
                            && !router.editing_label()
                            && state.overlay == OverlayMode::None
                            && let Some(dock) = chat_docks.get_mut(&state.active_workspace)
                        {
                            let mut m = dock.draw(f, &state);
                            if state.summary.open && !dock.shell_visible() {
                                crate::layout::render_summary_overlay(f, f.area(), &state, &mut m);
                            }
                            m
                        } else {
                            render_with_layout(f, &state)
                        };
                        if let Some(menu) = &actions {
                            menu.render(f, &state, &mut layout_metrics);
                        } else if let Some(prompt) = &closing {
                            if daemon.close_empty {
                                prompt.render(f, &state, &mut layout_metrics);
                            } else {
                                dialog::unavailable(f, &state, &mut layout_metrics);
                            }
                        } else if let Some(target) = router.rename_target() {
                            dialog::rename(
                                f,
                                &state,
                                &mut layout_metrics,
                                target,
                                &router.command_input,
                                rename_error.as_deref(),
                            );
                        }
                    }
                })
                .map_err(|e| format!("draw error: {e}"))?;
            needs_draw = false;

            for &(sid, rect) in &layout_metrics.panes {
                let new_size = (rect.height.max(1), rect.width.max(1));
                if last_pane_sizes.get(&sid).copied() != Some(new_size) {
                    last_pane_sizes.insert(sid, new_size);
                    if let Some(h) = holders.get_mut(&sid)
                        && h.resize_if_needed(new_size.0, new_size.1).unwrap_or(false)
                    {
                        dirty_panes.insert(sid);
                    }
                }
            }
            last_layout = layout_metrics;
        }

        let has_active_polled_surface = work.is_some()
            || remote_term.is_some()
            || remote_pending.is_some()
            || host_probes.is_some()
            || committing.is_some()
            || accounts_studio.is_some()
            || fanout.is_some()
            || network_job.is_some()
            || chat_docks.contains_key(&state.active_workspace);
        let wait_timeout = if needs_draw {
            Duration::ZERO
        } else {
            frame_sched.next_timeout(
                !dirty_panes.is_empty(),
                has_active_polled_surface,
                last_meta_refresh + IDLE_TIMER_INTERVAL,
                Instant::now(),
            )
        };
        let has_event = if drain_input {
            // Drain any remaining events already buffered inside crossterm's userspace queue from
            // a multi-key burst before going back to OS `poll(2)`, while still giving an in-flight
            // escape sequence (e.g. `F9` `\x1b[20~`) enough time to assemble completely.
            let ready =
                event::poll(Duration::from_millis(15)).map_err(|e| format!("poll error: {e}"))?;
            if !ready {
                drain_input = false;
            }
            ready
        } else {
            let wake = ui_wakeup
                .wait_for_input_or_wake(wait_timeout)
                .map_err(|e| format!("poll error: {e}"))?;
            wake == WakeResult::Terminal
                && event::poll(Duration::from_millis(15)).map_err(|e| format!("poll error: {e}"))?
        };
        if has_event {
            drain_input = true;
            pending_rpc_check = Some(daemon.next_id);
            let mut event = event::read().map_err(|e| format!("read event: {e}"))?;
            if closing.is_some() && !matches!(event, Event::Resize(..)) {
                if let Some(confirm) = close_decision(&event, &last_layout, state.tui.mouse)
                    && let Some(prompt) = closing.take()
                {
                    if confirm && daemon.close_empty {
                        close_group(
                            &mut daemon,
                            &runtime_dir,
                            &mut state,
                            &mut tab_layouts,
                            &mut holders,
                            &mut last_pane_sizes,
                            &mut dirty_panes,
                            prompt,
                        );
                        if state.sessions.is_empty() {
                            router.focus = FocusMode::Nav;
                            state.sidebar_open = true;
                        }
                    }
                    needs_draw = true;
                }
                continue;
            }
            if let Some(studio) = fanout.as_mut()
                && !matches!(event, Event::Resize(..))
            {
                if matches!(event, Event::Mouse(..)) && !state.tui.mouse {
                    continue;
                }
                use crate::fanout::{FanoutEffect as E, FanoutUpdate as U, spawn};
                use poimen_sdk::fanout as call;
                needs_draw = true;
                let socket = poimen_daemon::socket_path(&runtime_dir);
                let tx = fanout_tx.clone();
                let effect = studio.handle_event(&event);
                // After the key, which may have chosen another fan-out.
                let shown = studio.shown().map(|f| (f.fanout, f.workspace.clone()));
                let id = shown.as_ref().map(|(id, _)| *id).unwrap_or_default();
                // The answers of a pick or discard come back to this ask only.
                let ask = studio.ask_id();
                match effect {
                    E::Stay => {}
                    E::Close => {
                        fanout = None;
                        router.focus = FocusMode::Pty;
                    }
                    E::OpenChat(thread) => {
                        want_chat = Some((shown.map(|(_, w)| w), None, Some(thread)));
                        fanout = None;
                        router.focus = FocusMode::Pty;
                    }
                    E::ShowDiff(n) => {
                        let found = studio.shown().and_then(|f| {
                            let path = f
                                .attempts
                                .iter()
                                .find(|a| a.index == n)
                                .and_then(|a| a.worktree.clone())?;
                            Some((path, f.base_rev.clone()))
                        });
                        if let Some((path, base_rev)) = found {
                            fanout = None;
                            show_worktree_changes(
                                &runtime_dir,
                                &mut state,
                                &mut changes_loader,
                                Path::new(&path),
                                Some(base_rev),
                            );
                        }
                    }
                    E::PreviewPick(n) => spawn(
                        socket,
                        tx,
                        move |r| U::PickPreview(ask, r),
                        move |c, until| {
                            call::pick_preview(c, id, n, call::Wanted::default(), until)
                        },
                    ),
                    E::ConfirmPick(token) => {
                        if let Some(&[n]) = studio.asked() {
                            crate::fanout::publish(socket, tx, id, n, (ask, token));
                        }
                    }
                    E::PreviewDiscard(attempts) => spawn(
                        socket,
                        tx,
                        move |r| U::DiscardPreview(ask, r),
                        move |c, until| call::discard_preview(c, id, &attempts, until),
                    ),
                    E::ConfirmDiscard(token) => {
                        let attempts = studio.asked().unwrap_or_default().to_vec();
                        spawn(
                            socket,
                            tx,
                            move |r| U::Discarded(ask, r),
                            move |c, until| call::discard(c, id, &attempts, &token, until),
                        )
                    }
                    E::Cancel => spawn(socket, tx, U::Done, move |c, until| {
                        call::cancel(c, id, until)
                    }),
                    E::Refresh if shown.is_some() => {
                        spawn(socket, tx, U::Info, move |c, until| call::get(c, id, until))
                    }
                    E::Refresh => {
                        let workspace = state.active_workspace.map(|w| w.to_string());
                        spawn(socket, tx, U::Listed, move |c, until| {
                            call::list(c, workspace.as_deref(), until)
                        })
                    }
                    E::Start(form) => {
                        let workspace = state
                            .active_workspace
                            .or_else(|| state.active_session().and_then(|s| s.workspace));
                        // Where new threads of the focused pane work; never a guess.
                        let cwd = active_workspace_cwd(&state).and_then(|p| p.canonicalize().ok());
                        match (workspace, cwd) {
                            (None, _) => studio.apply(U::Started(Err(
                                "no_workspace: open or focus a workspace first".into(),
                            ))),
                            (_, None) => studio.apply(U::Started(Err(
                                "no_directory: focus a terminal pane inside the repository; \
                                 the fan-out starts from its directory"
                                    .into(),
                            ))),
                            (Some(workspace), Some(cwd)) => {
                                let checks = form
                                    .checks
                                    .map(|c| vec!["sh".into(), "-c".into(), c])
                                    .unwrap_or_default();
                                let cwd = poimen_sdk::git::GitPath::new(cwd.as_os_str().as_bytes());
                                spawn(socket, tx, U::Started, move |c, until| {
                                    call::start(
                                        c,
                                        &workspace.to_string(),
                                        Uuid::now_v7(),
                                        cwd,
                                        &form.task,
                                        form.attempts,
                                        checks,
                                        until,
                                    )
                                })
                            }
                        }
                    }
                }
                continue;
            }
            if let Some(studio) = config_studio.as_mut()
                && !matches!(event, Event::Resize(..))
            {
                needs_draw = true;
                let mut live_cfg = current_cfg
                    .as_ref()
                    .map(|c| c.get().config.clone())
                    .unwrap_or_default();
                live_cfg.theme = state.theme.clone();
                live_cfg.keymap = state.keymap.clone();
                live_cfg.tui = state.tui.clone();
                match studio.input(&event, &live_cfg, state.tui.mouse) {
                    crate::config_studio::ConfigEffect::None => {}
                    crate::config_studio::ConfigEffect::Close => {
                        config_studio = None;
                        state.overlay = OverlayMode::None;
                    }
                    crate::config_studio::ConfigEffect::Reload => {
                        if let Some(root) = cfg_root.as_deref() {
                            reload_config_quiet(
                                &mut state,
                                &mut current_cfg,
                                &mut router,
                                &mut guard,
                                root,
                                project_cfg.as_deref(),
                                euid,
                            );
                        }
                        let resolved = current_cfg.as_ref().map(|c| c.get());
                        let fallback = resolved
                            .as_ref()
                            .map(|r| r.config.clone())
                            .unwrap_or_default();
                        studio.refresh_diagnostics(resolved, &fallback, last_config_error.clone());
                        studio.status = Some("Reloaded configuration from disk.".into());
                    }
                    crate::config_studio::ConfigEffect::ApplyAndSave {
                        edits,
                        layout_preset,
                    } => {
                        for edit in &edits {
                            match *edit {
                                poimen_config::UserPrefEdit::ThemePreset(p) => {
                                    state.theme.preset = p;
                                }
                                poimen_config::UserPrefEdit::ColorDepth(d) => {
                                    state.theme.color_depth = d;
                                }
                                poimen_config::UserPrefEdit::KeymapProfile(p) => {
                                    state.keymap.profile = p;
                                    router.set_keymap(state.keymap.clone());
                                }
                                poimen_config::UserPrefEdit::LayoutPreset(p) => {
                                    state.tui.layout_preset = p;
                                }
                                poimen_config::UserPrefEdit::BorderStyle(b) => {
                                    state.tui.border_style = b;
                                }
                                poimen_config::UserPrefEdit::ShowTabBar(t) => {
                                    state.tui.show_tab_bar = t;
                                }
                                poimen_config::UserPrefEdit::ShowFooter(f) => {
                                    state.tui.show_footer = f;
                                }
                                poimen_config::UserPrefEdit::AsciiOnly(a) => {
                                    state.tui.ascii_only = a;
                                }
                                poimen_config::UserPrefEdit::Mouse(m) => {
                                    state.tui.mouse = m;
                                    guard.set_mouse_enabled(m);
                                }
                            }
                        }
                        if let Some(preset) = layout_preset {
                            match preset {
                                poimen_config::LayoutPreset::Standard => {
                                    state.sidebar_open = true;
                                    state.tui.show_tab_bar = None;
                                    state.tui.sidebar_width = None;
                                }
                                poimen_config::LayoutPreset::Focus => {
                                    state.sidebar_open = false;
                                    state.tui.show_tab_bar = Some(false);
                                    state.summary.close();
                                }
                                poimen_config::LayoutPreset::Wide => {
                                    state.sidebar_open = true;
                                    state.tui.show_tab_bar = Some(true);
                                    state.tui.sidebar_width = Some(30);
                                }
                                poimen_config::LayoutPreset::Review => {
                                    state.sidebar_open = true;
                                    state.tui.sidebar_width = Some(24);
                                    state.tui.show_footer = true;
                                }
                            }
                        }
                        if let Some(root) = cfg_root.as_deref() {
                            match poimen_config::edit_user_prefs(&user_file(root), edits) {
                                Ok(_) => {
                                    last_config_error = None;
                                    reload_config_quiet(
                                        &mut state,
                                        &mut current_cfg,
                                        &mut router,
                                        &mut guard,
                                        root,
                                        project_cfg.as_deref(),
                                        euid,
                                    );
                                    studio.status =
                                        Some("Applied live & saved to config.toml.".into());
                                }
                                Err(e) => {
                                    let msg = format!("save failed: {e}");
                                    last_config_error = Some(msg.clone());
                                    studio.status = Some(msg);
                                }
                            }
                        } else {
                            studio.status = Some("Applied live (no user config directory).".into());
                        }
                        let resolved = current_cfg.as_ref().map(|c| c.get());
                        let mut fallback = resolved
                            .as_ref()
                            .map(|r| r.config.clone())
                            .unwrap_or_default();
                        fallback.theme = state.theme.clone();
                        fallback.keymap = state.keymap.clone();
                        fallback.tui = state.tui.clone();
                        studio.refresh_diagnostics(resolved, &fallback, last_config_error.clone());
                    }
                }
                continue;
            }
            if let Some(studio) = accounts_studio.as_mut()
                && !matches!(event, Event::Resize(..))
            {
                needs_draw = true;
                match studio.handle_event(&event, state.tui.mouse) {
                    crate::accounts_studio::AccountsEffect::Stay => {}
                    crate::accounts_studio::AccountsEffect::Close => {
                        accounts_studio = None;
                        state.overlay = OverlayMode::None;
                        router.focus = FocusMode::Pty;
                    }
                    crate::accounts_studio::AccountsEffect::OpenThreads { account, transfer } => {
                        if transfer {
                            let result = chat_docks
                                .get_mut(&state.active_workspace)
                                .ok_or("Focus a source conversation first.")
                                .and_then(|dock| dock.transfer(account));
                            if let Err(message) = result {
                                studio.notice = message.to_owned();
                                continue;
                            }
                        } else {
                            want_chat = Some((None, Some(account), None));
                        }
                        accounts_studio = None;
                        state.overlay = OverlayMode::None;
                        router.focus = FocusMode::Pty;
                    }
                    crate::accounts_studio::AccountsEffect::RefreshQuota { account, refresh } => {
                        spawn_accounts_quota_fetch(
                            poimen_daemon::socket_path(&runtime_dir),
                            account,
                            refresh,
                            accounts_tx.clone(),
                        );
                    }
                    crate::accounts_studio::AccountsEffect::LoadHistory {
                        account,
                        range,
                        granularity,
                    } => {
                        spawn_accounts_history_fetch(
                            poimen_daemon::socket_path(&runtime_dir),
                            account,
                            studio.period,
                            range,
                            granularity,
                            accounts_tx.clone(),
                        );
                    }
                    crate::accounts_studio::AccountsEffect::AccountsChanged { message } => {
                        state.status_message = Some(message);
                        spawn_accounts_quota_fetch(
                            poimen_daemon::socket_path(&runtime_dir),
                            None,
                            false,
                            accounts_tx.clone(),
                        );
                    }
                }
                continue;
            }
            let mut dock_accounts = false;
            let is_prefix_key = matches!(
                &event,
                Event::Key(k) if k.kind != KeyEventKind::Release && router.matches_prefix(*k)
            );
            let is_summary_key = matches!(
                &event,
                Event::Key(k)
                    if k.kind != KeyEventKind::Release
                        && k.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(k.code, KeyCode::Char('i' | 'I'))
            );
            let is_palette_hatch = matches!(
                &event,
                Event::Key(k) if crate::focus::is_palette_escape_hatch(*k)
            );
            if is_palette_hatch && actions.is_none() && closing.is_none() && !router.editing_label()
            {
                state.overlay = OverlayMode::None;
                state.summary.close();
                actions = Some(crate::layout::actions::Menu::from_state(&state));
                state.status_message = None;
                needs_draw = true;
                continue;
            }
            let chat_has_focus = chat_docks
                .get(&state.active_workspace)
                .is_some_and(|d| d.focused());
            let summary_modal_active = state.summary.open
                && state.overlay == OverlayMode::None
                && actions.is_none()
                && closing.is_none()
                && !router.editing_label()
                && (!state
                    .summary
                    .is_docked(last_terminal_area, state.panes.pane_count())
                    || chat_has_focus);

            if is_summary_key
                && state.overlay == OverlayMode::None
                && actions.is_none()
                && closing.is_none()
                && !router.editing_label()
                && patterns_studio.is_none()
                && roles_skills_studio.is_none()
                && ops_studio.is_none()
                && accounts_studio.is_none()
                && config_studio.is_none()
                && fanout.is_none()
            {
                state.summary.toggle();
                if state.summary.open {
                    state.summary.cwd =
                        active_workspace_cwd(&state).map(|p| p.display().to_string());
                }
                needs_draw = true;
                continue;
            }

            if summary_modal_active {
                match &event {
                    Event::Key(k) if k.kind != KeyEventKind::Release => {
                        match k.code {
                            KeyCode::Esc | KeyCode::Char('q') => state.summary.close(),
                            KeyCode::Char('z') => state.summary.toggle_zoom(),
                            KeyCode::Down | KeyCode::Char('j') => state.summary.scroll_by(1),
                            KeyCode::Up | KeyCode::Char('k') => state.summary.scroll_by(-1),
                            KeyCode::PageDown => state.summary.scroll_by(10),
                            KeyCode::PageUp => state.summary.scroll_by(-10),
                            KeyCode::Home | KeyCode::Char('g') => state.summary.scroll = 0,
                            KeyCode::End | KeyCode::Char('G') => {
                                state.summary.scroll = usize::MAX / 2;
                            }
                            _ => {}
                        }
                        needs_draw = true;
                        continue;
                    }
                    Event::Mouse(m) if state.tui.mouse => match m.kind {
                        MouseEventKind::ScrollDown => {
                            state.summary.scroll_by(3);
                            needs_draw = true;
                            continue;
                        }
                        MouseEventKind::ScrollUp => {
                            state.summary.scroll_by(-3);
                            needs_draw = true;
                            continue;
                        }
                        MouseEventKind::Down(MouseButton::Left) => {
                            match last_layout.hit_test(m.column, m.row) {
                                Some(HitAction::ToggleSummary) => {
                                    state.summary.close();
                                    needs_draw = true;
                                    continue;
                                }
                                Some(HitAction::OpenChangesOverlay)
                                | Some(HitAction::FocusAgent(_))
                                | Some(HitAction::FocusThread(_)) => {
                                    state.summary.close();
                                }
                                _ => continue,
                            }
                        }
                        _ => continue,
                    },
                    _ => {}
                }
            }

            if !matches!(event, Event::Resize(..))
                && !is_prefix_key
                && !is_summary_key
                && !summary_modal_active
                && actions.is_none()
                && !router.editing_label()
                && patterns_studio.is_none()
                && roles_skills_studio.is_none()
                && ops_studio.is_none()
                && state.overlay == OverlayMode::None
                && !matches!(router.focus, FocusMode::Command | FocusMode::Filter)
                && !router.prefix_armed
                && router.leader_seq.is_empty()
                && let Some(dock) = chat_docks.get_mut(&state.active_workspace)
            {
                if state.tui.mouse
                    && let Event::Mouse(m) = event
                {
                    match m.kind {
                        MouseEventKind::Down(MouseButton::Left) => {
                            dock_drag = dock.border_at(m.column, m.row);
                        }
                        MouseEventKind::Drag(MouseButton::Left) if dock_drag.is_some() => {
                            if let Some(path) = dock_drag.as_deref() {
                                dock.drag_border(path, m.column, m.row);
                                needs_draw = true;
                                continue;
                            }
                        }
                        MouseEventKind::Up(MouseButton::Left) if dock_drag.is_some() => {
                            dock_drag = None;
                            continue;
                        }
                        _ => {}
                    }
                }
                use crate::chat::DockEvent;
                let was_chat = dock.focused();
                let outcome = dock.event(&event, state.tui.mouse);
                if was_chat != dock.focused() && router.focus == FocusMode::Nav {
                    router.focus = FocusMode::Pty;
                }
                match outcome {
                    DockEvent::Shell => {}
                    DockEvent::Consumed => {
                        needs_draw = true;
                        continue;
                    }
                    DockEvent::Navigation => {
                        router.focus = FocusMode::Nav;
                        needs_draw = true;
                        continue;
                    }
                    DockEvent::Accounts => dock_accounts = true,
                    DockEvent::Copy(text) => {
                        dock.clipboard_note(copy_to_terminal(guard.terminal.backend_mut(), text));
                        needs_draw = true;
                        continue;
                    }
                }
            }
            if state.overlay == OverlayMode::Machines {
                let key = match &event {
                    Event::Key(k) if k.kind != KeyEventKind::Release => Some(*k),
                    Event::Paste(text) => {
                        state.network.paste(text);
                        needs_draw = true;
                        None
                    }
                    Event::Mouse(m)
                        if state.tui.mouse && m.kind == MouseEventKind::Down(MouseButton::Left) =>
                    {
                        match last_layout.hit_test(m.column, m.row) {
                            Some(HitAction::NetworkTab(tab)) => {
                                network::select(&mut state, tab);
                                needs_draw = true;
                                None
                            }
                            Some(HitAction::NetworkRow(row)) => {
                                state.overlay_selected = row;
                                state.pending_confirm = None;
                                Some(KeyCode::Enter.into())
                            }
                            Some(HitAction::NetworkKey(code)) => Some(code.into()),
                            _ => None,
                        }
                    }
                    Event::Mouse(m)
                        if state.tui.mouse
                            && matches!(state.network.screen, Screen::Report { .. }) =>
                    {
                        match m.kind {
                            MouseEventKind::ScrollDown => Some(KeyCode::Down.into()),
                            MouseEventKind::ScrollUp => Some(KeyCode::Up.into()),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(key) = key {
                    needs_draw = true;
                    let effect = network::key(&mut state, key);
                    if state.network.tab == network::Tab::Clients
                        && matches!(state.network.screen, Screen::Menu)
                    {
                        refresh_clients(&poimen_daemon::socket_path(&runtime_dir), &mut state);
                    }
                    event = if matches!(effect, Effect::Pass) {
                        Event::Key(key)
                    } else {
                        Event::FocusLost
                    };
                    match effect {
                        Effect::Pass | Effect::Handled => {}
                        Effect::Ssh => {
                            if let Screen::Ssh(form) = &state.network.screen {
                                match form.command(&state.fleet.rows, poimen_exe, &runtime_dir) {
                                    Err(message) => state.network.note = message.into(),
                                    Ok(command) => {
                                        (guard, state.network.note) = guard.run_ssh(command)?;
                                    }
                                }
                            }
                        }
                        Effect::Answer(who, approve) => {
                            answer_and_refresh(&mut daemon, &mut state, &who, approve)
                        }
                        Effect::Revoke(workspace, id) => {
                            let socket = poimen_daemon::socket_path(&runtime_dir);
                            state.network.note = revoke_client(&socket, workspace, id);
                            state.network.screen = Screen::Menu;
                            refresh_clients(&socket, &mut state);
                        }
                        Effect::Sidebar => {
                            state.remote_tree.hidden = !state.remote_tree.hidden;
                            remote_poller.last = None;
                        }
                        Effect::Copy(text) => {
                            state.network.note =
                                copy_to_terminal(guard.terminal.backend_mut(), text);
                        }
                        Effect::Save(edit) => {
                            let saved = cfg_root
                                .as_deref()
                                .ok_or_else(|| "No user config directory.".to_string())
                                .and_then(|root| {
                                    poimen_config::mesh::edit_mesh_options(&user_file(root), [edit])
                                        .map_err(|e| e.to_string())
                                });
                            match saved {
                                Ok(written) => {
                                    let mesh = &mut state.network.mesh;
                                    mesh.enabled = written.enabled;
                                    mesh.relays = written.relays;
                                    mesh.bind = written.bind;
                                    mesh.port = written.port;
                                    mesh.advertise = written.advertise;
                                    state.network.screen = Screen::Menu;
                                    state.network.restart = true;
                                    state.network.note.clear();
                                    if let Some(root) = cfg_root.as_deref() {
                                        reload_config_quiet(
                                            &mut state,
                                            &mut current_cfg,
                                            &mut router,
                                            &mut guard,
                                            root,
                                            project_cfg.as_deref(),
                                            euid,
                                        );
                                    }
                                }
                                Err(e) => state.network.note = e,
                            }
                        }
                        Effect::Request(_) | Effect::Read(_) => {
                            if network_job.is_none() {
                                state.network.screen = Screen::Busy("Contacting Poimen...".into());
                                state.network.note.clear();
                                network_job =
                                    Some(network::start(effect, &runtime_dir, poimen_exe));
                            } else {
                                state.network.note =
                                    "Another network operation is still running.".into();
                            }
                        }
                    }
                }
            }

            let pending_action: Option<Action> = match event {
                _ if dock_accounts => Some(Action::OpenAccountsOverlay),
                ref input if actions.is_some() && !matches!(input, Event::Resize(..)) => {
                    let result = actions
                        .as_mut()
                        .and_then(|menu| menu.input(input, &last_layout, state.tui.mouse));
                    if result.is_some() {
                        actions = None;
                    }
                    needs_draw = true;
                    result
                }
                ref input if router.editing_label() && !matches!(input, Event::Resize(..)) => {
                    let action = rename_input(&mut router, input, &last_layout, state.tui.mouse);
                    if action.is_some() {
                        needs_draw = true;
                        rename_error = None;
                    }
                    action
                }
                Event::Key(key) => {
                    if key.kind == KeyEventKind::Release {
                        None
                    } else if let Some(rs_studio) = roles_skills_studio.as_mut() {
                        needs_draw = true;
                        let jump = if rs_studio.accepts_nav_switch() {
                            match key.code {
                                KeyCode::Char('M') => Some(Action::OpenMachinesOverlay),
                                KeyCode::Char('N') => Some(Action::OpenNetwork),
                                KeyCode::Char('P') => Some(Action::OpenPatternsOverlay),
                                KeyCode::Char('T') => Some(Action::OpenTasksOverlay),
                                KeyCode::Char('G') => Some(Action::OpenChangesOverlay),
                                KeyCode::Char('?') => Some(Action::OpenHelpOverlay),
                                _ => None,
                            }
                        } else {
                            None
                        };
                        if let Some(next_action) = jump {
                            roles_skills_studio = None;
                            state.overlay = OverlayMode::None;
                            Some(next_action)
                        } else {
                            match rs_studio.handle_key(key) {
                            crate::roles_skills_studio::RolesSkillsEffect::Stay => {}
                            crate::roles_skills_studio::RolesSkillsEffect::Close => {
                                roles_skills_studio = None;
                                if patterns_studio.is_none() && ops_studio.is_none() {
                                    state.overlay = OverlayMode::None;
                                    router.focus = FocusMode::Pty;
                                }
                            }
                            crate::roles_skills_studio::RolesSkillsEffect::OpenEditor {
                                initial,
                                suffix,
                            } => match guard.edit_in_external_editor(&initial, suffix) {
                                Ok(edited) => {
                                    let next_eff = rs_studio.apply_editor_result(edited);
                                    if matches!(
                                        next_eff,
                                        crate::roles_skills_studio::RolesSkillsEffect::ConfigChanged
                                    ) && let Some(root) = cfg_root.as_deref()
                                    {
                                        project_cfg = detect_project_config();
                                        reload_config_quiet(
                                            &mut state,
                                            &mut current_cfg,
                                            &mut router,
                                            &mut guard,
                                            root,
                                            project_cfg.as_deref(),
                                            euid,
                                        );
                                    }
                                }
                                Err(e) => rs_studio.notice = e,
                            },
                            crate::roles_skills_studio::RolesSkillsEffect::ConfigChanged => {
                                if let Some(root) = cfg_root.as_deref() {
                                    project_cfg = detect_project_config();
                                    reload_config_quiet(
                                        &mut state,
                                        &mut current_cfg,
                                        &mut router,
                                        &mut guard,
                                        root,
                                        project_cfg.as_deref(),
                                        euid,
                                    );
                                }
                            }
                            crate::roles_skills_studio::RolesSkillsEffect::RoleCreatedReturn {
                                role_name,
                            } => {
                                roles_skills_studio = None;
                                if let Some(root) = cfg_root.as_deref() {
                                    project_cfg = detect_project_config();
                                    reload_config_quiet(
                                        &mut state,
                                        &mut current_cfg,
                                        &mut router,
                                        &mut guard,
                                        root,
                                        project_cfg.as_deref(),
                                        euid,
                                    );
                                }
                                let fresh_cfg = current_cfg
                                    .as_ref()
                                    .map(|c| c.get().config.clone())
                                    .unwrap_or_default();
                                if let Some(p_studio) = patterns_studio.as_mut() {
                                    p_studio.apply_created_role(role_name.clone(), &fresh_cfg);
                                    p_studio.notice =
                                        format!("Selected newly created role '{role_name}'");
                                } else if let Some(ops) = ops_studio.as_mut() {
                                    ops.apply_created_role(role_name, &fresh_cfg);
                                } else {
                                    state.overlay = OverlayMode::None;
                                    router.focus = FocusMode::Pty;
                                }
                            }
                            crate::roles_skills_studio::RolesSkillsEffect::SpawnAgent {
                                role,
                                skill_overrides,
                                task,
                            } => {
                                let fresh_cfg = current_cfg
                                    .as_ref()
                                    .map(|c| c.get().config.clone())
                                    .unwrap_or_default();
                                roles_skills_studio = None;
                                state.overlay = OverlayMode::None;
                                spawn_role_in_tui(
                                    &mut daemon,
                                    &runtime_dir,
                                    &mut state,
                                    &mut tab_layouts,
                                    &mut router,
                                    &fresh_cfg,
                                    cfg_root.as_deref(),
                                    &role,
                                    skill_overrides,
                                    (!task.is_empty()).then_some(task.as_str()),
                                );
                            }
                        }
                            None
                        }
                    } else if let Some(ops) = ops_studio.as_mut() {
                        needs_draw = true;
                        match ops.handle_key(key) {
                            crate::ops_studio::OpsEffect::Stay => {}
                            crate::ops_studio::OpsEffect::Close => {
                                ops_studio = None;
                                state.overlay = OverlayMode::None;
                                router.focus = FocusMode::Pty;
                            }
                            crate::ops_studio::OpsEffect::Refresh => {
                                refresh_ops_studio(ops, &mut daemon);
                            }
                            crate::ops_studio::OpsEffect::DaemonRequest(req) => {
                                match daemon.call(*req) {
                                    Ok(ResponseBody::Error { message, .. }) => {
                                        ops.notice = message;
                                    }
                                    Ok(_) => {
                                        ops.notice = "Updated".into();
                                        refresh_ops_studio(ops, &mut daemon);
                                    }
                                    Err(e) => ops.notice = e,
                                }
                            }
                            crate::ops_studio::OpsEffect::RunPatternForTask {
                                pattern_name,
                                flow,
                                task_uid,
                                goal,
                            } => {
                                let cwd = std::env::current_dir()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|_| ".".into());
                                match serde_json::to_string(&flow) {
                                    Ok(flow_json) => {
                                        let req = RequestBody::EventRun {
                                            action: poimen_protocol::coordination::EventRunAction::Start {
                                                workspace: ops.workspace,
                                                pattern_name: pattern_name.clone(),
                                                flow_json,
                                                goal,
                                                cwd,
                                                confirm: true,
                                                no_worktree: false,
                                                command_override: None,
                                                task_uid: Some(task_uid),
                                            },
                                        };
                                        match daemon.call(req) {
                                            Ok(ResponseBody::EventRun { data }) => {
                                                let uid = data["run_uid"].as_str().unwrap_or("?");
                                                ops.notice =
                                                    format!("Started {pattern_name} ({uid})");
                                                ops.tab = crate::ops_studio::OpsTab::Runs;
                                                refresh_ops_studio(ops, &mut daemon);
                                            }
                                            Ok(ResponseBody::Error { message, .. }) => {
                                                ops.notice = message;
                                            }
                                            Ok(_) => ops.notice = "Unexpected daemon reply".into(),
                                            Err(e) => ops.notice = e,
                                        }
                                    }
                                    Err(e) => ops.notice = e.to_string(),
                                }
                            }
                            crate::ops_studio::OpsEffect::RunAgentForTask { role, task_prompt } => {
                                let fresh_cfg = current_cfg
                                    .as_ref()
                                    .map(|c| c.get().config.clone())
                                    .unwrap_or_default();
                                ops_studio = None;
                                state.overlay = OverlayMode::None;
                                spawn_role_in_tui(
                                    &mut daemon,
                                    &runtime_dir,
                                    &mut state,
                                    &mut tab_layouts,
                                    &mut router,
                                    &fresh_cfg,
                                    cfg_root.as_deref(),
                                    &role,
                                    BTreeMap::new(),
                                    Some(&task_prompt),
                                );
                            }
                            crate::ops_studio::OpsEffect::RequestNewRole => {
                                let root = cfg_root.clone().unwrap_or_else(|| PathBuf::from("."));
                                let cwd =
                                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                                let active_cfg = current_cfg
                                    .as_ref()
                                    .map(|c| c.get().config.clone())
                                    .unwrap_or_default();
                                let live: Vec<_> = state
                                    .sessions
                                    .iter()
                                    .filter_map(|s| {
                                        Some(crate::roles_skills_studio::LiveAgentRef {
                                            name: s
                                                .agent_name
                                                .clone()
                                                .unwrap_or_else(|| s.id.to_string()),
                                            role: s.agent_role.clone()?,
                                        })
                                    })
                                    .collect();
                                match crate::roles_skills_studio::RolesSkillsStudio::open_new_role_modal(
                                    &root,
                                    &cwd,
                                    &active_cfg,
                                    live,
                                ) {
                                    Ok(modal) => roles_skills_studio = Some(modal),
                                    Err(e) => ops.notice = e,
                                }
                            }
                        }
                        None
                    } else if let Some(studio) = patterns_studio.as_mut() {
                        needs_draw = true;
                        let jump = if studio.accepts_nav_switch() {
                            match key.code {
                                KeyCode::Char('R') => Some(Action::OpenRolesOverlay),
                                KeyCode::Char('S') => Some(Action::OpenSkillsOverlay),
                                KeyCode::Char('M') => Some(Action::OpenMachinesOverlay),
                                KeyCode::Char('N') => Some(Action::OpenNetwork),
                                KeyCode::Char('T') => Some(Action::OpenTasksOverlay),
                                KeyCode::Char('G') => Some(Action::OpenChangesOverlay),
                                KeyCode::Char('?') => Some(Action::OpenHelpOverlay),
                                _ => None,
                            }
                        } else {
                            None
                        };
                        if let Some(next_action) = jump {
                            patterns_studio = None;
                            state.overlay = OverlayMode::None;
                            Some(next_action)
                        } else {
                            match studio.handle_key(key) {
                                crate::patterns_studio::StudioEffect::Stay => {}
                                crate::patterns_studio::StudioEffect::Close => {
                                    patterns_studio = None;
                                    state.overlay = OverlayMode::None;
                                    router.focus = FocusMode::Pty;
                                }
                                crate::patterns_studio::StudioEffect::OpenEditor {
                                    initial,
                                    suffix,
                                } => match guard.edit_in_external_editor(&initial, suffix) {
                                    Ok(edited) => studio.apply_editor_result(edited),
                                    Err(e) => studio.notice = e,
                                },
                                crate::patterns_studio::StudioEffect::PatternsChanged => {
                                    if let Some(root) = cfg_root.as_deref() {
                                        project_cfg = detect_project_config();
                                        reload_config_quiet(
                                            &mut state,
                                            &mut current_cfg,
                                            &mut router,
                                            &mut guard,
                                            root,
                                            project_cfg.as_deref(),
                                            euid,
                                        );
                                    }
                                }
                                crate::patterns_studio::StudioEffect::RunEventPattern {
                                    pattern_name,
                                    flow,
                                    goal,
                                    task_uid,
                                } => {
                                    if let Some(ws) = state.active_workspace {
                                        let cwd = std::env::current_dir()
                                            .map(|p| p.display().to_string())
                                            .unwrap_or_else(|_| ".".into());
                                        match serde_json::to_string(&flow) {
                                            Ok(flow_json) => {
                                                let req = RequestBody::EventRun {
                                                action: poimen_protocol::coordination::EventRunAction::Start {
                                                    workspace: ws,
                                                    pattern_name: pattern_name.clone(),
                                                    flow_json,
                                                    goal,
                                                    cwd,
                                                    confirm: true,
                                                    no_worktree: false,
                                                    command_override: None,
                                                    task_uid,
                                                },
                                            };
                                                match daemon.call(req) {
                                                    Ok(ResponseBody::EventRun { data }) => {
                                                        let uid =
                                                            data["run_uid"].as_str().unwrap_or("?");
                                                        state.status_message = Some(format!(
                                                            "Started pattern '{pattern_name}' (run {uid})"
                                                        ));
                                                        patterns_studio = None;
                                                        state.overlay = OverlayMode::None;
                                                        router.focus = FocusMode::Pty;
                                                    }
                                                    Ok(ResponseBody::Error { message, .. }) => {
                                                        studio.notice = message;
                                                    }
                                                    Ok(_) => {
                                                        studio.notice =
                                                            "Unexpected daemon response".into();
                                                    }
                                                    Err(e) => studio.notice = e,
                                                }
                                            }
                                            Err(e) => studio.notice = e.to_string(),
                                        }
                                    } else {
                                        studio.notice = "Select a workspace first".into();
                                    }
                                }
                                crate::patterns_studio::StudioEffect::RunClassicPattern {
                                    name,
                                    goal,
                                } => {
                                    let active_cfg = current_cfg
                                        .as_ref()
                                        .map(|c| c.get().config.clone())
                                        .unwrap_or_default();
                                    patterns_studio = None;
                                    state.overlay = OverlayMode::None;
                                    run_pattern_in_tui(
                                        &mut daemon,
                                        &runtime_dir,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut router,
                                        &active_cfg,
                                        cfg_root.as_deref(),
                                        &name,
                                        (!goal.is_empty()).then_some(goal.as_str()),
                                    );
                                }
                                crate::patterns_studio::StudioEffect::RequestNewRole => {
                                    let root =
                                        cfg_root.clone().unwrap_or_else(|| PathBuf::from("."));
                                    let cwd = std::env::current_dir()
                                        .unwrap_or_else(|_| PathBuf::from("."));
                                    let active_cfg = current_cfg
                                        .as_ref()
                                        .map(|c| c.get().config.clone())
                                        .unwrap_or_default();
                                    let live: Vec<_> = state
                                        .sessions
                                        .iter()
                                        .filter_map(|s| {
                                            Some(crate::roles_skills_studio::LiveAgentRef {
                                                name: s
                                                    .agent_name
                                                    .clone()
                                                    .unwrap_or_else(|| s.id.to_string()),
                                                role: s.agent_role.clone()?,
                                            })
                                        })
                                        .collect();
                                    match crate::roles_skills_studio::RolesSkillsStudio::open_new_role_modal(
                                    &root,
                                    &cwd,
                                    &active_cfg,
                                    live,
                                ) {
                                    Ok(modal) => roles_skills_studio = Some(modal),
                                    Err(e) => studio.notice = e,
                                }
                                }
                            }
                            None
                        }
                    } else if state.overlay == OverlayMode::Work {
                        needs_draw = true;
                        if work.as_mut().is_none_or(|console| {
                            console.key(key, &mut state.work, &mut state.overlay_selected)
                        }) {
                            state.overlay = OverlayMode::None;
                            router.focus = FocusMode::Pty;
                        }
                        None
                    } else if state.overlay == OverlayMode::Remote {
                        needs_draw = true;
                        // Ctrl-\ (or Esc, while it is still connecting) leaves; everything else goes
                        // to the other machine's terminal, which owns the keyboard like any pane.
                        let ctrl = key.modifiers.contains(event::KeyModifiers::CONTROL);
                        let leave = ctrl
                            && matches!(key.code, KeyCode::Char('\\') | KeyCode::Char('4'))
                            || (remote_term.is_none() && key.code == KeyCode::Esc);
                        if leave {
                            state.overlay = OverlayMode::None;
                            router.focus = FocusMode::Pty;
                        } else if let Some(term) = remote_term.as_mut() {
                            term.input(&crate::focus::encode_key_event(key));
                        }
                        None
                    } else if state.overlay != OverlayMode::None {
                        needs_draw = true;
                        let active_cfg = current_cfg
                            .as_ref()
                            .map(|c| c.get().config.clone())
                            .unwrap_or_default();
                        match key.code {
                            KeyCode::Char('y') if state.overlay == OverlayMode::Catalog => {
                                if let Some((args, receipt)) = state.catalog_pending.take()
                                    && let Some(root) = cfg_root.as_deref()
                                {
                                    match catalog_command(
                                        root,
                                        &args,
                                        poimen_config::catalog::Review::Accept(&receipt),
                                    ) {
                                        Ok(report) => {
                                            project_cfg = detect_project_config();
                                            reload_config_quiet(
                                                &mut state,
                                                &mut current_cfg,
                                                &mut router,
                                                &mut guard,
                                                root,
                                                project_cfg.as_deref(),
                                                euid,
                                            );
                                            state.status_message = Some(format!(
                                                "Catalog saved ({})",
                                                report.imported.join(", ")
                                            ));
                                            state.overlay = OverlayMode::None;
                                            router.focus = FocusMode::Pty;
                                        }
                                        Err(e) => {
                                            state.catalog_lines = format_catalog_lines(&[e]);
                                            state.overlay_selected = 0;
                                        }
                                    }
                                }
                                None
                            }
                            KeyCode::Esc | KeyCode::Char('q') => {
                                state.catalog_pending = None;
                                state.catalog_lines.clear();
                                state.overlay = OverlayMode::None;
                                router.focus = FocusMode::Pty;
                                None
                            }
                            KeyCode::Char('R') => Some(Action::OpenRolesOverlay),
                            KeyCode::Char('S') if state.overlay == OverlayMode::Attention => {
                                state.attention.toggle_show_snoozed();
                                state.overlay_selected = 0;
                                None
                            }
                            KeyCode::Char('S') => Some(Action::OpenSkillsOverlay),
                            KeyCode::Char('G')
                                if state.overlay == OverlayMode::Changes
                                    && state.changes.diff_focused =>
                            {
                                state.changes.diff_scroll =
                                    state.selected_diff_lines.len().saturating_sub(1);
                                None
                            }
                            KeyCode::Char('G') => {
                                refresh_changes_modal(
                                    &runtime_dir,
                                    &mut state,
                                    &mut changes_loader,
                                    true,
                                );
                                state.overlay = OverlayMode::Changes;
                                None
                            }
                            KeyCode::Char('T') => {
                                refresh_all_sessions_memory(&runtime_dir, &mut state, &mut holders);
                                state.overlay = OverlayMode::Tasks;
                                state.overlay_selected = 0;
                                None
                            }
                            KeyCode::Char('M') => Some(Action::OpenMachinesOverlay),
                            KeyCode::Char('N') => Some(Action::OpenNetwork),
                            KeyCode::Char('P') => Some(Action::OpenPatternsOverlay),
                            KeyCode::Char('?') => {
                                state.overlay_selected = 0;
                                state.overlay = if state.overlay == OverlayMode::Help {
                                    OverlayMode::None
                                } else {
                                    OverlayMode::Help
                                };
                                None
                            }
                            KeyCode::Tab if state.overlay == OverlayMode::Changes => {
                                state.changes.diff_focused = !state.changes.diff_focused;
                                None
                            }
                            KeyCode::PageDown if state.overlay == OverlayMode::Changes => {
                                scroll_changes_diff(&mut state, 10);
                                None
                            }
                            KeyCode::PageUp if state.overlay == OverlayMode::Changes => {
                                scroll_changes_diff(&mut state, -10);
                                None
                            }
                            KeyCode::Char('d')
                                if state.overlay == OverlayMode::Changes
                                    && key
                                        .modifiers
                                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                            {
                                scroll_changes_diff(&mut state, 10);
                                None
                            }
                            KeyCode::Char('u')
                                if state.overlay == OverlayMode::Changes
                                    && key
                                        .modifiers
                                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                            {
                                scroll_changes_diff(&mut state, -10);
                                None
                            }
                            KeyCode::Home
                                if state.overlay == OverlayMode::Changes
                                    && state.changes.diff_focused =>
                            {
                                state.changes.diff_scroll = 0;
                                None
                            }
                            KeyCode::Char('g')
                                if state.overlay == OverlayMode::Changes
                                    && state.changes.diff_focused =>
                            {
                                state.changes.diff_scroll = 0;
                                None
                            }
                            KeyCode::End
                                if state.overlay == OverlayMode::Changes
                                    && state.changes.diff_focused =>
                            {
                                state.changes.diff_scroll =
                                    state.selected_diff_lines.len().saturating_sub(1);
                                None
                            }
                            KeyCode::Char(']') if state.overlay == OverlayMode::Changes => {
                                if let Some(next) = next_hunk_line(
                                    &state.selected_diff_lines,
                                    state.changes.diff_scroll,
                                ) {
                                    state.changes.diff_scroll = next;
                                }
                                None
                            }
                            KeyCode::Char('[') if state.overlay == OverlayMode::Changes => {
                                if let Some(prev) = prev_hunk_line(
                                    &state.selected_diff_lines,
                                    state.changes.diff_scroll,
                                ) {
                                    state.changes.diff_scroll = prev;
                                }
                                None
                            }
                            KeyCode::Char('j')
                            | KeyCode::Down
                            | KeyCode::Char('k')
                            | KeyCode::Up => {
                                let down = matches!(key.code, KeyCode::Down | KeyCode::Char('j'));
                                if state.overlay == OverlayMode::Changes
                                    && state.changes.diff_focused
                                {
                                    scroll_changes_diff(&mut state, if down { 1 } else { -1 });
                                } else {
                                    move_overlay(
                                        &runtime_dir,
                                        &mut state,
                                        &mut changes_loader,
                                        down,
                                        true,
                                    );
                                }
                                None
                            }
                            KeyCode::Char(key @ ('s' | 'u'))
                                if state.overlay == OverlayMode::Changes =>
                            {
                                if state.changes.base_rev.is_some() {
                                    state.status_message = Some(
                                        "comparing against base revision; press G for working-tree changes to stage or commit".into(),
                                    );
                                } else {
                                    change_selected_file(
                                        &runtime_dir,
                                        &mut state,
                                        &mut changes_loader,
                                        key == 's',
                                    );
                                }
                                None
                            }
                            KeyCode::Char('r') if state.overlay == OverlayMode::Changes => {
                                let cwd = changes_loader.last_cwd().to_path_buf();
                                let base = changes_loader.last_base_rev().map(str::to_owned);
                                refresh_changes_in(
                                    &runtime_dir,
                                    &mut state,
                                    &mut changes_loader,
                                    false,
                                    &cwd,
                                    base,
                                    None,
                                );
                                state.status_message = Some("refreshing git changes...".into());
                                None
                            }
                            KeyCode::Char('c') if state.overlay == OverlayMode::Changes => {
                                if state.changes.base_rev.is_some() {
                                    state.status_message = Some(
                                        "comparing against base revision; press G for working-tree changes to commit".into(),
                                    );
                                    None
                                } else {
                                    state.overlay = OverlayMode::None;
                                    router.command_input = "commit ".to_string();
                                    router.focus = FocusMode::Command;
                                    Some(Action::OpenCommandPalette)
                                }
                            }
                            KeyCode::Char('r') if state.overlay == OverlayMode::Tasks => {
                                refresh_all_sessions_memory(&runtime_dir, &mut state, &mut holders);
                                state.status_message = Some("refreshed tasks telemetry".into());
                                None
                            }
                            KeyCode::Enter if state.overlay == OverlayMode::Attention => {
                                let idx = state.overlay_selected;
                                activate_attention_item(
                                    &mut daemon,
                                    &mut state,
                                    &mut tab_layouts,
                                    &mut tracker,
                                    &mut router,
                                    &mut want_chat,
                                    &mut work,
                                    &runtime_dir,
                                    &active_cfg,
                                    idx,
                                    AttentionActionKind::Open,
                                );
                                None
                            }
                            KeyCode::Char('a') if state.overlay == OverlayMode::Attention => {
                                let idx = state.overlay_selected;
                                activate_attention_item(
                                    &mut daemon,
                                    &mut state,
                                    &mut tab_layouts,
                                    &mut tracker,
                                    &mut router,
                                    &mut want_chat,
                                    &mut work,
                                    &runtime_dir,
                                    &active_cfg,
                                    idx,
                                    AttentionActionKind::Approve,
                                );
                                None
                            }
                            KeyCode::Char('r') if state.overlay == OverlayMode::Attention => {
                                let idx = state.overlay_selected;
                                activate_attention_item(
                                    &mut daemon,
                                    &mut state,
                                    &mut tab_layouts,
                                    &mut tracker,
                                    &mut router,
                                    &mut want_chat,
                                    &mut work,
                                    &runtime_dir,
                                    &active_cfg,
                                    idx,
                                    AttentionActionKind::Reply,
                                );
                                None
                            }
                            KeyCode::Char('s') if state.overlay == OverlayMode::Attention => {
                                if let Some((verb, who)) =
                                    state.attention.toggle_snooze(state.overlay_selected)
                                {
                                    state.status_message = Some(format!("{verb}: {who}"));
                                    let len = state.attention.visible_items().len();
                                    if state.overlay_selected >= len && len > 0 {
                                        state.overlay_selected = len - 1;
                                    }
                                }
                                None
                            }
                            KeyCode::Char('!') if state.overlay == OverlayMode::Attention => {
                                state.overlay = OverlayMode::None;
                                router.focus = FocusMode::Pty;
                                None
                            }
                            KeyCode::Enter if state.overlay == OverlayMode::Tasks => {
                                if let Some(sid) =
                                    state.sessions.get(state.overlay_selected).map(|s| s.id)
                                {
                                    state.overlay = OverlayMode::None;
                                    focus_session_anywhere(
                                        &mut state,
                                        &mut tab_layouts,
                                        sid,
                                        &mut tracker,
                                    );
                                    router.focus = FocusMode::Pty;
                                }
                                None
                            }
                            KeyCode::Enter
                                if state.overlay == OverlayMode::Machines
                                    && state.network.tab == Tab::Hosts =>
                            {
                                if let Some(m) =
                                    state.machine_rows.get(state.overlay_selected).cloned()
                                {
                                    state.overlay = OverlayMode::None;
                                    attach_machine_in_tui(
                                        &mut daemon,
                                        &runtime_dir,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut router,
                                        &m,
                                    );
                                }
                                None
                            }
                            code
                            @ (KeyCode::Enter | KeyCode::Char('e' | 'y' | 'n' | 'd' | 'r'))
                                if state.overlay == OverlayMode::Plugins =>
                            {
                                let row = state.overlay_selected;
                                state.plugins.key(code, row, &mut |r| daemon.call(r));
                                None
                            }
                            KeyCode::Enter if state.overlay == OverlayMode::Patterns => {
                                if let Some(p) =
                                    state.pattern_rows.get(state.overlay_selected).cloned()
                                {
                                    state.overlay = OverlayMode::None;
                                    run_pattern_in_tui(
                                        &mut daemon,
                                        &runtime_dir,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut router,
                                        &active_cfg,
                                        cfg_root.as_deref(),
                                        &p.name,
                                        None,
                                    );
                                }
                                None
                            }
                            KeyCode::Char('x') if state.overlay == OverlayMode::Tasks => {
                                if let Some(sid) =
                                    state.sessions.get(state.overlay_selected).map(|s| s.id)
                                {
                                    close_single_session(
                                        &mut daemon,
                                        &runtime_dir,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut holders,
                                        &mut last_pane_sizes,
                                        &mut dirty_panes,
                                        sid,
                                    );
                                    if state.overlay_selected >= state.sessions.len()
                                        && !state.sessions.is_empty()
                                    {
                                        state.overlay_selected = state.sessions.len() - 1;
                                    }
                                }
                                None
                            }
                            KeyCode::Enter if state.overlay == OverlayMode::Roles => {
                                if let Some(role_name) = state
                                    .role_rows
                                    .get(state.overlay_selected)
                                    .map(|r| r.name.clone())
                                {
                                    state.overlay = OverlayMode::None;
                                    spawn_role_in_tui(
                                        &mut daemon,
                                        &runtime_dir,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut router,
                                        &active_cfg,
                                        cfg_root.as_deref(),
                                        &role_name,
                                        BTreeMap::new(),
                                        None,
                                    );
                                }
                                None
                            }
                            KeyCode::Char(' ') | KeyCode::Enter
                                if state.overlay == OverlayMode::Skills =>
                            {
                                if let Some(row) =
                                    state.skill_rows.get(state.overlay_selected).cloned()
                                {
                                    toggle_skill_global_in_tui(
                                        &mut state,
                                        &mut current_cfg,
                                        cfg_root.as_deref(),
                                        project_cfg.as_deref(),
                                        euid,
                                        &row.name,
                                        !row.is_global,
                                    );
                                }
                                None
                            }
                            _ => None,
                        }
                    } else {
                        if !matches!(router.focus, FocusMode::Command | FocusMode::Filter) {
                            state.status_message = None;
                        }
                        needs_draw = true;
                        state.agent_offset = None;
                        let in_tree = router.focus == FocusMode::Nav && !router.prefix_armed;
                        let action = router.handle_key(key);
                        if in_tree
                            && action == Action::StopSession
                            && state.sidebar_open
                            && state.has_topology()
                        {
                            match state.tree_rows().get(state.tree_selected) {
                                Some(TreeRow::Pane { session, .. }) => {
                                    Some(Action::StopPane(*session))
                                }
                                _ => Some(Action::CloseSelected),
                            }
                        } else if in_tree
                            && key.code == KeyCode::Enter
                            && action == Action::FocusPty
                            && state.empty_tree_target()
                        {
                            Some(Action::TreeAdd)
                        } else {
                            Some(action)
                        }
                    }
                }
                Event::Mouse(mouse) if state.tui.mouse => {
                    if let Some(rs_studio) = roles_skills_studio.as_mut() {
                        let eff = rs_studio.handle_mouse(mouse);
                        if matches!(
                            eff,
                            crate::roles_skills_studio::RolesSkillsEffect::ConfigChanged
                        ) && let Some(root) = cfg_root.as_deref()
                        {
                            project_cfg = detect_project_config();
                            reload_config_quiet(
                                &mut state,
                                &mut current_cfg,
                                &mut router,
                                &mut guard,
                                root,
                                project_cfg.as_deref(),
                                euid,
                            );
                        }
                        needs_draw = true;
                        continue;
                    }
                    if let Some(ops) = ops_studio.as_mut() {
                        match ops.handle_mouse(mouse) {
                            crate::ops_studio::OpsEffect::Stay => {}
                            crate::ops_studio::OpsEffect::Close => {
                                ops_studio = None;
                                state.overlay = OverlayMode::None;
                                router.focus = FocusMode::Pty;
                            }
                            crate::ops_studio::OpsEffect::Refresh => {
                                refresh_ops_studio(ops, &mut daemon);
                            }
                            _ => {}
                        }
                        needs_draw = true;
                        continue;
                    }
                    if let Some(studio) = patterns_studio.as_mut() {
                        if let crate::patterns_studio::StudioEffect::Close =
                            studio.handle_mouse(mouse)
                        {
                            patterns_studio = None;
                            state.overlay = OverlayMode::None;
                            router.focus = FocusMode::Pty;
                        }
                        needs_draw = true;
                        continue;
                    }
                    let col = mouse.column;
                    let row = mouse.row;
                    if state.overlay == OverlayMode::None
                        && mouse.kind == MouseEventKind::Down(MouseButton::Right)
                    {
                        let target = match last_layout.hit_test(col, row) {
                            Some(HitAction::SelectTab(tab)) => Some((tab.workspace(), Some(tab))),
                            Some(HitAction::ToggleWorkspace(ws)) => Some((ws, None)),
                            _ => None,
                        };
                        if let Some((ws, tab)) = target {
                            edit_group_label(&mut router, &state, ws, tab);
                            needs_draw = true;
                            continue;
                        }
                    }
                    // Dragging a separator between panes resizes them (#462). The press
                    // still does what a click there does.
                    if state.overlay == OverlayMode::None {
                        match mouse.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                pane_drag = state.panes.border_at(last_layout.pane_area, col, row);
                            }
                            MouseEventKind::Drag(MouseButton::Left) if pane_drag.is_some() => {
                                let path = pane_drag.as_deref().unwrap_or_default();
                                state
                                    .panes
                                    .drag_border(path, last_layout.pane_area, col, row);
                                needs_draw = true;
                                continue;
                            }
                            MouseEventKind::Up(MouseButton::Left) => pane_drag = None,
                            _ => {}
                        }
                        // PTY mouse-drag text selection (#640). Active whenever a left drag
                        // started inside a pane without app mouse-reporting (or with Shift held).
                        match mouse.kind {
                            MouseEventKind::Drag(MouseButton::Left)
                                if state.selection.as_ref().is_some_and(|s| s.active_drag) =>
                            {
                                if let Some(sel) = state.selection.as_mut()
                                    && let Some(inner) = last_layout.pane_inner_rect(sel.session)
                                    && inner.width > 0
                                    && inner.height > 0
                                {
                                    let clamped_col =
                                        col.clamp(inner.x, inner.x.saturating_add(inner.width - 1));
                                    let clamped_row = row
                                        .clamp(inner.y, inner.y.saturating_add(inner.height - 1));
                                    sel.cursor = CellPos {
                                        row: usize::from(clamped_row - inner.y),
                                        col: usize::from(clamped_col - inner.x),
                                    };
                                    needs_draw = true;
                                }
                                continue;
                            }
                            MouseEventKind::Up(MouseButton::Left)
                                if state.selection.as_ref().is_some_and(|s| s.active_drag) =>
                            {
                                if let Some(mut sel) = state.selection.take() {
                                    sel.active_drag = false;
                                    if sel.is_non_empty_drag() {
                                        if let Some(snap) = state.screens.get(&sel.session) {
                                            let text = crate::selection::extract_text(snap, &sel);
                                            if !text.is_empty() {
                                                let msg = copy_to_terminal(
                                                    guard.terminal.backend_mut(),
                                                    text,
                                                );
                                                state.status_message = Some(msg);
                                            }
                                        }
                                        state.selection = Some(sel);
                                    }
                                    needs_draw = true;
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                    match mouse.kind {
                        MouseEventKind::Down(MouseButton::Left) => {
                            router.prefix_armed = false;
                            router.leader_seq.clear();
                            match last_layout.hit_test(col, row) {
                                Some(HitAction::DismissStatus) => {
                                    state.status_message = None;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::ToggleFocusMode) => {
                                    router.focus = match router.focus {
                                        FocusMode::Pty => {
                                            state.sidebar_open = true;
                                            FocusMode::Nav
                                        }
                                        _ => FocusMode::Pty,
                                    };
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::ToggleReadOnly) => {
                                    needs_draw = true;
                                    Some(Action::ToggleReadOnly)
                                }
                                Some(HitAction::ActivateTreeRow(idx)) => {
                                    state.tree_selected = idx;
                                    if let Some(row) = state.tree_rows().get(idx).cloned() {
                                        want_remote = activate_remote_row(&mut state, &row);
                                    }
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::ToggleWorkspace(ws)) => {
                                    if !state.collapsed_workspaces.remove(&ws) {
                                        state.collapsed_workspaces.insert(ws);
                                    }
                                    router.focus = FocusMode::Nav;
                                    if let Some(index) = state.tree_rows().iter().position(
                                        |row| matches!(row, TreeRow::Workspace{id,..} if *id == ws),
                                    ) {
                                        state.tree_selected = index;
                                    }
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::ToggleGroupHeader(idx)) => {
                                    if let Some(TreeRow::GroupHeader { key, .. }) =
                                        state.tree_rows().get(idx).cloned()
                                    {
                                        if !state.sidebar.collapsed_groups.remove(&key) {
                                            state.sidebar.collapsed_groups.insert(key);
                                        }
                                        state.tree_selected = idx;
                                        router.focus = FocusMode::Nav;
                                    }
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::CycleSidebarPresentation) => {
                                    Some(Action::SidebarCyclePresentation)
                                }
                                Some(HitAction::CycleSidebarGrouping) => {
                                    Some(Action::SidebarCycleGrouping)
                                }
                                Some(HitAction::CycleSidebarHostFilter) => {
                                    Some(Action::SidebarCycleHostFilter)
                                }
                                Some(HitAction::ToggleHideSettled) => {
                                    Some(Action::SidebarToggleHideSettled)
                                }
                                Some(HitAction::ToggleHideSnoozed) => {
                                    Some(Action::SidebarToggleHideSnoozed)
                                }
                                Some(HitAction::SelectRailWorkspace(ws)) => {
                                    state.active_workspace = Some(ws);
                                    if let Some(s) =
                                        state.sessions.iter().find(|s| s.workspace == Some(ws))
                                    {
                                        let sid = s.id;
                                        focus_session_anywhere(
                                            &mut state,
                                            &mut tab_layouts,
                                            sid,
                                            &mut tracker,
                                        );
                                    }
                                    state.tree_selected = 0;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::SelectTab(tab))
                                    if !state.sessions.iter().any(|s| s.tab == Some(tab)) =>
                                {
                                    let rows = state.tree_rows();
                                    rows.iter()
                                        .position(
                                            |row| matches!(row, TreeRow::Tab{id,..} if *id==tab),
                                        )
                                        .map(|idx| {
                                            state.tree_selected = idx;
                                            needs_draw = true;
                                            Action::TreeAdd
                                        })
                                }
                                Some(HitAction::SelectTab(tab)) => {
                                    switch_to_tab(&mut state, &mut tab_layouts, tab, None);
                                    router.focus = FocusMode::Pty;
                                    state.status_message = None;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::CloseTab(tab)) => {
                                    closing = Some(ClosePrompt::capture(
                                        &state,
                                        tab.workspace(),
                                        Some(tab),
                                    ));
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::CloseWorkspace(ws)) => {
                                    closing = Some(ClosePrompt::capture(&state, ws, None));
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::RenameTab) => {
                                    needs_draw = true;
                                    Some(Action::RenameTab)
                                }
                                Some(HitAction::RenameSelected) => {
                                    needs_draw = true;
                                    Some(Action::RenameSelected)
                                }
                                Some(HitAction::CloseSelected) => {
                                    needs_draw = true;
                                    Some(Action::CloseSelected)
                                }
                                Some(
                                    HitAction::ConfirmClose
                                    | HitAction::CancelClose
                                    | HitAction::SaveRename
                                    | HitAction::CancelRename
                                    | HitAction::ClearRename,
                                ) => None,
                                Some(HitAction::ClosePane(sid)) => {
                                    close_single_session(
                                        &mut daemon,
                                        &runtime_dir,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut holders,
                                        &mut last_pane_sizes,
                                        &mut dirty_panes,
                                        sid,
                                    );
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::FocusAgent(sid)) => {
                                    if let Some(dock) = chat_docks.get_mut(&state.active_workspace)
                                    {
                                        dock.focus_shell();
                                    }
                                    focus_session_anywhere(
                                        &mut state,
                                        &mut tab_layouts,
                                        sid,
                                        &mut tracker,
                                    );
                                    router.focus = FocusMode::Pty;
                                    state.status_message = None;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::FocusThread(thread)) => {
                                    let focused_existing = chat_docks
                                        .get_mut(&state.active_workspace)
                                        .is_some_and(|d| d.focus_thread(thread))
                                        || chat_docks.values_mut().any(|d| d.focus_thread(thread));
                                    if !focused_existing {
                                        let ws = state
                                            .sidebar
                                            .chat_threads
                                            .iter()
                                            .find(|t| t.thread == thread)
                                            .and_then(|t| t.workspace)
                                            .or(state.active_workspace)
                                            .map(|w| w.to_string());
                                        want_chat = Some((ws, None, Some(thread)));
                                    }
                                    router.focus = FocusMode::Pty;
                                    state.status_message = None;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::SelectSession(idx)) => {
                                    if let Some(s) = state.sessions.get(idx).cloned() {
                                        focus_session_anywhere(
                                            &mut state,
                                            &mut tab_layouts,
                                            s.id,
                                            &mut tracker,
                                        );
                                        router.focus = FocusMode::Pty;
                                        state.status_message = None;
                                        needs_draw = true;
                                    }
                                    None
                                }
                                Some(HitAction::FocusPane(sid)) => {
                                    let already_focused = state.panes.focused() == Some(sid)
                                        && matches!(
                                            router.focus,
                                            FocusMode::Pty | FocusMode::History
                                        );
                                    let forward_mouse =
                                        !mouse.modifiers.contains(KeyModifiers::SHIFT)
                                            && router.focus != FocusMode::History
                                            && state
                                                .screens
                                                .get(&sid)
                                                .is_some_and(|s| s.mouse_reporting);
                                    if !forward_mouse
                                        && pane_drag.is_none()
                                        && let Some(inner) = last_layout.pane_inner_rect(sid)
                                        && col >= inner.x
                                        && col < inner.x.saturating_add(inner.width)
                                        && row >= inner.y
                                        && row < inner.y.saturating_add(inner.height)
                                    {
                                        if !already_focused {
                                            focus_session_anywhere(
                                                &mut state,
                                                &mut tab_layouts,
                                                sid,
                                                &mut tracker,
                                            );
                                            router.focus = FocusMode::Pty;
                                            state.status_message = None;
                                        }
                                        state.selection = Some(PaneSelection::start_drag(
                                            sid,
                                            CellPos {
                                                row: usize::from(row - inner.y),
                                                col: usize::from(col - inner.x),
                                            },
                                        ));
                                        needs_draw = true;
                                        None
                                    } else if !already_focused {
                                        state.selection = None;
                                        focus_session_anywhere(
                                            &mut state,
                                            &mut tab_layouts,
                                            sid,
                                            &mut tracker,
                                        );
                                        router.focus = FocusMode::Pty;
                                        state.status_message = None;
                                        needs_draw = true;
                                        None
                                    } else {
                                        state.selection = None;
                                        forward_mouse_to_pane(
                                            &state,
                                            &last_layout,
                                            sid,
                                            mouse.kind,
                                            mouse.modifiers,
                                            col,
                                            row,
                                        )
                                        .map(Action::SendPty)
                                    }
                                }
                                Some(HitAction::NewSession) => {
                                    needs_draw = true;
                                    Some(Action::NewSession)
                                }
                                Some(HitAction::NewWorkspace) => {
                                    needs_draw = true;
                                    Some(Action::NewWorkspace)
                                }
                                Some(HitAction::NewTab) => {
                                    needs_draw = true;
                                    Some(Action::NewTab)
                                }
                                Some(HitAction::SplitVertical) => {
                                    needs_draw = true;
                                    Some(Action::SplitVertical)
                                }
                                Some(HitAction::SplitHorizontal) => {
                                    needs_draw = true;
                                    Some(Action::SplitHorizontal)
                                }
                                Some(HitAction::NextPane) => {
                                    needs_draw = true;
                                    Some(Action::NextPane)
                                }
                                Some(HitAction::ToggleZoom) => {
                                    needs_draw = true;
                                    Some(Action::ToggleZoom)
                                }
                                Some(HitAction::ToggleSidebar) => {
                                    needs_draw = true;
                                    Some(Action::ToggleSidebar)
                                }
                                Some(HitAction::SelectAttentionRow(idx)) => {
                                    let active_cfg = current_cfg
                                        .as_ref()
                                        .map(|c| c.get().config.clone())
                                        .unwrap_or_default();
                                    state.overlay_selected = idx;
                                    activate_attention_item(
                                        &mut daemon,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut tracker,
                                        &mut router,
                                        &mut want_chat,
                                        &mut work,
                                        &runtime_dir,
                                        &active_cfg,
                                        idx,
                                        AttentionActionKind::Open,
                                    );
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::AttentionApprove) => {
                                    let active_cfg = current_cfg
                                        .as_ref()
                                        .map(|c| c.get().config.clone())
                                        .unwrap_or_default();
                                    let idx = state.overlay_selected;
                                    activate_attention_item(
                                        &mut daemon,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut tracker,
                                        &mut router,
                                        &mut want_chat,
                                        &mut work,
                                        &runtime_dir,
                                        &active_cfg,
                                        idx,
                                        AttentionActionKind::Approve,
                                    );
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::AttentionReply) => {
                                    let active_cfg = current_cfg
                                        .as_ref()
                                        .map(|c| c.get().config.clone())
                                        .unwrap_or_default();
                                    let idx = state.overlay_selected;
                                    activate_attention_item(
                                        &mut daemon,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut tracker,
                                        &mut router,
                                        &mut want_chat,
                                        &mut work,
                                        &runtime_dir,
                                        &active_cfg,
                                        idx,
                                        AttentionActionKind::Reply,
                                    );
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::AttentionSnooze) => {
                                    if let Some((verb, who)) =
                                        state.attention.toggle_snooze(state.overlay_selected)
                                    {
                                        state.status_message = Some(format!("{verb}: {who}"));
                                        let len = state.attention.visible_items().len();
                                        if state.overlay_selected >= len && len > 0 {
                                            state.overlay_selected = len - 1;
                                        }
                                    }
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::AttentionToggleSnoozed) => {
                                    state.attention.toggle_show_snoozed();
                                    state.overlay_selected = 0;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::JumpNextAttention) => {
                                    needs_draw = true;
                                    Some(Action::JumpNextAttention)
                                }
                                Some(HitAction::OpenActions) => Some(Action::OpenActions),
                                Some(HitAction::ActionRow(_) | HitAction::ClearActions) => None,
                                Some(HitAction::OpenCommandPalette) => {
                                    state.overlay = OverlayMode::None;
                                    router.command_input.clear();
                                    router.focus = FocusMode::Command;
                                    needs_draw = true;
                                    Some(Action::OpenCommandPalette)
                                }
                                Some(HitAction::OpenRolesOverlay) => {
                                    needs_draw = true;
                                    Some(Action::OpenRolesOverlay)
                                }
                                Some(HitAction::OpenSkillsOverlay) => {
                                    needs_draw = true;
                                    Some(Action::OpenSkillsOverlay)
                                }
                                Some(HitAction::OpenChangesOverlay) => {
                                    needs_draw = true;
                                    Some(Action::OpenChangesOverlay)
                                }
                                Some(HitAction::OpenTasksOverlay) => {
                                    needs_draw = true;
                                    Some(Action::OpenTasksOverlay)
                                }
                                Some(HitAction::OpenNetwork) => Some(Action::OpenNetwork),
                                Some(HitAction::OpenSsh) => Some(Action::OpenSsh(None)),
                                Some(
                                    HitAction::NetworkTab(_)
                                    | HitAction::NetworkKey(_)
                                    | HitAction::NetworkRow(_),
                                ) => None,
                                Some(HitAction::OpenMachinesOverlay) => {
                                    needs_draw = true;
                                    Some(Action::OpenMachinesOverlay)
                                }
                                Some(HitAction::OpenPatternsOverlay) => {
                                    needs_draw = true;
                                    Some(Action::OpenPatternsOverlay)
                                }
                                Some(HitAction::AttachMachineIndex(idx)) => {
                                    if let Some(m) = state.machine_rows.get(idx).cloned() {
                                        state.overlay = OverlayMode::None;
                                        attach_machine_in_tui(
                                            &mut daemon,
                                            &runtime_dir,
                                            &mut state,
                                            &mut tab_layouts,
                                            &mut router,
                                            &m,
                                        );
                                        needs_draw = true;
                                    }
                                    None
                                }
                                Some(HitAction::RunPatternIndex(idx)) => {
                                    let active_cfg = current_cfg
                                        .as_ref()
                                        .map(|c| c.get().config.clone())
                                        .unwrap_or_default();
                                    if let Some(p) = state.pattern_rows.get(idx).cloned() {
                                        state.overlay = OverlayMode::None;
                                        run_pattern_in_tui(
                                            &mut daemon,
                                            &runtime_dir,
                                            &mut state,
                                            &mut tab_layouts,
                                            &mut router,
                                            &active_cfg,
                                            cfg_root.as_deref(),
                                            &p.name,
                                            None,
                                        );
                                        needs_draw = true;
                                    }
                                    None
                                }
                                Some(HitAction::SelectChangeIndex(idx)) => {
                                    state.changes.diff_focused = false;
                                    state.overlay_selected = idx;
                                    refresh_selected_diff(
                                        &runtime_dir,
                                        &mut state,
                                        &mut changes_loader,
                                    );
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::FocusChangesDiff) => {
                                    state.changes.diff_focused = true;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::FocusTaskSession(sid)) => {
                                    state.overlay = OverlayMode::None;
                                    focus_session_anywhere(
                                        &mut state,
                                        &mut tab_layouts,
                                        sid,
                                        &mut tracker,
                                    );
                                    router.focus = FocusMode::Pty;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::StopTaskSession(sid)) => {
                                    close_single_session(
                                        &mut daemon,
                                        &runtime_dir,
                                        &mut state,
                                        &mut tab_layouts,
                                        &mut holders,
                                        &mut last_pane_sizes,
                                        &mut dirty_panes,
                                        sid,
                                    );
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::OpenHelpOverlay) => {
                                    needs_draw = true;
                                    Some(Action::OpenHelpOverlay)
                                }
                                Some(HitAction::ToggleSummary) => {
                                    needs_draw = true;
                                    Some(Action::ToggleSummary)
                                }
                                Some(HitAction::CloseOverlay) => {
                                    state.overlay = OverlayMode::None;
                                    router.focus = FocusMode::Pty;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::SpawnRoleIndex(idx)) => {
                                    let active_cfg = current_cfg
                                        .as_ref()
                                        .map(|c| c.get().config.clone())
                                        .unwrap_or_default();
                                    if let Some(role_name) =
                                        state.role_rows.get(idx).map(|r| r.name.clone())
                                    {
                                        state.overlay = OverlayMode::None;
                                        spawn_role_in_tui(
                                            &mut daemon,
                                            &runtime_dir,
                                            &mut state,
                                            &mut tab_layouts,
                                            &mut router,
                                            &active_cfg,
                                            cfg_root.as_deref(),
                                            &role_name,
                                            BTreeMap::new(),
                                            None,
                                        );
                                        needs_draw = true;
                                    }
                                    None
                                }
                                Some(HitAction::ToggleSkillIndex(idx)) => {
                                    if let Some(row) = state.skill_rows.get(idx).cloned() {
                                        state.overlay_selected = idx;
                                        toggle_skill_global_in_tui(
                                            &mut state,
                                            &mut current_cfg,
                                            cfg_root.as_deref(),
                                            project_cfg.as_deref(),
                                            euid,
                                            &row.name,
                                            !row.is_global,
                                        );
                                        needs_draw = true;
                                    }
                                    None
                                }
                                Some(HitAction::PrefillRoleNew) => {
                                    state.overlay = OverlayMode::None;
                                    router.command_input = "role new ".to_string();
                                    router.focus = FocusMode::Command;
                                    needs_draw = true;
                                    Some(Action::OpenCommandPalette)
                                }
                                Some(HitAction::PrefillSkillNew) => {
                                    state.overlay = OverlayMode::None;
                                    router.command_input = "skill new ".to_string();
                                    router.focus = FocusMode::Command;
                                    needs_draw = true;
                                    Some(Action::OpenCommandPalette)
                                }
                                Some(HitAction::ReloadConfig) => {
                                    needs_draw = true;
                                    Some(Action::ReloadConfig)
                                }
                                Some(HitAction::QuitDetach) => Some(Action::QuitDetach),
                                None => None,
                            }
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            if state.overlay != OverlayMode::None =>
                        {
                            let down = mouse.kind == MouseEventKind::ScrollDown;
                            if state.overlay == OverlayMode::Changes
                                && last_layout.diff_rect.is_some_and(|r| {
                                    r.contains(ratatui::layout::Position::new(col, row))
                                })
                            {
                                scroll_changes_diff(&mut state, if down { 3 } else { -3 });
                            } else {
                                move_overlay(
                                    &runtime_dir,
                                    &mut state,
                                    &mut changes_loader,
                                    down,
                                    false,
                                );
                            }
                            needs_draw = true;
                            None
                        }
                        // A modal owns the complete mouse gesture, including
                        // button releases, drag events and the wheel.
                        _ if state.overlay != OverlayMode::None => None,
                        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
                            if last_layout.sidebar_contains(col, row) =>
                        {
                            let down = mouse.kind == MouseEventKind::ScrollDown;
                            needs_draw = true;
                            if last_layout.agents_rect.is_some_and(|r| {
                                r.contains(ratatui::layout::Position::new(col, row))
                            }) {
                                let start = last_layout.agent_start;
                                state.agent_offset = Some(if down {
                                    start.saturating_add(1)
                                } else {
                                    start.saturating_sub(1)
                                });
                                None
                            } else if state.has_topology() {
                                router.focus = FocusMode::Nav;
                                let last = state.tree_rows().len().saturating_sub(1);
                                state.tree_selected = if down {
                                    (state.tree_selected + 1).min(last)
                                } else {
                                    state.tree_selected.saturating_sub(1)
                                };
                                None
                            } else {
                                Some(if down {
                                    Action::SelectNext
                                } else {
                                    Action::SelectPrev
                                })
                            }
                        }
                        // The wheel over a shell pane reads its history (#461). Programs
                        // that ask for the mouse, or own the full screen, still get it.
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            if state.panes.focused().is_some_and(|sid| {
                                wheel_reads_history(&state, &last_layout, sid, col, row)
                            }) =>
                        {
                            let up = mouse.kind == MouseEventKind::ScrollUp;
                            if up || state.history.is_some() {
                                if state.history.is_none() {
                                    router.enter_history();
                                }
                                Some(Action::HistoryScroll(if up { 3 } else { -3 }))
                            } else {
                                None
                            }
                        }
                        other => state
                            .panes
                            .focused()
                            .and_then(|sid| {
                                forward_mouse_to_pane(
                                    &state,
                                    &last_layout,
                                    sid,
                                    other,
                                    mouse.modifiers,
                                    col,
                                    row,
                                )
                            })
                            .map(Action::SendPty),
                    }
                }
                Event::Resize(_, _) => {
                    for &sid in holders.keys() {
                        dirty_panes.insert(sid);
                    }
                    needs_draw = true;
                    None
                }
                _ => None,
            };

            if let Some(action) = pending_action {
                let active_cfg = current_cfg
                    .as_ref()
                    .map(|c| c.get().config.clone())
                    .unwrap_or_default();

                let resolved_action = match action {
                    Action::SubmitCommand(raw) => match parse_command(&raw) {
                        Ok(PaletteCommand::OpenActions) => Action::OpenActions,
                        Ok(PaletteCommand::NewWorkspace) => Action::NewWorkspace,
                        Ok(PaletteCommand::NewTab) => Action::NewTab,
                        Ok(PaletteCommand::RenameTab) => Action::RenameTab,
                        Ok(PaletteCommand::RenameWorkspace) => Action::RenameWorkspace,
                        Ok(PaletteCommand::CloseTab) => Action::CloseTab,
                        Ok(PaletteCommand::CloseWorkspace) => Action::CloseWorkspace,
                        Ok(PaletteCommand::Rename { level, name }) => {
                            rename_in_tui(&mut daemon, &runtime_dir, &mut state, level, name);
                            Action::None
                        }
                        Ok(PaletteCommand::NextPane) => Action::NextPane,
                        Ok(PaletteCommand::NextTab) => Action::NextTab,
                        Ok(PaletteCommand::PrevTab) => Action::PrevTab,
                        Ok(PaletteCommand::SplitVertical) => Action::SplitVertical,
                        Ok(PaletteCommand::SplitHorizontal) => Action::SplitHorizontal,
                        Ok(PaletteCommand::JumpNextAttention) => Action::JumpNextAttention,
                        Ok(PaletteCommand::ToggleZoom) => Action::ToggleZoom,
                        Ok(PaletteCommand::ToggleSidebar) => Action::ToggleSidebar,
                        Ok(PaletteCommand::ToggleSummary) => Action::ToggleSummary,
                        Ok(PaletteCommand::ReloadConfig) => Action::ReloadConfig,
                        Ok(PaletteCommand::StopSession) => Action::StopSession,
                        Ok(PaletteCommand::Detach) => Action::QuitDetach,
                        Ok(PaletteCommand::Help) => Action::OpenHelpOverlay,
                        Ok(PaletteCommand::Find(pattern)) => {
                            router.enter_history();
                            pattern.map_or(Action::EnterHistory, Action::HistorySearch)
                        }
                        Ok(PaletteCommand::Resize(step)) => step
                            .map_or(Action::EqualizePanes, |(axis, grow)| {
                                Action::ResizePane(axis, grow)
                            }),
                        Ok(PaletteCommand::OpenRolesOverlay) => Action::OpenRolesOverlay,
                        Ok(PaletteCommand::OpenSkillsOverlay) => Action::OpenSkillsOverlay,
                        Ok(PaletteCommand::OpenChangesOverlay) => Action::OpenChangesOverlay,
                        Ok(PaletteCommand::OpenTasksOverlay) => Action::OpenTasksOverlay,
                        Ok(PaletteCommand::OpenMachinesOverlay) => Action::OpenMachinesOverlay,
                        Ok(PaletteCommand::OpenNetwork) => Action::OpenNetwork,
                        Ok(PaletteCommand::OpenSsh(dest)) => Action::OpenSsh(dest),
                        Ok(PaletteCommand::OpenPluginsOverlay) => Action::OpenPluginsOverlay,
                        Ok(PaletteCommand::RemoteTerminal {
                            machine,
                            session,
                            write,
                        }) => {
                            begin_remote(
                                &mut daemon,
                                &mut state,
                                &mut remote_pending,
                                &machine,
                                &session,
                                write,
                            );
                            Action::None
                        }
                        Ok(PaletteCommand::Work(args)) => {
                            let active_cwd = active_workspace_cwd(&state);
                            match crate::work::Console::open(
                                &runtime_dir,
                                state.active_workspace,
                                active_cwd,
                                &active_cfg,
                                &args,
                                &mut state.work,
                            ) {
                                Ok(console) => {
                                    work = Some(console);
                                    state.overlay = OverlayMode::Work;
                                    state.overlay_selected = 0;
                                }
                                Err(e) => state.status_message = Some(e),
                            }
                            Action::None
                        }
                        Ok(PaletteCommand::Chat(workspace)) => {
                            want_chat = Some((workspace, None, None));
                            Action::None
                        }
                        Ok(PaletteCommand::IssuePreview { issue_url, role }) => {
                            let cwd = active_workspace_cwd(&state)
                                .or_else(|| std::env::current_dir().ok())
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| ".".to_string());
                            let notice = match daemon.call(RequestBody::IssuePreview {
                                issue_url,
                                role,
                                worktree: cwd,
                                instructions: None,
                            }) {
                                Ok(ResponseBody::IssuePreview {
                                    issue_number,
                                    title,
                                    role,
                                    existing_threads,
                                    existing_prs,
                                    review_digest,
                                    ..
                                }) => {
                                    let short_title: String = title.chars().take(28).collect();
                                    let short_dig: String =
                                        review_digest.chars().take(10).collect();
                                    format!(
                                        "Issue #{issue_number} [{role}] t={} pr={} id={short_dig}: {short_title}",
                                        existing_threads.len(),
                                        existing_prs.len()
                                    )
                                }
                                Ok(ResponseBody::Error { message, .. }) => {
                                    format!("Issue preview error: {message}")
                                }
                                Ok(_) => "Issue preview: unexpected daemon reply".to_string(),
                                Err(e) => format!("Issue preview failed: {e}"),
                            };
                            state.status_message = Some(notice);
                            Action::None
                        }
                        Ok(PaletteCommand::Catalog(args)) => {
                            state.catalog_pending = None;
                            state.overlay = OverlayMode::Catalog;
                            state.overlay_selected = 0;
                            let result = cfg_root
                                .as_deref()
                                .ok_or_else(|| "missing config root".to_string())
                                .and_then(|root| {
                                    catalog_command(
                                        root,
                                        &args,
                                        poimen_config::catalog::Review::Preview,
                                    )
                                });
                            let rows = match result {
                                Ok(report) => {
                                    state.catalog_pending =
                                        report.receipt.map(|receipt| (args, receipt));
                                    report.lines
                                }
                                Err(e) => vec![e],
                            };
                            state.catalog_lines = format_catalog_lines(&rows);
                            Action::None
                        }
                        Ok(PaletteCommand::OpenPatternsOverlay) => Action::OpenPatternsOverlay,
                        Ok(PaletteCommand::OpenBacklogOverlay) => Action::OpenBacklogOverlay,
                        Ok(PaletteCommand::OpenAccountsOverlay) => Action::OpenAccountsOverlay,
                        Ok(PaletteCommand::OpenConfig(sec)) => Action::OpenConfig(sec),
                        Ok(PaletteCommand::OpenFanout) => Action::OpenFanout,
                        Ok(PaletteCommand::OpenRunsOverlay) => Action::OpenRunsOverlay,
                        Ok(PaletteCommand::OpenEventsOverlay) => Action::OpenEventsOverlay,
                        Ok(PaletteCommand::RunPattern { name, task }) => {
                            run_pattern_in_tui(
                                &mut daemon,
                                &runtime_dir,
                                &mut state,
                                &mut tab_layouts,
                                &mut router,
                                &active_cfg,
                                cfg_root.as_deref(),
                                &name,
                                task.as_deref(),
                            );
                            Action::None
                        }
                        Ok(PaletteCommand::GitCommit { message }) => {
                            if committing.is_some() {
                                state.status_message = Some("a commit is already running".into());
                            } else {
                                committing = start_commit(&runtime_dir, &mut state, message);
                            }
                            Action::None
                        }
                        Ok(PaletteCommand::SendCtrlBackslash) => Action::SendPty(vec![0x1c]),
                        Ok(PaletteCommand::ToggleReadOnly) => Action::ToggleReadOnly,
                        Ok(PaletteCommand::Intervene) => {
                            if let Some(fid) = state.panes.focused() {
                                state.read_only_panes.remove(&fid);
                                router.focus = FocusMode::Pty;
                                state.status_message =
                                    Some(format!("unlocked {fid} for intervention [RW]"));
                            }
                            Action::None
                        }
                        Ok(PaletteCommand::SpawnRole {
                            role,
                            task,
                            choices,
                        }) => {
                            spawn_role_in_tui(
                                &mut daemon,
                                &runtime_dir,
                                &mut state,
                                &mut tab_layouts,
                                &mut router,
                                &active_cfg,
                                cfg_root.as_deref(),
                                &role,
                                choices,
                                task.as_deref(),
                            );
                            Action::None
                        }
                        Ok(PaletteCommand::CreateRole {
                            name,
                            vendor,
                            skills,
                        }) => {
                            if let Err(msg) = validate_slug(&name) {
                                state.status_message = Some(msg);
                            } else if let Some(unknown) = skills
                                .iter()
                                .find(|s| !state.skill_rows.iter().any(|row| &row.name == *s))
                            {
                                state.status_message = Some(format!("unknown skill {unknown:?}"));
                            } else if !active_cfg.vendors.contains_key(&vendor) {
                                state.status_message = Some(format!("unknown vendor {vendor:?}"));
                            } else if let Some(ref root_path) = cfg_root {
                                let spec = RoleSpec {
                                    required_capabilities: Vec::new(),
                                    name: name.clone(),
                                    vendor,
                                    model: None,
                                    fallback: Vec::new(),
                                    must_differ_from: None,
                                    worktree: false,
                                    can_spawn: false,
                                    resource_role: RoleResourceTier::Worker,
                                    permission_ceiling: PermissionCeiling::Edit,
                                    read_only_default: false,
                                    skills,
                                    prompt: None,
                                    builtin: false,
                                };
                                match upsert_role_in_toml(&user_file(root_path), &spec) {
                                    Ok(()) => {
                                        reload_config_quiet(
                                            &mut state,
                                            &mut current_cfg,
                                            &mut router,
                                            &mut guard,
                                            root_path,
                                            project_cfg.as_deref(),
                                            euid,
                                        );
                                        state.status_message =
                                            Some(format!("created role {name:?}"));
                                    }
                                    Err(e) => {
                                        state.status_message =
                                            Some(format!("failed to save role: {e}"));
                                    }
                                }
                            } else {
                                state.status_message =
                                    Some("no config root (HOME/XDG_CONFIG_HOME unset)".into());
                            }
                            Action::None
                        }
                        Ok(PaletteCommand::RoleAddSkill { role, skill }) => {
                            if let Some(ref root_path) = cfg_root {
                                if !state.skill_rows.iter().any(|row| row.name == skill) {
                                    state.status_message = Some(format!("unknown skill {skill:?}"));
                                } else if let Some(spec) = active_cfg.roles.get(&role) {
                                    match mutate_role_skill_in_toml(
                                        &user_file(root_path),
                                        spec,
                                        &skill,
                                        true,
                                    ) {
                                        Ok(_) => {
                                            reload_config_quiet(
                                                &mut state,
                                                &mut current_cfg,
                                                &mut router,
                                                &mut guard,
                                                root_path,
                                                project_cfg.as_deref(),
                                                euid,
                                            );
                                            state.status_message = Some(format!(
                                                "added skill {skill:?} to role {role:?}"
                                            ));
                                        }
                                        Err(e) => {
                                            state.status_message =
                                                Some(format!("failed to update role: {e}"));
                                        }
                                    }
                                } else {
                                    state.status_message = Some(format!("unknown role {role:?}"));
                                }
                            }
                            Action::None
                        }
                        Ok(PaletteCommand::CreateSkill { name, description }) => {
                            if let Some(ref root_path) = cfg_root {
                                let desc = description.unwrap_or_default();
                                match create_skill_file(
                                    &user_skills_dir(root_path),
                                    &name,
                                    &desc,
                                    None,
                                ) {
                                    Ok(path) => {
                                        refresh_roles_and_skills_rows(
                                            &mut state,
                                            &active_cfg,
                                            Some(root_path),
                                        );
                                        open_file_in_editor_tab(
                                            &mut daemon,
                                            &runtime_dir,
                                            &mut state,
                                            &mut tab_layouts,
                                            &mut router,
                                            &path,
                                            &name,
                                        );
                                    }
                                    Err(e) => {
                                        state.status_message =
                                            Some(format!("failed to create skill: {e}"));
                                    }
                                }
                            }
                            Action::None
                        }
                        Ok(PaletteCommand::ToggleSkillGlobal { skill }) => {
                            let currently_global = state
                                .skill_rows
                                .iter()
                                .find(|s| s.name == skill)
                                .is_some_and(|s| s.is_global);
                            toggle_skill_global_in_tui(
                                &mut state,
                                &mut current_cfg,
                                cfg_root.as_deref(),
                                project_cfg.as_deref(),
                                euid,
                                &skill,
                                !currently_global,
                            );
                            Action::None
                        }
                        Ok(PaletteCommand::StartAgent {
                            name,
                            program,
                            args,
                        }) => {
                            let ws = state
                                .active_workspace
                                .or_else(|| state.active_session().and_then(|s| s.workspace));
                            let target_tab_res = match ws {
                                Some(w) => match daemon
                                    .call(RequestBody::CreateTab { workspace: w })
                                {
                                    Ok(ResponseBody::TabCreated { tab }) => Ok((w, tab)),
                                    Ok(ResponseBody::Error { code, message }) => {
                                        Err(format!("create tab failed ({code:?}): {message}"))
                                    }
                                    Ok(other) => Err(format!("unexpected tab reply: {other:?}")),
                                    Err(e) => Err(e),
                                },
                                None => Err("no active workspace".to_string()),
                            };
                            match target_tab_res {
                                Ok((w, tab)) => {
                                    let prog = program.unwrap_or_else(default_shell);
                                    match create_command_session_with_env(
                                        &mut daemon,
                                        prog,
                                        args,
                                        None,
                                        Some(w),
                                        Some(tab),
                                        BTreeMap::new(),
                                        Some(poimen_protocol::coordination::AgentPolicy {
                                            name: name.clone(),
                                            role: None,
                                            provider: None,
                                            model: None,
                                            worktree_path: None,
                                            can_spawn: false,
                                            read_only: false,
                                            permission_ceiling: "deny".into(),
                                            account: None,
                                        }),
                                    ) {
                                        Ok((sid, _, _, _)) => {
                                            if let Ok(fresh) = load_sessions(
                                                &mut daemon,
                                                &runtime_dir,
                                                &state.sessions,
                                            ) {
                                                state.sessions = fresh;
                                                switch_to_tab(
                                                    &mut state,
                                                    &mut tab_layouts,
                                                    tab,
                                                    Some(sid),
                                                );
                                                router.focus = FocusMode::Pty;
                                                state.status_message =
                                                    Some(format!("started agent @{name} in {tab}"));
                                            }
                                        }
                                        Err(e) => state.status_message = Some(e),
                                    }
                                }
                                Err(e) => state.status_message = Some(e),
                            }
                            Action::None
                        }
                        Err(msg) => {
                            state.status_message = Some(msg);
                            Action::None
                        }
                    },
                    other => other,
                };

                match resolved_action {
                    Action::None
                    | Action::PrefixChanged(_)
                    | Action::LeaderChanged
                    | Action::OpenCommandPalette
                    | Action::CancelCommand
                    | Action::OpenFilter
                    | Action::SubmitCommand(_) => {}
                    Action::OpenActions => {
                        actions = Some(crate::layout::actions::Menu::from_state(&state));
                        state.status_message = None;
                        needs_draw = true;
                    }
                    Action::FocusAgent(sid) => {
                        if let Some(dock) = chat_docks.get_mut(&state.active_workspace) {
                            dock.focus_shell();
                        }
                        focus_session_anywhere(&mut state, &mut tab_layouts, sid, &mut tracker);
                        router.focus = FocusMode::Pty;
                        state.status_message = None;
                        needs_draw = true;
                    }
                    Action::FocusThread(thread) => {
                        let focused_existing = chat_docks
                            .get_mut(&state.active_workspace)
                            .is_some_and(|d| d.focus_thread(thread))
                            || chat_docks.values_mut().any(|d| d.focus_thread(thread));
                        if !focused_existing {
                            let ws = state
                                .sidebar
                                .chat_threads
                                .iter()
                                .find(|t| t.thread == thread)
                                .and_then(|t| t.workspace)
                                .or(state.active_workspace)
                                .map(|w| w.to_string());
                            want_chat = Some((ws, None, Some(thread)));
                        }
                        router.focus = FocusMode::Pty;
                        state.status_message = None;
                        needs_draw = true;
                    }
                    Action::SelectWorkspace(ws) => {
                        state.active_workspace = Some(ws);
                        if let Some(sid) = state
                            .sessions
                            .iter()
                            .find(|s| s.workspace == Some(ws))
                            .map(|s| s.id)
                        {
                            if let Some(dock) = chat_docks.get_mut(&state.active_workspace) {
                                dock.focus_shell();
                            }
                            focus_session_anywhere(&mut state, &mut tab_layouts, sid, &mut tracker);
                            router.focus = FocusMode::Pty;
                        }
                        state.status_message = None;
                        needs_draw = true;
                    }
                    Action::FilterUpdated(_) => {
                        state.tree_selected = 0;
                    }
                    Action::FocusNav => {
                        state.sidebar_open = true;
                    }
                    Action::FocusPty => {
                        if state.has_topology() {
                            let rows = state.tree_rows();
                            if let Some(row) = rows.get(state.tree_selected).cloned() {
                                match row {
                                    TreeRow::GroupHeader { key, .. } => {
                                        if !state.sidebar.collapsed_groups.remove(&key) {
                                            state.sidebar.collapsed_groups.insert(key);
                                        }
                                    }
                                    TreeRow::Workspace { id, .. } => {
                                        state.collapsed_workspaces.remove(&id);
                                        if let Some(s) =
                                            state.sessions.iter().find(|s| s.workspace == Some(id))
                                        {
                                            let sid = s.id;
                                            focus_session_anywhere(
                                                &mut state,
                                                &mut tab_layouts,
                                                sid,
                                                &mut tracker,
                                            );
                                        }
                                    }
                                    TreeRow::Tab { id, .. }
                                        if state.sessions.iter().any(|s| s.tab == Some(id)) =>
                                    {
                                        switch_to_tab(&mut state, &mut tab_layouts, id, None);
                                    }
                                    TreeRow::Tab { .. } => {}
                                    TreeRow::Pane { session, .. } => {
                                        if let Some(dock) =
                                            chat_docks.get_mut(&state.active_workspace)
                                        {
                                            dock.focus_shell();
                                        }
                                        focus_session_anywhere(
                                            &mut state,
                                            &mut tab_layouts,
                                            session,
                                            &mut tracker,
                                        );
                                    }
                                    TreeRow::Thread {
                                        thread, workspace, ..
                                    } => {
                                        let focused_existing = chat_docks
                                            .get_mut(&state.active_workspace)
                                            .is_some_and(|d| d.focus_thread(thread))
                                            || chat_docks
                                                .values_mut()
                                                .any(|d| d.focus_thread(thread));
                                        if !focused_existing {
                                            want_chat = Some((
                                                workspace.map(|w| w.to_string()),
                                                None,
                                                Some(thread),
                                            ));
                                        }
                                    }
                                    row
                                    @ (TreeRow::Machine { .. } | TreeRow::RemotePane { .. }) => {
                                        want_remote = activate_remote_row(&mut state, &row);
                                    }
                                }
                            }
                        }
                    }
                    Action::TreeCollapse => {
                        let rows = state.tree_rows();
                        if let Some(row) = rows.get(state.tree_selected).cloned() {
                            match row {
                                TreeRow::GroupHeader { key, .. } => {
                                    state.sidebar.collapsed_groups.insert(key);
                                }
                                TreeRow::Workspace { id, .. } => {
                                    state.collapsed_workspaces.insert(id);
                                }
                                TreeRow::Tab { id, .. } => {
                                    state.collapsed_tabs.insert(id);
                                }
                                TreeRow::Pane {
                                    tab: Some(tab_id), ..
                                } => {
                                    state.collapsed_tabs.insert(tab_id);
                                    let new_rows = state.tree_rows();
                                    if let Some(pos) = new_rows.iter().position(
                                        |r| matches!(r, TreeRow::Tab { id, .. } if *id == tab_id),
                                    ) {
                                        state.tree_selected = pos;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Action::TreeExpandOrFocus => {
                        let rows = state.tree_rows();
                        if let Some(row) = rows.get(state.tree_selected).cloned() {
                            match row {
                                TreeRow::GroupHeader { key, collapsed, .. } => {
                                    if collapsed {
                                        state.sidebar.collapsed_groups.remove(&key);
                                    } else {
                                        state.sidebar.collapsed_groups.insert(key);
                                    }
                                }
                                TreeRow::Workspace { id, collapsed, .. } => {
                                    if collapsed {
                                        state.collapsed_workspaces.remove(&id);
                                    } else if let Some(s) =
                                        state.sessions.iter().find(|s| s.workspace == Some(id))
                                    {
                                        let sid = s.id;
                                        focus_session_anywhere(
                                            &mut state,
                                            &mut tab_layouts,
                                            sid,
                                            &mut tracker,
                                        );
                                        router.focus = FocusMode::Pty;
                                    }
                                }
                                TreeRow::Tab { id, collapsed, .. } => {
                                    if collapsed {
                                        state.collapsed_tabs.remove(&id);
                                    } else if state.sessions.iter().any(|s| s.tab == Some(id)) {
                                        switch_to_tab(&mut state, &mut tab_layouts, id, None);
                                        router.focus = FocusMode::Pty;
                                    }
                                }
                                TreeRow::Pane { session, .. } => {
                                    if let Some(dock) = chat_docks.get_mut(&state.active_workspace)
                                    {
                                        dock.focus_shell();
                                    }
                                    focus_session_anywhere(
                                        &mut state,
                                        &mut tab_layouts,
                                        session,
                                        &mut tracker,
                                    );
                                    router.focus = FocusMode::Pty;
                                }
                                TreeRow::Thread {
                                    thread, workspace, ..
                                } => {
                                    let focused_existing = chat_docks
                                        .get_mut(&state.active_workspace)
                                        .is_some_and(|d| d.focus_thread(thread))
                                        || chat_docks.values_mut().any(|d| d.focus_thread(thread));
                                    if !focused_existing {
                                        want_chat = Some((
                                            workspace.map(|w| w.to_string()),
                                            None,
                                            Some(thread),
                                        ));
                                    }
                                    router.focus = FocusMode::Pty;
                                }
                                row @ (TreeRow::Machine { .. } | TreeRow::RemotePane { .. }) => {
                                    want_remote = activate_remote_row(&mut state, &row);
                                }
                            }
                        }
                    }
                    Action::RenameTab => {
                        if let Some(tab) = state.active_tab {
                            edit_group_label(&mut router, &state, tab.workspace(), Some(tab));
                        } else {
                            state.status_message = Some("no active tab".into());
                        }
                    }
                    Action::RenameWorkspace => {
                        if let Some(ws) = state.active_workspace {
                            edit_group_label(&mut router, &state, ws, None);
                        } else {
                            state.status_message = Some("no active workspace".into());
                        }
                    }
                    Action::CloseWorkspace | Action::CloseTab | Action::CloseSelected => {
                        let target = match resolved_action {
                            Action::CloseWorkspace => state.active_workspace.map(|ws| (ws, None)),
                            Action::CloseTab => {
                                state.active_tab.map(|tab| (tab.workspace(), Some(tab)))
                            }
                            _ if state.sidebar_open => match state
                                .tree_rows()
                                .get(state.tree_selected)
                            {
                                Some(TreeRow::Workspace { id, .. }) => Some((*id, None)),
                                Some(TreeRow::Tab { id, .. }) => Some((id.workspace(), Some(*id))),
                                _ => None,
                            },
                            _ => None,
                        };
                        if let Some((ws, tab)) = target {
                            closing = Some(ClosePrompt::capture(&state, ws, tab));
                        } else {
                            state.status_message =
                                Some("select a local workspace or tab to close".into());
                        }
                    }
                    Action::RenameSelected => {
                        if let Some((id, label)) = state.selected_label() {
                            router.edit_label(id, label);
                        } else {
                            state.status_message =
                                Some("select an item in the explorer first".into());
                        }
                    }
                    Action::ApplyRename { target, name } => {
                        match set_label(
                            &mut daemon,
                            &runtime_dir,
                            &mut state,
                            &target,
                            Some(name.clone()),
                        ) {
                            Ok(message) => state.status_message = Some(message),
                            Err(error) => {
                                router.edit_label(target, Some(name));
                                rename_error = Some(error);
                            }
                        }
                    }
                    Action::TreeAdd => {
                        let rows = state.tree_rows();
                        match rows.get(state.tree_selected).cloned() {
                            Some(target @ (TreeRow::Workspace { .. } | TreeRow::Tab { .. })) => {
                                let created = match target {
                                    TreeRow::Workspace { id, .. } => {
                                        create_new_tab_with_shell(&mut daemon, &active_cfg, id)
                                    }
                                    TreeRow::Tab { id, .. } => create_shell_session(
                                        &mut daemon,
                                        &active_cfg,
                                        Some(id.workspace()),
                                        Some(id),
                                    )
                                    .map(|(sid, ..)| (sid, id)),
                                    _ => unreachable!(),
                                };
                                match created {
                                    Ok((sid, tab)) => {
                                        match load_sessions(
                                            &mut daemon,
                                            &runtime_dir,
                                            &state.sessions,
                                        ) {
                                            Ok(fresh) => {
                                                state.sessions = fresh;
                                                switch_to_tab(
                                                    &mut state,
                                                    &mut tab_layouts,
                                                    tab,
                                                    Some(sid),
                                                );
                                                router.focus = FocusMode::Pty;
                                                state.status_message =
                                                    Some(format!("opened {sid} in {tab}"));
                                            }
                                            Err(e) => state.status_message = Some(e),
                                        }
                                    }
                                    Err(e) => {
                                        router.focus = FocusMode::Nav;
                                        state.status_message = Some(e);
                                    }
                                }
                            }
                            _ => {
                                let (ws, tab) = state
                                    .active_session()
                                    .map(|s| (s.workspace, s.tab))
                                    .unwrap_or((state.active_workspace, state.active_tab));
                                match create_shell_session(&mut daemon, &active_cfg, ws, tab) {
                                    Ok((new_id, _, _, _)) => {
                                        if let Ok(fresh) = load_sessions(
                                            &mut daemon,
                                            &runtime_dir,
                                            &state.sessions,
                                        ) {
                                            state.sessions = fresh;
                                            state.panes.split_focused(SplitAxis::Vertical, new_id);
                                            sync_selected_to_focused(&mut state);
                                            router.focus = FocusMode::Pty;
                                            state.status_message =
                                                Some(format!("added pane {new_id}"));
                                        }
                                    }
                                    Err(e) => state.status_message = Some(e),
                                }
                            }
                        }
                    }
                    Action::SendPty(bytes) => {
                        state.selection = None;
                        if let Some(fid) = state.panes.focused() {
                            if state.read_only_panes.contains(&fid) {
                                state.status_message = Some(
                                    "pane is read-only [RO]; press Ctrl-b l, Space a l, or :intervene to send input"
                                        .to_string(),
                                );
                            } else if let Some(h) = holders.get_mut(&fid) {
                                if let Err(e) = h.write_input(bytes) {
                                    state.status_message = Some(e);
                                } else {
                                    dirty_panes.insert(fid);
                                }
                            }
                        }
                    }
                    Action::ToggleReadOnly => {
                        if let Some(fid) = state.panes.focused() {
                            if !state.read_only_panes.remove(&fid) {
                                state.read_only_panes.insert(fid);
                                state.status_message =
                                    Some(format!("locked {fid} in read-only observation [RO]"));
                            } else {
                                state.status_message =
                                    Some(format!("unlocked {fid} for intervention [RW]"));
                            }
                        }
                    }
                    Action::SelectNext => {
                        if state.has_topology() && router.focus == FocusMode::Nav {
                            let rows = state.tree_rows();
                            if !rows.is_empty() {
                                state.tree_selected = (state.tree_selected + 1) % rows.len();
                            }
                        } else if !state.sessions.is_empty() {
                            state.selected = (state.selected + 1) % state.sessions.len();
                            let sid = state.sessions[state.selected].id;
                            focus_session_anywhere(&mut state, &mut tab_layouts, sid, &mut tracker);
                        }
                    }
                    Action::SelectPrev => {
                        if state.has_topology() && router.focus == FocusMode::Nav {
                            let rows = state.tree_rows();
                            if !rows.is_empty() {
                                state.tree_selected = if state.tree_selected == 0 {
                                    rows.len() - 1
                                } else {
                                    state.tree_selected - 1
                                };
                            }
                        } else if !state.sessions.is_empty() {
                            state.selected = if state.selected == 0 {
                                state.sessions.len() - 1
                            } else {
                                state.selected - 1
                            };
                            let sid = state.sessions[state.selected].id;
                            focus_session_anywhere(&mut state, &mut tab_layouts, sid, &mut tracker);
                        }
                    }
                    Action::ToggleSidebar => {
                        state.sidebar_open = !state.sidebar_open;
                    }
                    Action::SidebarToggleSettle => {
                        let target = state
                            .tree_rows()
                            .get(state.tree_selected)
                            .and_then(|row| match row {
                                TreeRow::Pane { session, .. } => Some(*session),
                                _ => None,
                            })
                            .or_else(|| state.panes.focused());
                        if let Some(sid) = target {
                            let settled = state.sidebar.toggle_settle(sid);
                            state.status_message = Some(if settled {
                                format!("Settled {sid}")
                            } else {
                                format!("Unsettled {sid}")
                            });
                        }
                    }
                    Action::SidebarToggleSnooze => {
                        let target = state
                            .tree_rows()
                            .get(state.tree_selected)
                            .and_then(|row| match row {
                                TreeRow::Pane { session, .. } => Some(*session),
                                _ => None,
                            })
                            .or_else(|| state.panes.focused());
                        if let Some(sid) = target {
                            let snoozed = state.sidebar.toggle_snooze(
                                sid,
                                Instant::now(),
                                crate::workspace_tree::DEFAULT_SIDEBAR_SNOOZE,
                            );
                            state.status_message = Some(if snoozed {
                                format!("Snoozed {sid} (1h; auto-wakes on waiting)")
                            } else {
                                format!("Unsnoozed {sid}")
                            });
                        }
                    }
                    Action::SidebarCyclePresentation => {
                        state.sidebar.cycle_presentation();
                        state.tree_selected = 0;
                        state.status_message = Some(format!(
                            "Sidebar: {} · {}",
                            state.sidebar.presentation.label(),
                            state.sidebar.grouping.label()
                        ));
                    }
                    Action::SidebarSetPresentation(p) => {
                        state.sidebar.set_presentation(p);
                        state.tree_selected = 0;
                        state.status_message = Some(format!(
                            "Sidebar: {} · {}",
                            state.sidebar.presentation.label(),
                            state.sidebar.grouping.label()
                        ));
                    }
                    Action::SidebarCycleGrouping => {
                        state.sidebar.cycle_grouping();
                        state.tree_selected = 0;
                        state.status_message = Some(format!(
                            "Sidebar grouping: {}",
                            state.sidebar.grouping.label()
                        ));
                    }
                    Action::SidebarToggleHideSettled => {
                        state.sidebar.hide_settled = !state.sidebar.hide_settled;
                        state.tree_selected = 0;
                        state.status_message = Some(if state.sidebar.hide_settled {
                            "Sidebar: hiding settled".into()
                        } else {
                            "Sidebar: showing settled".into()
                        });
                    }
                    Action::SidebarToggleHideSnoozed => {
                        state.sidebar.hide_snoozed = !state.sidebar.hide_snoozed;
                        state.tree_selected = 0;
                        state.status_message = Some(if state.sidebar.hide_snoozed {
                            "Sidebar: hiding snoozed (waiting still wakes)".into()
                        } else {
                            "Sidebar: showing snoozed".into()
                        });
                    }
                    Action::SidebarCycleHostFilter => {
                        state.sidebar.cycle_host_filter();
                        state.tree_selected = 0;
                        state.status_message = Some(format!(
                            "Sidebar host filter: {}",
                            state.sidebar.host_filter.label()
                        ));
                    }
                    Action::NewSession | Action::NewTab => {
                        let ws = state
                            .active_workspace
                            .or_else(|| state.active_session().and_then(|s| s.workspace));
                        let created = match ws {
                            Some(w) => create_new_tab_with_shell(&mut daemon, &active_cfg, w)
                                .map(|(sid, tab)| (sid, Some(tab))),
                            None => create_shell_session(&mut daemon, &active_cfg, None, None)
                                .map(|(sid, _, tab, _)| (sid, tab)),
                        };
                        match created {
                            Ok((new_id, tab_opt)) => {
                                if let Ok(fresh) =
                                    load_sessions(&mut daemon, &runtime_dir, &state.sessions)
                                {
                                    state.sessions = fresh;
                                    if let Some(tab) = tab_opt {
                                        switch_to_tab(
                                            &mut state,
                                            &mut tab_layouts,
                                            tab,
                                            Some(new_id),
                                        );
                                        state.status_message = Some(format!("new tab {tab}"));
                                    } else {
                                        state.panes.focus_session(new_id);
                                        sync_selected_to_focused(&mut state);
                                        state.status_message = Some(format!("started {new_id}"));
                                    }
                                    router.focus = FocusMode::Pty;
                                }
                            }
                            Err(e) => state.status_message = Some(e),
                        }
                    }
                    Action::NewWorkspace => {
                        match create_new_workspace_with_shell(&mut daemon, &active_cfg) {
                            Ok((sid, ws, tab)) => {
                                if let Ok(fresh) =
                                    load_sessions(&mut daemon, &runtime_dir, &state.sessions)
                                {
                                    state.sessions = fresh;
                                    switch_to_tab(&mut state, &mut tab_layouts, tab, Some(sid));
                                    router.focus = FocusMode::Pty;
                                    state.status_message =
                                        Some(format!("new workspace {ws} ({tab})"));
                                }
                            }
                            Err(e) => state.status_message = Some(e),
                        }
                    }
                    Action::NextTab => {
                        let tabs = build_tab_bar(
                            &state.sessions,
                            state.active_workspace,
                            state.active_tab,
                        );
                        if tabs.len() > 1 {
                            let cur = tabs.iter().position(|t| t.is_active).unwrap_or(0);
                            let next = tabs[(cur + 1) % tabs.len()].id;
                            switch_to_tab(&mut state, &mut tab_layouts, next, None);
                            router.focus = FocusMode::Pty;
                        }
                    }
                    Action::PrevTab => {
                        let tabs = build_tab_bar(
                            &state.sessions,
                            state.active_workspace,
                            state.active_tab,
                        );
                        if tabs.len() > 1 {
                            let cur = tabs.iter().position(|t| t.is_active).unwrap_or(0);
                            let prev = tabs[(cur + tabs.len() - 1) % tabs.len()].id;
                            switch_to_tab(&mut state, &mut tab_layouts, prev, None);
                            router.focus = FocusMode::Pty;
                        }
                    }
                    Action::SelectTabIndex(idx) => {
                        let tabs = build_tab_bar(
                            &state.sessions,
                            state.active_workspace,
                            state.active_tab,
                        );
                        if let Some(target) = tabs.get(idx) {
                            switch_to_tab(&mut state, &mut tab_layouts, target.id, None);
                            router.focus = FocusMode::Pty;
                        }
                    }
                    Action::JumpNextAttention => {
                        if state.overlay == OverlayMode::Attention {
                            state.overlay = OverlayMode::None;
                            router.focus = FocusMode::Pty;
                        } else {
                            state.pending = load_pending(&mut daemon);
                            refresh_attention_inbox(&mut state, &chat_docks);
                            state.overlay_selected = 0;
                            state.overlay = OverlayMode::Attention;
                        }
                    }
                    Action::OpenRolesOverlay => {
                        if roles_skills_studio
                            .as_ref()
                            .is_some_and(|s| s.tab == crate::roles_skills_studio::StudioTab::Roles)
                        {
                            roles_skills_studio = None;
                            state.overlay = OverlayMode::None;
                        } else {
                            let root = cfg_root.clone().unwrap_or_else(|| PathBuf::from("."));
                            let cwd =
                                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                            let live: Vec<_> = state
                                .sessions
                                .iter()
                                .filter_map(|s| {
                                    Some(crate::roles_skills_studio::LiveAgentRef {
                                        name: s
                                            .agent_name
                                            .clone()
                                            .unwrap_or_else(|| s.id.to_string()),
                                        role: s.agent_role.clone()?,
                                    })
                                })
                                .collect();
                            match crate::roles_skills_studio::RolesSkillsStudio::open(
                                crate::roles_skills_studio::StudioTab::Roles,
                                &root,
                                &cwd,
                                &active_cfg,
                                live,
                            ) {
                                Ok(studio) => {
                                    roles_skills_studio = Some(studio);
                                    state.overlay = OverlayMode::Roles;
                                }
                                Err(e) => {
                                    refresh_roles_and_skills_rows(
                                        &mut state,
                                        &active_cfg,
                                        cfg_root.as_deref(),
                                    );
                                    state.overlay_selected = 0;
                                    state.overlay = OverlayMode::Roles;
                                    state.status_message = Some(e);
                                }
                            }
                        }
                    }
                    Action::OpenSkillsOverlay => {
                        if roles_skills_studio
                            .as_ref()
                            .is_some_and(|s| s.tab == crate::roles_skills_studio::StudioTab::Skills)
                        {
                            roles_skills_studio = None;
                            state.overlay = OverlayMode::None;
                        } else {
                            let root = cfg_root.clone().unwrap_or_else(|| PathBuf::from("."));
                            let cwd =
                                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                            let live: Vec<_> = state
                                .sessions
                                .iter()
                                .filter_map(|s| {
                                    Some(crate::roles_skills_studio::LiveAgentRef {
                                        name: s
                                            .agent_name
                                            .clone()
                                            .unwrap_or_else(|| s.id.to_string()),
                                        role: s.agent_role.clone()?,
                                    })
                                })
                                .collect();
                            match crate::roles_skills_studio::RolesSkillsStudio::open(
                                crate::roles_skills_studio::StudioTab::Skills,
                                &root,
                                &cwd,
                                &active_cfg,
                                live,
                            ) {
                                Ok(studio) => {
                                    roles_skills_studio = Some(studio);
                                    state.overlay = OverlayMode::Skills;
                                }
                                Err(e) => {
                                    refresh_roles_and_skills_rows(
                                        &mut state,
                                        &active_cfg,
                                        cfg_root.as_deref(),
                                    );
                                    state.overlay_selected = 0;
                                    state.overlay = OverlayMode::Skills;
                                    state.status_message = Some(e);
                                }
                            }
                        }
                    }
                    Action::OpenChangesOverlay => {
                        if state.overlay == OverlayMode::Changes {
                            changes_loader.cancel_all();
                            state.overlay = OverlayMode::None;
                        } else {
                            refresh_changes_modal(
                                &runtime_dir,
                                &mut state,
                                &mut changes_loader,
                                true,
                            );
                            state.overlay = OverlayMode::Changes;
                        }
                    }
                    Action::OpenTasksOverlay => {
                        state.overlay = if state.overlay == OverlayMode::Tasks {
                            OverlayMode::None
                        } else {
                            refresh_all_sessions_memory(&runtime_dir, &mut state, &mut holders);
                            state.overlay_selected = 0;
                            OverlayMode::Tasks
                        };
                    }
                    Action::OpenMachinesOverlay | Action::OpenNetwork | Action::OpenSsh(_) => {
                        let tab = match resolved_action {
                            Action::OpenSsh(_) => Tab::Ssh,
                            Action::OpenNetwork => Tab::Network,
                            _ => Tab::Hosts,
                        };
                        state.network.mesh = active_cfg.mesh.clone();
                        state.machine_rows = configured_machines(&active_cfg);
                        host_probes = None;
                        refresh_network(&mut daemon, &mut state);
                        network::select(&mut state, tab);
                        if let Action::OpenSsh(Some(input)) = resolved_action {
                            state.network.screen =
                                Screen::Ssh(network::ssh::Form { peer: None, input });
                        }
                        state.overlay = OverlayMode::Machines;
                        needs_draw = true;
                    }
                    Action::OpenPluginsOverlay => {
                        state.plugins = Default::default();
                        state.plugins.refresh(&mut |r| daemon.call(r));
                        state.overlay_selected = 0;
                        state.overlay = OverlayMode::Plugins;
                    }
                    Action::OpenChat => want_chat = Some((None, None, None)),
                    Action::OpenFanout => {
                        if fanout.take().is_none() {
                            let root = cfg_root.clone().unwrap_or_else(|| PathBuf::from("."));
                            fanout = Some(crate::fanout::FanoutStudio::open(&root, &active_cfg));
                            let workspace = state.active_workspace.map(|w| w.to_string());
                            crate::fanout::spawn(
                                poimen_daemon::socket_path(&runtime_dir),
                                fanout_tx.clone(),
                                crate::fanout::FanoutUpdate::Listed,
                                move |c, until| {
                                    poimen_sdk::fanout::list(c, workspace.as_deref(), until)
                                },
                            );
                        }
                        needs_draw = true;
                    }
                    Action::OpenConfig(sec) => {
                        if config_studio.is_some() && sec.is_none() {
                            config_studio = None;
                        } else {
                            let initial_section = match sec.as_deref() {
                                Some("keys" | "keybindings" | "shortcuts") => {
                                    crate::config_studio::ConfigSection::Keybindings
                                }
                                Some("layout" | "tui") => {
                                    crate::config_studio::ConfigSection::Layout
                                }
                                Some("diag" | "diagnostics" | "effective") => {
                                    crate::config_studio::ConfigSection::Diagnostics
                                }
                                _ => crate::config_studio::ConfigSection::Appearance,
                            };
                            let resolved = current_cfg.as_ref().map(|c| c.get());
                            let mut fallback = resolved
                                .as_ref()
                                .map(|r| r.config.clone())
                                .unwrap_or_else(|| active_cfg.clone());
                            fallback.theme = state.theme.clone();
                            fallback.keymap = state.keymap.clone();
                            fallback.tui = state.tui.clone();
                            config_studio = Some(crate::config_studio::ConfigStudio::open(
                                initial_section,
                                resolved,
                                &fallback,
                                last_config_error.clone(),
                            ));
                        }
                        needs_draw = true;
                    }
                    Action::OpenAccountsOverlay => {
                        if accounts_studio.is_some() {
                            accounts_studio = None;
                        } else {
                            let root = cfg_root.clone().unwrap_or_else(|| PathBuf::from("."));
                            let ws = state.active_workspace.map(|w| w.to_string());
                            let studio = crate::accounts_studio::AccountsStudio::open(
                                &root,
                                ws,
                                std::collections::BTreeSet::new(),
                            );
                            accounts_studio = Some(studio);
                            spawn_accounts_quota_fetch(
                                poimen_daemon::socket_path(&runtime_dir),
                                None,
                                false,
                                accounts_tx.clone(),
                            );
                        }
                        needs_draw = true;
                    }
                    ops_action @ (Action::OpenBacklogOverlay
                    | Action::OpenRunsOverlay
                    | Action::OpenEventsOverlay) => {
                        let tab = match ops_action {
                            Action::OpenRunsOverlay => crate::ops_studio::OpsTab::Runs,
                            Action::OpenEventsOverlay => crate::ops_studio::OpsTab::Events,
                            _ => crate::ops_studio::OpsTab::Tasks,
                        };
                        if ops_studio.as_ref().is_some_and(|o| o.tab == tab) {
                            ops_studio = None;
                            state.overlay = OverlayMode::None;
                        } else if let Some(ws) = state.active_workspace {
                            let root = cfg_root.clone().unwrap_or_else(|| PathBuf::from("."));
                            let cwd =
                                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                            let mut studio = crate::ops_studio::OpsStudio::open(
                                tab,
                                ws,
                                &root,
                                &cwd,
                                &active_cfg,
                            );
                            refresh_ops_studio(&mut studio, &mut daemon);
                            ops_studio = Some(studio);
                            state.overlay = OverlayMode::Patterns;
                        } else {
                            state.status_message = Some("no active workspace".into());
                        }
                    }
                    Action::OpenPatternsOverlay => {
                        if patterns_studio.is_some() || state.overlay == OverlayMode::Patterns {
                            patterns_studio = None;
                            state.overlay = OverlayMode::None;
                        } else {
                            let root = cfg_root.clone().unwrap_or_else(|| PathBuf::from("."));
                            let cwd =
                                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                            match crate::patterns_studio::PatternsStudio::open(
                                &root,
                                &cwd,
                                &active_cfg,
                            ) {
                                Ok(mut studio) => {
                                    if let Some(ws) = state.active_workspace
                                        && let Ok(ResponseBody::Backlog { data }) =
                                            daemon.call(RequestBody::Backlog {
                                                workspace: ws,
                                                action: Box::new(
                                                    poimen_protocol::coordination::TaskAction::List {
                                                        state: None,
                                                        include_archived: false,
                                                    },
                                                ),
                                            })
                                        && let Some(arr) = data["tasks"].as_array()
                                    {
                                        let tasks = arr
                                            .iter()
                                            .filter_map(|t| {
                                                Some(crate::patterns_studio::BacklogTaskChoice {
                                                    id: t["id"].as_u64()?,
                                                    uid: t["uid"].as_str()?.to_owned(),
                                                    title: t["title"].as_str()?.to_owned(),
                                                    state: t["state"].as_str()?.to_owned(),
                                                })
                                            })
                                            .collect();
                                        studio.set_backlog_tasks(tasks);
                                    }
                                    patterns_studio = Some(studio);
                                    state.overlay = OverlayMode::Patterns;
                                }
                                Err(e) => {
                                    state.pattern_rows =
                                        load_tui_pattern_rows(cfg_root.as_deref(), &active_cfg);
                                    state.overlay_selected = 0;
                                    state.overlay = OverlayMode::Patterns;
                                    state.status_message = Some(e);
                                }
                            }
                        }
                    }
                    Action::EnterHistory
                    | Action::HistoryScroll(_)
                    | Action::HistoryEdge(_)
                    | Action::HistorySearch(_)
                    | Action::HistoryJump(_) => {
                        state.status_message = None;
                        match open_history(&mut state, &holders) {
                            Err(e) => {
                                router.focus = FocusMode::Pty;
                                state.status_message = Some(e);
                            }
                            Ok(sid) => {
                                router.focus = FocusMode::History;
                                let view = state.history.as_mut().expect("opened above");
                                view.query = None;
                                match &resolved_action {
                                    Action::HistoryScroll(n) => {
                                        // The holder clamps it to the history it has.
                                        view.scroll = view.scroll.saturating_add_signed(*n);
                                    }
                                    Action::HistoryEdge(top) => {
                                        view.scroll = if *top { u32::MAX } else { 0 };
                                    }
                                    Action::HistoryJump(older) if !view.matches.is_empty() => {
                                        let last = view.matches.len() - 1;
                                        let i = match (view.current, older) {
                                            (Some(i), true) => i.saturating_sub(1),
                                            (Some(i), false) => (i + 1).min(last),
                                            (None, _) => last,
                                        };
                                        view.scroll_to(i);
                                    }
                                    Action::HistorySearch(pattern) => {
                                        view.pattern = pattern.clone();
                                        let found = holders
                                            .get_mut(&sid)
                                            .ok_or_else(|| "pane disconnected".to_string())
                                            .and_then(|h| h.find_history(pattern));
                                        match found {
                                            Ok((lines, history_lines)) => {
                                                view.history_lines = history_lines;
                                                view.matches = lines
                                                    .into_iter()
                                                    .filter_map(|l| {
                                                        u32::try_from(l + history_lines as i32).ok()
                                                    })
                                                    .collect();
                                                view.current = None;
                                                // The newest match first, like a search upwards.
                                                if !view.matches.is_empty() {
                                                    view.scroll_to(view.matches.len() - 1);
                                                }
                                            }
                                            Err(e) => {
                                                view.matches.clear();
                                                view.current = None;
                                                state.status_message = Some(e);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                                dirty_panes.insert(sid);
                            }
                        }
                    }
                    Action::HistoryQuery(query) => {
                        state.status_message = None;
                        if let Some(view) = state.history.as_mut() {
                            view.query = query;
                        }
                    }
                    Action::HistoryVisual(mode) => {
                        state.status_message = None;
                        match mode {
                            None => {
                                state.selection = None;
                                router.set_history_visual(false);
                            }
                            Some(sel_mode) => {
                                if let Some(view) = state.history.as_ref() {
                                    let sid = view.sid;
                                    match state.selection.as_mut() {
                                        Some(sel) if sel.session == sid && sel.mode == sel_mode => {
                                            state.selection = None;
                                            router.set_history_visual(false);
                                        }
                                        Some(sel) if sel.session == sid => {
                                            sel.mode = sel_mode;
                                            sel.active_drag = false;
                                        }
                                        _ => {
                                            let start_pos = state
                                                .screens
                                                .get(&sid)
                                                .map(|s| CellPos {
                                                    row: usize::from(s.cursor_row)
                                                        .min(usize::from(s.rows).saturating_sub(1)),
                                                    col: usize::from(s.cursor_col)
                                                        .min(usize::from(s.cols).saturating_sub(1)),
                                                })
                                                .unwrap_or_default();
                                            state.selection = Some(PaneSelection::start_visual(
                                                sid, sel_mode, start_pos,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Action::HistoryCursor(motion) => {
                        state.status_message = None;
                        if let Some(view) = state.history.as_mut() {
                            let sid = view.sid;
                            if let Some(snap) = state.screens.get(&sid)
                                && let Some(sel) =
                                    state.selection.as_mut().filter(|s| s.session == sid)
                            {
                                let (new_pos, scroll_delta) =
                                    crate::selection::move_cursor(snap, sel.cursor, motion);
                                sel.cursor = new_pos;
                                if scroll_delta != 0 {
                                    let prev_scroll = view.scroll;
                                    view.scroll = view.scroll.saturating_add_signed(scroll_delta);
                                    if view.scroll != prev_scroll {
                                        let max_row = usize::from(snap.rows).saturating_sub(1);
                                        sel.anchor.row = if scroll_delta > 0 {
                                            sel.anchor.row.saturating_add(1).min(max_row)
                                        } else {
                                            sel.anchor.row.saturating_sub(1)
                                        };
                                        dirty_panes.insert(sid);
                                    }
                                }
                            }
                        }
                    }
                    Action::HistoryYank => {
                        if let Some(sel) = state.selection.take()
                            && let Some(snap) = state.screens.get(&sel.session)
                        {
                            let text = crate::selection::extract_text(snap, &sel);
                            if text.is_empty() {
                                state.status_message = Some("Selection is empty.".into());
                            } else {
                                let msg = copy_to_terminal(guard.terminal.backend_mut(), text);
                                state.status_message = Some(msg);
                            }
                        }
                        router.set_history_visual(false);
                    }
                    Action::ExitHistory => {
                        state.status_message = None;
                        state.selection = None;
                        router.set_history_visual(false);
                        if let Some(view) = state.history.take() {
                            dirty_panes.insert(view.sid);
                        }
                    }
                    Action::ResizePane(axis, grow) => {
                        let dock_resized = chat_docks
                            .get_mut(&state.active_workspace)
                            .filter(|d| {
                                d.has_multiple_panes()
                                    && (d.focused() || state.panes.pane_count() <= 1)
                            })
                            .is_some_and(|d| d.resize_focused(axis, grow));
                        if !dock_resized && !state.panes.resize_focused(axis, grow) {
                            state.status_message = Some(
                                "no split on that side of this pane (Ctrl-b v / s splits)".into(),
                            );
                        }
                    }
                    Action::EqualizePanes => {
                        state.panes.equalize();
                        if let Some(dock) = chat_docks.get_mut(&state.active_workspace) {
                            dock.equalize();
                        }
                    }
                    Action::OpenHelpOverlay => {
                        state.overlay_selected = 0;
                        state.overlay = if state.overlay == OverlayMode::Help {
                            OverlayMode::None
                        } else {
                            OverlayMode::Help
                        };
                    }
                    Action::ToggleSummary => {
                        state.summary.toggle();
                        if state.summary.open {
                            state.summary.cwd =
                                active_workspace_cwd(&state).map(|p| p.display().to_string());
                        }
                    }
                    Action::SplitVertical => {
                        let (ws, tab) = state
                            .active_session()
                            .map(|s| (s.workspace, s.tab))
                            .unwrap_or((state.active_workspace, state.active_tab));
                        match create_shell_session(&mut daemon, &active_cfg, ws, tab) {
                            Ok((new_id, _, _, _)) => {
                                if let Ok(fresh) =
                                    load_sessions(&mut daemon, &runtime_dir, &state.sessions)
                                {
                                    state.sessions = fresh;
                                    state.panes.split_focused(SplitAxis::Vertical, new_id);
                                    sync_selected_to_focused(&mut state);
                                    router.focus = FocusMode::Pty;
                                    state.status_message =
                                        Some(format!("split vertical -> {new_id}"));
                                }
                            }
                            Err(e) => state.status_message = Some(e),
                        }
                    }
                    Action::SplitHorizontal => {
                        let (ws, tab) = state
                            .active_session()
                            .map(|s| (s.workspace, s.tab))
                            .unwrap_or((state.active_workspace, state.active_tab));
                        match create_shell_session(&mut daemon, &active_cfg, ws, tab) {
                            Ok((new_id, _, _, _)) => {
                                if let Ok(fresh) =
                                    load_sessions(&mut daemon, &runtime_dir, &state.sessions)
                                {
                                    state.sessions = fresh;
                                    state.panes.split_focused(SplitAxis::Horizontal, new_id);
                                    sync_selected_to_focused(&mut state);
                                    router.focus = FocusMode::Pty;
                                    state.status_message =
                                        Some(format!("split horizontal -> {new_id}"));
                                }
                            }
                            Err(e) => state.status_message = Some(e),
                        }
                    }
                    Action::NextPane => {
                        let dock_cycled = chat_docks
                            .get_mut(&state.active_workspace)
                            .filter(|d| {
                                d.has_multiple_panes()
                                    && (d.focused() || state.panes.pane_count() <= 1)
                            })
                            .is_some_and(|d| d.next_pane());
                        if dock_cycled {
                            router.focus = FocusMode::Pty;
                            state.status_message = None;
                        } else if let Some(next_id) = state.panes.focus_next_pane() {
                            sync_selected_to_focused(&mut state);
                            router.focus = FocusMode::Pty;
                            state.status_message = Some(format!("focused {next_id}"));
                        }
                    }
                    Action::ToggleZoom => {
                        let zoomed = if let Some(dock) =
                            chat_docks.get_mut(&state.active_workspace).filter(|d| {
                                d.has_multiple_panes()
                                    && (d.focused() || state.panes.pane_count() <= 1)
                            }) {
                            dock.toggle_zoom()
                        } else {
                            state.panes.toggle_zoom()
                        };
                        state.status_message = Some(if zoomed {
                            "zoomed pane".to_string()
                        } else {
                            "unzoomed pane".to_string()
                        });
                    }
                    Action::ReloadConfig => {
                        if let Some(ref root_path) = cfg_root {
                            let res = match current_cfg.as_mut() {
                                Some(cur) => cur.reload(root_path, project_cfg.as_deref(), euid),
                                None => {
                                    match Current::load(root_path, project_cfg.as_deref(), euid) {
                                        Ok(cur) => {
                                            current_cfg = Some(cur);
                                            Ok(())
                                        }
                                        Err(e) => Err(e),
                                    }
                                }
                            };
                            match res {
                                Ok(()) => {
                                    if let Some(ref cur) = current_cfg {
                                        let c = &cur.get().config;
                                        state.tui = c.tui.clone();
                                        state.theme = c.theme.clone();
                                        state.keymap = c.keymap.clone();
                                        state.sidebar_open = c.tui.sidebar_open;
                                        guard.set_mouse_enabled(c.tui.mouse);
                                        router.set_keymap(c.keymap.clone());
                                        refresh_roles_and_skills_rows(
                                            &mut state,
                                            c,
                                            Some(root_path),
                                        );
                                        state.status_message = Some("reloaded config".to_string());
                                    }
                                }
                                Err(e) => {
                                    state.status_message =
                                        Some(format!("reload failed (kept previous): {e}"));
                                }
                            }
                        } else {
                            state.status_message =
                                Some("no config root (HOME/XDG_CONFIG_HOME unset)".to_string());
                        }
                    }
                    Action::StopSession | Action::StopPane(_) => {
                        let session = match resolved_action {
                            Action::StopPane(id) => Some(id),
                            _ => state.active_session().map(|s| s.id),
                        };
                        if let Some(id) = session {
                            close_single_session(
                                &mut daemon,
                                &runtime_dir,
                                &mut state,
                                &mut tab_layouts,
                                &mut holders,
                                &mut last_pane_sizes,
                                &mut dirty_panes,
                                id,
                            );
                        }
                    }
                    Action::QuitDetach => {
                        if let Some(path) = state_path.as_deref() {
                            let snap = snapshot_tui_state(&state, &tab_layouts, &chat_docks);
                            let _ = crate::persistence::save_state_atomic(path, &snap);
                        }
                        for id in holders.keys().copied().collect::<Vec<_>>() {
                            let _ = daemon.call(RequestBody::Detach { session: id });
                        }
                        holders.clear();
                        break;
                    }
                }
            }
        }
    }

    if let Some(path) = state_path.as_deref() {
        let snap = snapshot_tui_state(&state, &tab_layouts, &chat_docks);
        let _ = crate::persistence::save_state_atomic(path, &snap);
    }
    drop(guard);
    Ok(())
}

fn snapshot_tui_state(
    state: &ViewState,
    tab_layouts: &BTreeMap<TabId, PaneLayout>,
    chat_docks: &BTreeMap<Option<WorkspaceId>, crate::chat::ChatDock>,
) -> crate::persistence::TuiPersistedState {
    let mut tabs = tab_layouts.clone();
    if let Some(active_tab) = state.active_tab
        && state.panes.pane_count() > 0
    {
        tabs.insert(active_tab, state.panes.clone());
    }
    let chats = chat_docks
        .values()
        .flat_map(crate::chat::ChatDock::export_persisted)
        .collect();
    crate::persistence::TuiPersistedState {
        version: crate::persistence::SCHEMA_VERSION,
        active_workspace: state.active_workspace,
        active_tab: state.active_tab,
        sidebar_open: state.sidebar_open,
        collapsed_workspaces: state.collapsed_workspaces.clone(),
        collapsed_tabs: state.collapsed_tabs.clone(),
        read_only_panes: state.read_only_panes.clone(),
        tab_layouts: tabs,
        active_panes: (state.panes.pane_count() > 0).then(|| state.panes.clone()),
        chats,
    }
}

#[allow(clippy::too_many_arguments)]
fn close_single_session(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
    holders: &mut BTreeMap<SessionId, ActiveHolder>,
    last_pane_sizes: &mut BTreeMap<SessionId, (u16, u16)>,
    dirty_panes: &mut BTreeSet<SessionId>,
    id: SessionId,
) {
    if let Err(message) = stop_confirmed(daemon, id) {
        state.status_message = Some(message);
        return;
    }
    holders.remove(&id);
    state.screens.remove(&id);
    last_pane_sizes.remove(&id);
    dirty_panes.remove(&id);
    state.panes.remove_session(id);
    for layout in tab_layouts.values_mut() {
        layout.remove_session(id);
    }
    thread::sleep(Duration::from_millis(60));
    reconcile_after_close(daemon, runtime_dir, state, tab_layouts);
    state.status_message = Some(format!("closed {id}"));
}

fn stop_confirmed(daemon: &mut DaemonConn, id: SessionId) -> Result<(), String> {
    match daemon.call(RequestBody::Stop { session: id }) {
        Ok(ResponseBody::Stopping { info }) if info.id == id => Ok(()),
        Ok(ResponseBody::Error { message, .. }) if message.contains("cleanup incomplete") => {
            Err(format!("cleanup incomplete for {id} · retry stop"))
        }
        Ok(ResponseBody::Error { message, .. }) | Err(message) => {
            Err(format!("stop unconfirmed for {id}: {message}"))
        }
        _ => Err(format!("stop unconfirmed for {id}")),
    }
}

fn rename_input(
    router: &mut InputRouter,
    event: &Event,
    layout: &LayoutMetrics,
    mouse_enabled: bool,
) -> Option<Action> {
    let key = match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => *key,
        Event::Paste(text) => {
            router
                .command_input
                .extend(text.chars().filter(|c| !c.is_control()));
            return Some(Action::None);
        }
        Event::Mouse(m) if mouse_enabled && m.kind == MouseEventKind::Down(MouseButton::Left) => {
            match layout.hit_test(m.column, m.row)? {
                HitAction::SaveRename => KeyCode::Enter.into(),
                HitAction::CancelRename => KeyCode::Esc.into(),
                HitAction::ClearRename => {
                    event::KeyEvent::new(KeyCode::Char('u'), event::KeyModifiers::CONTROL)
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(router.handle_key(key))
}

fn close_decision(event: &Event, layout: &LayoutMetrics, mouse_enabled: bool) -> Option<bool> {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
            KeyCode::Char('y' | 'Y')
                if key
                    .modifiers
                    .difference(event::KeyModifiers::SHIFT)
                    .is_empty() =>
            {
                Some(true)
            }
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('n' | 'N') => Some(false),
            _ => None,
        },
        Event::Mouse(m) if mouse_enabled && m.kind == MouseEventKind::Down(MouseButton::Left) => {
            match layout.hit_test(m.column, m.row) {
                Some(HitAction::ConfirmClose) => Some(true),
                Some(HitAction::CancelClose) => Some(false),
                _ => None,
            }
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn close_group(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
    holders: &mut BTreeMap<SessionId, ActiveHolder>,
    last_pane_sizes: &mut BTreeMap<SessionId, (u16, u16)>,
    dirty_panes: &mut BTreeSet<SessionId>,
    prompt: ClosePrompt,
) {
    if !daemon.close_empty {
        state.status_message = Some("Update the daemon before closing workspaces or tabs".into());
        return;
    }
    let target = prompt.target;
    daemon.pending_directory = None;
    let Ok(fresh) = load_sessions(daemon, runtime_dir, &state.sessions) else {
        state.status_message = Some("Could not verify sessions, close cancelled".into());
        return;
    };
    state.sessions = fresh;
    let Some(directory) = daemon.pending_directory.take() else {
        state.status_message = Some("Could not verify tabs, close cancelled".into());
        return;
    };
    state.directory = directory;
    if !state.directory.contains_key(&target)
        || prompt != ClosePrompt::capture(state, target.workspace, target.tab)
    {
        state.status_message = Some("Target changed, review before closing".into());
        return;
    }
    for &id in &prompt.sessions {
        if let Err(message) = stop_confirmed(daemon, id) {
            reconcile_after_close(daemon, runtime_dir, state, tab_layouts);
            state.status_message = Some(message);
            return;
        }
        holders.remove(&id);
        state.screens.remove(&id);
        last_pane_sizes.remove(&id);
        dirty_panes.remove(&id);
        state.panes.remove_session(id);
        for layout in tab_layouts.values_mut() {
            layout.remove_session(id);
        }
    }
    let tabs = prompt.tabs.iter().map(ToString::to_string).collect();
    let message = match daemon.call(RequestBody::CloseEmpty { target, tabs }) {
        Ok(ResponseBody::Closed { target: closed }) if closed == target => {
            for tab in &prompt.tabs {
                tab_layouts.remove(tab);
                state.collapsed_tabs.remove(tab);
            }
            if target.tab.is_none() {
                state.collapsed_workspaces.remove(&target.workspace);
            }
            state.directory.retain(|entry, _| {
                entry.workspace != target.workspace
                    || (target.tab.is_some() && entry.tab != target.tab)
            });
            match target.tab {
                Some(tab) => format!("closed tab {tab}"),
                None => format!("closed workspace {}", target.workspace),
            }
        }
        Ok(ResponseBody::Error { message, .. }) | Err(message) => message,
        _ => "close unconfirmed".into(),
    };
    reconcile_after_close(daemon, runtime_dir, state, tab_layouts);
    state.status_message = Some(message);
}

fn reconcile_after_close(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
) {
    if let Ok(fresh) = load_sessions(daemon, runtime_dir, &state.sessions) {
        state.sessions = fresh;
        if state.panes.pane_count() == 0 {
            let active_ws = state.active_workspace;
            let next_same_ws = active_ws.and_then(|ws| {
                state
                    .sessions
                    .iter()
                    .find(|s| s.workspace == Some(ws))
                    .cloned()
            });
            let next_any = next_same_ws.or_else(|| state.sessions.first().cloned());
            if let Some(target) = next_any {
                if let Some(tab) = target.tab {
                    switch_to_tab(state, tab_layouts, tab, Some(target.id));
                } else {
                    state.panes = PaneLayout::single(target.id);
                }
            } else {
                state.active_tab = None;
                state.active_workspace = None;
            }
        }
        sync_selected_to_focused(state);
    }
}

fn wheel_reads_history(
    state: &ViewState,
    layout: &LayoutMetrics,
    sid: SessionId,
    col: u16,
    row: u16,
) -> bool {
    let inside = layout
        .pane_inner_rect(sid)
        .is_some_and(|r| r.contains(ratatui::layout::Position::new(col, row)));
    let screen = state.screens.get(&sid);
    inside
        && (state.history.as_ref().is_some_and(|v| v.sid == sid)
            || screen.is_some_and(|s| !s.mouse_reporting && !s.alt_screen))
}

fn forward_mouse_to_pane(
    state: &ViewState,
    layout: &LayoutMetrics,
    sid: SessionId,
    kind: MouseEventKind,
    modifiers: crossterm::event::KeyModifiers,
    col: u16,
    row: u16,
) -> Option<Vec<u8>> {
    let screen = state.screens.get(&sid)?;
    if !screen.mouse_reporting {
        return None;
    }
    let inner = layout.pane_inner_rect(sid)?;
    if col < inner.x
        || col >= inner.x.saturating_add(inner.width)
        || row < inner.y
        || row >= inner.y.saturating_add(inner.height)
    {
        return None;
    }
    let local_col = col - inner.x;
    let local_row = row - inner.y;
    encode_pty_mouse(kind, modifiers, local_col, local_row, screen.mouse_sgr)
}

fn configured_machines(cfg: &Config) -> Vec<MachineOverlayRow> {
    let mut rows = vec![MachineOverlayRow {
        name: "local".to_string(),
        address: "127.0.0.1".to_string(),
        port: 0,
        role: "hub".to_string(),
        user: None,
        wireguard_iface: None,
        remote_poimen_bin: "poimen".to_string(),
        presence: MachinePresence::Online,
        is_local: true,
    }];
    for m in cfg.machines.values() {
        rows.push(MachineOverlayRow {
            name: m.name.clone(),
            address: m.address.clone(),
            port: m.port,
            role: m.role.as_str().to_string(),
            user: m.user.clone(),
            wireguard_iface: m.wireguard_iface.clone(),
            remote_poimen_bin: m
                .remote_poimen_bin
                .clone()
                .unwrap_or_else(|| "poimen".to_string()),
            presence: MachinePresence::Unknown,
            is_local: false,
        });
    }
    rows
}

fn probe_hosts(cfg: &Config) -> Receiver<(usize, MachinePresence)> {
    // A long list of slow VPN hosts must not delay opening Network or navigating the modal.
    let machines = cfg.machines.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for (i, machine) in machines.values().enumerate() {
            if tx
                .send((i + 1, probe_machine_presence(machine, 120)))
                .is_err()
            {
                break;
            }
        }
    });
    rx
}

fn machine_ssh_args(m: &MachineOverlayRow) -> Vec<String> {
    let mut args = vec!["-t".to_string()];
    if m.port != 22 {
        args.extend(["-p".into(), m.port.to_string()]);
    }
    if let Some(user) = &m.user {
        args.extend(["-l".into(), user.clone()]);
    }
    args.extend([
        "--".into(),
        m.address.clone(),
        m.remote_poimen_bin.clone(),
        "tui".into(),
    ]);
    args
}

fn attach_machine_in_tui(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
    router: &mut InputRouter,
    m: &MachineOverlayRow,
) {
    if m.is_local {
        state.status_message = Some("already connected to local engine".into());
        return;
    }
    let Some(ws) = state
        .active_workspace
        .or_else(|| state.active_session().and_then(|s| s.workspace))
    else {
        state.status_message = Some("no active workspace".into());
        return;
    };
    let tab = match daemon.call(RequestBody::CreateTab { workspace: ws }) {
        Ok(ResponseBody::TabCreated { tab }) => tab,
        Ok(ResponseBody::Error { code, message }) => {
            state.status_message = Some(format!("create tab failed ({code:?}): {message}"));
            return;
        }
        Ok(other) => {
            state.status_message = Some(format!("unexpected tab reply: {other:?}"));
            return;
        }
        Err(e) => {
            state.status_message = Some(e);
            return;
        }
    };
    let ssh_args = machine_ssh_args(m);
    match create_command_session(daemon, "ssh".to_string(), ssh_args, Some(ws), Some(tab)) {
        Ok((sid, _, _, _)) => {
            if let Ok(fresh) = load_sessions(daemon, runtime_dir, &state.sessions) {
                state.sessions = fresh;
                switch_to_tab(state, tab_layouts, tab, Some(sid));
                router.focus = FocusMode::Pty;
                state.status_message = Some(format!(
                    "connecting to {} ({}) over WireGuard",
                    m.name, m.address
                ));
            }
        }
        Err(e) => state.status_message = Some(format!("remote attach failed: {e}")),
    }
}

fn refresh_all_sessions_memory(
    runtime_dir: &Path,
    state: &mut ViewState,
    holders: &mut BTreeMap<SessionId, ActiveHolder>,
) {
    for s in &mut state.sessions {
        if let Some(h) = holders.get_mut(&s.id) {
            s.memory_bytes = h.refresh_memory_bytes();
        } else if let Ok(st) = query_status(&session_dir(runtime_dir, s.id), s.id) {
            s.memory_bytes = st.cgroup_memory_bytes.or(st.rss_bytes);
        }
    }
}

fn edit_group_label(
    router: &mut InputRouter,
    state: &ViewState,
    workspace: WorkspaceId,
    tab: Option<TabId>,
) {
    let target = poimen_protocol::TopologyEntry { workspace, tab };
    let id = tab.map_or_else(|| workspace.to_string(), |t| t.to_string());
    let name = state.directory.get(&target).cloned().flatten().or_else(|| {
        state.sessions.iter().find_map(|s| match tab {
            Some(t) if s.tab == Some(t) => s.names.tab.clone(),
            None if s.workspace == Some(workspace) => s.names.workspace.clone(),
            _ => None,
        })
    });
    router.edit_label(id, name);
}

/// `:rename`: label the focused workspace, tab or terminal through the daemon, then reload the names.
fn rename_in_tui(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    state: &mut ViewState,
    level: RenameLevel,
    name: Option<String>,
) {
    let target = state.active_session().and_then(|s| match level {
        RenameLevel::Workspace => s.workspace.map(|w| w.to_string()),
        RenameLevel::Tab => s.tab.map(|t| t.to_string()),
        RenameLevel::Pane => s.pane_id.clone(),
    });
    let Some(target) = target else {
        state.status_message = Some("nothing with an id is focused".to_string());
        return;
    };
    state.status_message =
        Some(set_label(daemon, runtime_dir, state, &target, name).unwrap_or_else(|e| e));
}

fn set_label(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    state: &mut ViewState,
    target: &str,
    name: Option<String>,
) -> Result<String, String> {
    match daemon.call(RequestBody::SetLabel {
        target: target.to_string(),
        label: name,
    })? {
        ResponseBody::LabelSet { label, .. } => {
            if let Ok(fresh) = load_sessions(daemon, runtime_dir, &state.sessions) {
                state.sessions = fresh;
            } else {
                return Ok(format!("Saved {target}, could not refresh the view"));
            }
            Ok(match label {
                Some(l) => format!("{target} is now {l:?}"),
                None => format!("{target} name cleared"),
            })
        }
        ResponseBody::Error { message, .. } => Err(message),
        other => Err(format!("unexpected rename reply: {other:?}")),
    }
}

fn resolved_flow_to_pattern_spec(
    resolved: &poimen_config::patterns::ResolvedPattern,
) -> poimen_config::PatternSpec {
    let summary = resolved
        .flow
        .summary
        .as_deref()
        .or(resolved.flow.description.as_deref())
        .unwrap_or("Typed multi-agent flow");
    let description = format!(
        "[{} · v{} {}] {}",
        resolved.tier.as_str(),
        resolved.flow.version,
        resolved.flow.effective_kind().as_str(),
        summary
    );
    let steps = resolved
        .flow
        .nodes
        .iter()
        .map(|n| poimen_config::PatternStep {
            role: n.role.clone(),
            task_hint: Some(if n.effective_replicas() > 1 {
                format!("{} (x{})", n.id, n.effective_replicas())
            } else {
                n.id.clone()
            }),
        })
        .collect();
    poimen_config::PatternSpec {
        name: format!("@{}", resolved.name),
        description,
        steps,
        builtin: resolved.tier == poimen_config::patterns::PatternTier::Builtin,
    }
}

/// Shared pattern listing for the TUI using the single `project > user > built-in` resolver.
fn load_tui_pattern_rows(
    cfg_root: Option<&Path>,
    active_cfg: &Config,
) -> Vec<poimen_config::PatternSpec> {
    let mut rows: Vec<poimen_config::PatternSpec> = Vec::new();
    let cwd = std::env::current_dir().ok();
    if let (Some(root), Some(cwd)) = (cfg_root, cwd.as_deref())
        && let Ok(resolved) = poimen_config::patterns::resolve_all_patterns(root, cwd)
    {
        for item in &resolved {
            rows.push(resolved_flow_to_pattern_spec(item));
        }
    }
    for p in active_cfg.patterns.values() {
        rows.push(p.clone());
    }
    rows
}

#[allow(clippy::too_many_arguments)]
fn run_pattern_in_tui(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
    router: &mut InputRouter,
    cfg: &Config,
    cfg_root: Option<&Path>,
    pattern_name: &str,
    task: Option<&str>,
) {
    let resolved_owned = cfg_root
        .and_then(|root| {
            let cwd = std::env::current_dir().ok()?;
            poimen_config::patterns::resolve_pattern(root, &cwd, pattern_name).ok()
        })
        .map(|r| resolved_flow_to_pattern_spec(&r));
    let Some(pattern) = resolved_owned
        .as_ref()
        .or_else(|| cfg.patterns.get(pattern_name))
    else {
        state.status_message = Some(format!(
            "unknown pattern {pattern_name:?} (press P for patterns)"
        ));
        return;
    };
    let mut spawned = Vec::new();
    let mut roster: Vec<(String, String, WorkspaceId, PaneId, Option<PathBuf>)> = Vec::new();
    for step in &pattern.steps {
        let step_task = match (task, step.task_hint.as_deref()) {
            (Some(t), Some(h)) => Some(format!("{t} ({h})")),
            (Some(t), None) => Some(t.to_string()),
            (None, Some(h)) => Some(h.to_string()),
            (None, None) => None,
        };
        if let Some(info) = spawn_role_in_tui(
            daemon,
            runtime_dir,
            state,
            tab_layouts,
            router,
            cfg,
            cfg_root,
            &step.role,
            BTreeMap::new(),
            step_task.as_deref(),
        ) {
            roster.push(info);
            spawned.push(step.role.clone());
        } else {
            // Keep earlier agents, but do not launch dependants or announce a complete team.
            let reason = state
                .status_message
                .take()
                .unwrap_or_else(|| "launch failed".into());
            state.status_message = Some(format!(
                "stopped at {} ({} started): {reason}",
                step.role,
                spawned.len()
            ));
            return;
        }
    }
    if let Some((_, _, ws, from_pane, _)) = roster.first() {
        let ws = *ws;
        let from_pane = *from_pane;
        let summary: Vec<String> = roster
            .iter()
            .map(|(name, role, _, pane, wt)| match wt {
                Some(p) => format!("@{name} [{role}] pane={pane} worktree={}", p.display()),
                None => format!("@{name} [{role}] pane={pane}"),
            })
            .collect();
        let payload = match task.filter(|t| !t.trim().is_empty()) {
            Some(t) => format!(
                "Pattern `{}` launched for task: {t}. Roster: {}. Use `poimen agent whoami` and `poimen agent send --to <agent>` to coordinate.",
                pattern.name,
                summary.join(" | ")
            ),
            None => format!(
                "Pattern `{}` launched. Roster: {}. Use `poimen agent whoami` and `poimen agent send --to <agent>` to coordinate.",
                pattern.name,
                summary.join(" | ")
            ),
        };
        let _ = daemon.call(RequestBody::SendMessage {
            workspace: ws,
            from: from_pane,
            to: None,
            kind: MessageKindInfo::Brief,
            payload,
        });
    }
    state.status_message = Some(format!(
        "launched pattern {:?}: {}",
        pattern.name,
        spawned.join(" -> ")
    ));
}

/// `git_open` needs a workspace that exists, even when none is focused yet.
fn git_workspace(state: &ViewState) -> String {
    state
        .active_workspace
        .or_else(|| state.sessions.iter().find_map(|s| s.workspace))
        .map(|w| w.to_string())
        .unwrap_or_default()
}

fn refresh_changes_modal(
    runtime_dir: &Path,
    state: &mut ViewState,
    loader: &mut ChangesLoader,
    reset_selection: bool,
) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    refresh_changes_in(
        runtime_dir,
        state,
        loader,
        reset_selection,
        &cwd,
        None,
        None,
    );
}

/// The Changes view of the repository around `worktree`, on its first file.
/// When `base_rev` is `Some`, compares `worktree` against that base revision (read-only).
fn show_worktree_changes(
    runtime_dir: &Path,
    state: &mut ViewState,
    loader: &mut ChangesLoader,
    worktree: &Path,
    base_rev: Option<String>,
) {
    state.change_groups.clear();
    state.selected_diff_lines.clear();
    state.overlay_selected = 0;
    refresh_changes_in(
        runtime_dir,
        state,
        loader,
        true,
        worktree,
        base_rev,
        Some(worktree.to_path_buf()),
    );
    state.overlay = OverlayMode::Changes;
}

fn refresh_changes_in(
    runtime_dir: &Path,
    state: &mut ViewState,
    loader: &mut ChangesLoader,
    reset_selection: bool,
    cwd: &Path,
    base_rev: Option<String>,
    worktree_focus: Option<PathBuf>,
) {
    loader.request_list(
        ChangesRequest {
            socket: socket_path(runtime_dir),
            workspace: git_workspace(state),
            cwd: cwd.to_path_buf(),
            base_rev,
            worktree_focus,
            reset_selection,
        },
        &mut state.changes,
    );
}

fn change_selected_file(
    runtime_dir: &Path,
    state: &mut ViewState,
    loader: &mut ChangesLoader,
    stage: bool,
) {
    let items = flatten_change_items(&state.change_groups);
    let Some(item) = items.get(state.overlay_selected).copied().cloned() else {
        return;
    };
    let label = item.display_path();
    state.status_message = Some(if stage {
        format!("staging {label}...")
    } else {
        format!("unstaging {label}...")
    });
    loader.request_change(
        socket_path(runtime_dir),
        git_workspace(state),
        state.change_groups.clone(),
        item,
        stage,
    );
}

fn scroll_changes_diff(state: &mut ViewState, delta: isize) {
    let max = state.selected_diff_lines.len().saturating_sub(1);
    if delta >= 0 {
        state.changes.diff_scroll = state
            .changes
            .diff_scroll
            .saturating_add(delta as usize)
            .min(max);
    } else {
        state.changes.diff_scroll = state
            .changes
            .diff_scroll
            .saturating_sub(delta.unsigned_abs());
    }
}

/// Hooks can take minutes, so the commit runs beside the UI loop.
fn start_commit(
    runtime_dir: &Path,
    state: &mut ViewState,
    message: String,
) -> Option<Receiver<Result<String, String>>> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let shown = flatten_change_items(&state.change_groups)
        .get(state.overlay_selected)
        .map(|i| i.worktree);
    let existing_group = if state.changes.base_rev.is_some() {
        None
    } else {
        state
            .change_groups
            .iter()
            .find(|g| shown.is_none_or(|id| g.worktree == id))
            .cloned()
    };
    let (socket, workspace) = (socket_path(runtime_dir), git_workspace(state));
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let group = match existing_group {
            Some(group) => Ok(group),
            None => collect_worktree_changes(&socket, &workspace, &cwd).and_then(|groups| {
                groups
                    .into_iter()
                    .filter(|g| cwd.starts_with(&g.worktree_path))
                    .max_by_key(|g| g.worktree_path.as_os_str().len())
                    .ok_or_else(|| "no git worktree found".to_string())
            }),
        };
        let result = group.and_then(|g| commit_worktree(&socket, &workspace, &g, &message));
        let _ = tx.send(result);
    });
    state.status_message = Some("committing...".into());
    Some(rx)
}

fn move_overlay(
    runtime_dir: &Path,
    state: &mut ViewState,
    loader: &mut ChangesLoader,
    down: bool,
    wrap: bool,
) {
    let len = state.overlay_len();
    if len == 0 {
        return;
    }
    let old = state.overlay_selected.min(len - 1);
    state.overlay_selected = match (down, wrap) {
        (true, true) => (old + 1) % len,
        (false, true) if old == 0 => len - 1,
        (true, false) => (old + 1).min(len - 1),
        (false, _) => old.saturating_sub(1),
    };
    if old != state.overlay_selected && state.overlay == OverlayMode::Machines {
        state.pending_confirm = None;
        state.network.note.clear();
    }
    if old != state.overlay_selected && state.overlay == OverlayMode::Changes {
        refresh_selected_diff(runtime_dir, state, loader);
    }
}

fn refresh_selected_diff(runtime_dir: &Path, state: &mut ViewState, loader: &mut ChangesLoader) {
    let items = flatten_change_items(&state.change_groups);
    if let Some(item) = items.get(state.overlay_selected).copied().cloned() {
        loader.request_diff(
            socket_path(runtime_dir),
            git_workspace(state),
            &state.change_groups,
            &item,
            &mut state.changes,
            &mut state.selected_diff_lines,
        );
    } else {
        state.selected_diff_lines.clear();
        state.changes.diff_loading = false;
        state.changes.diff_scroll = 0;
    }
}

fn refresh_roles_and_skills_rows(state: &mut ViewState, cfg: &Config, cfg_root: Option<&Path>) {
    state.role_rows = cfg
        .roles
        .values()
        .map(|r| RoleOverlayRow {
            name: r.name.clone(),
            vendor: r.vendor.clone(),
            worktree: r.worktree,
            resource_role: r.resource_role.as_str().to_string(),
            permission_ceiling: r.permission_ceiling.as_str().to_string(),
            read_only_default: r.read_only_default,
            skills: r.skills.clone(),
            builtin: r.builtin,
        })
        .collect();

    let u_dir = cfg_root.map(user_skills_dir);
    let p_dir = std::env::current_dir().ok().map(|d| project_skills_dir(&d));
    let catalog = match load_skill_catalog(u_dir.as_deref(), p_dir.as_deref(), &cfg.skills) {
        Ok(catalog) => catalog,
        Err(e) => {
            state.skill_rows.clear();
            state.status_message = Some(format!("skills: {e}"));
            return;
        }
    };
    {
        state.skill_rows = catalog
            .values()
            .map(|s| SkillOverlayRow {
                name: s.name.clone(),
                description: s.description.clone(),
                tier: s.tier.as_str().to_string(),
                is_global: s.is_global,
                is_disabled: s.is_disabled,
            })
            .collect();
    }
}

fn reload_config_quiet(
    state: &mut ViewState,
    current_cfg: &mut Option<Current>,
    router: &mut InputRouter,
    guard: &mut TerminalGuard,
    root_path: &Path,
    project_cfg: Option<&Path>,
    euid: u32,
) {
    let res = match current_cfg.as_mut() {
        Some(cur) => cur.reload(root_path, project_cfg, euid),
        None => match Current::load(root_path, project_cfg, euid) {
            Ok(cur) => {
                *current_cfg = Some(cur);
                Ok(())
            }
            Err(e) => Err(e),
        },
    };
    if res.is_ok()
        && let Some(ref cur) = *current_cfg
    {
        let c = &cur.get().config;
        state.tui = c.tui.clone();
        state.theme = c.theme.clone();
        state.keymap = c.keymap.clone();
        guard.set_mouse_enabled(c.tui.mouse);
        router.set_keymap(c.keymap.clone());
        refresh_roles_and_skills_rows(state, c, Some(root_path));
    }
}

fn toggle_skill_global_in_tui(
    state: &mut ViewState,
    current_cfg: &mut Option<Current>,
    cfg_root: Option<&Path>,
    project_cfg: Option<&Path>,
    euid: u32,
    skill: &str,
    enable: bool,
) {
    let Some(root_path) = cfg_root else {
        state.status_message = Some("no config root (HOME/XDG_CONFIG_HOME unset)".into());
        return;
    };
    if enable
        && state
            .skill_rows
            .iter()
            .any(|row| row.name == skill && row.tier == "project")
    {
        state.status_message =
            Some("Install a reviewed user copy before enabling this skill globally".into());
        return;
    }
    match mutate_skills_list_in_toml(&user_file(root_path), "global", skill, enable) {
        Ok(_) => {
            if let Some(cur) = current_cfg.as_mut() {
                let _ = cur.reload(root_path, project_cfg, euid);
            } else if let Ok(cur) = Current::load(root_path, project_cfg, euid) {
                *current_cfg = Some(cur);
            }
            let c = current_cfg
                .as_ref()
                .map(|cur| cur.get().config.clone())
                .unwrap_or_default();
            refresh_roles_and_skills_rows(state, &c, Some(root_path));
            state.status_message = Some(if enable {
                format!("skill {skill:?} enabled globally")
            } else {
                format!("skill {skill:?} removed from global")
            });
        }
        Err(e) => state.status_message = Some(format!("failed to toggle skill: {e}")),
    }
}

fn refresh_ops_studio(ops: &mut crate::ops_studio::OpsStudio, daemon: &mut DaemonConn) {
    let ws = ops.workspace;
    match ops.tab {
        crate::ops_studio::OpsTab::Tasks => {
            if let Ok(ResponseBody::Backlog { data }) = daemon.call(RequestBody::Backlog {
                workspace: ws,
                action: Box::new(poimen_protocol::coordination::TaskAction::List {
                    state: None,
                    include_archived: ops.show_archived,
                }),
            }) {
                let rows = data["tasks"].as_array().cloned().unwrap_or_default();
                let idx = ops.selected_task.min(rows.len().saturating_sub(1));
                let detail = rows
                    .get(idx)
                    .and_then(|r| {
                        let id = r["id"].to_string();
                        match daemon.call(RequestBody::Backlog {
                            workspace: ws,
                            action: Box::new(poimen_protocol::coordination::TaskAction::Show {
                                id,
                            }),
                        }) {
                            Ok(ResponseBody::Backlog { data }) => Some(data),
                            _ => None,
                        }
                    })
                    .unwrap_or(serde_json::Value::Null);
                ops.set_tasks(rows, detail);
            }
        }
        crate::ops_studio::OpsTab::Runs => {
            if let Ok(ResponseBody::EventRun { data }) = daemon.call(RequestBody::EventRun {
                action: poimen_protocol::coordination::EventRunAction::List {
                    workspace: Some(ws),
                },
            }) {
                let rows = data["runs"].as_array().cloned().unwrap_or_default();
                let idx = ops.selected_run.min(rows.len().saturating_sub(1));
                let detail = rows
                    .get(idx)
                    .and_then(|r| r["run_uid"].as_str())
                    .and_then(|uid| {
                        match daemon.call(RequestBody::EventRun {
                            action: poimen_protocol::coordination::EventRunAction::Status {
                                workspace: ws,
                                run_uid: uid.to_owned(),
                            },
                        }) {
                            Ok(ResponseBody::EventRun { data }) => Some(data),
                            _ => None,
                        }
                    })
                    .unwrap_or(serde_json::Value::Null);
                ops.set_runs(rows, detail);
            }
        }
        crate::ops_studio::OpsTab::Events => {
            if let Ok(ResponseBody::Topic { data }) = daemon.call(RequestBody::Topic {
                action: poimen_protocol::coordination::TopicAction::List {
                    workspace: Some(ws),
                    run_uid: ops.events_run_filter.clone(),
                },
            }) {
                let rows = data["topics"].as_array().cloned().unwrap_or_default();
                ops.topics = rows.clone();
                let (messages, groups) = ops
                    .current_topic()
                    .and_then(|t| {
                        let topic = t["topic"].as_str()?.to_owned();
                        let run_uid = t["run_uid"].as_str().map(str::to_owned);
                        let msg_action = match ops.replay_from_offset {
                            Some(from_offset) => {
                                poimen_protocol::coordination::TopicAction::Replay {
                                    workspace: ws,
                                    topic: topic.clone(),
                                    run_uid: run_uid.clone(),
                                    partition: None,
                                    from_offset,
                                    limit: Some(25),
                                }
                            }
                            None => poimen_protocol::coordination::TopicAction::Tail {
                                workspace: ws,
                                topic: topic.clone(),
                                run_uid: run_uid.clone(),
                                partition: None,
                                limit: Some(25),
                            },
                        };
                        let msgs = match daemon.call(RequestBody::Topic { action: msg_action }) {
                            Ok(ResponseBody::Topic { data }) => {
                                data["messages"].as_array().cloned().unwrap_or_default()
                            }
                            _ => Vec::new(),
                        };
                        let grps = match daemon.call(RequestBody::Topic {
                            action: poimen_protocol::coordination::TopicAction::Groups {
                                workspace: ws,
                                topic,
                                run_uid,
                            },
                        }) {
                            Ok(ResponseBody::Topic { data }) => {
                                data["groups"].as_array().cloned().unwrap_or_default()
                            }
                            _ => Vec::new(),
                        };
                        Some((msgs, grps))
                    })
                    .unwrap_or_default();
                ops.set_events(rows, messages, groups);
            }
        }
    }
}

enum AccountsUpdate {
    Quota(Result<Vec<poimen_protocol::v2::quota::AccountQuotaReport>, String>),
    History(
        crate::accounts_studio::HistoryPeriodTab,
        Result<poimen_protocol::v2::history::AccountUsageHistoryReport, String>,
    ),
}

fn spawn_accounts_quota_fetch(
    socket: PathBuf,
    account: Option<String>,
    refresh: bool,
    tx: mpsc::Sender<AccountsUpdate>,
) {
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(12);
        let res = poimen_sdk::ControlClient::connect_until(&socket, deadline)
            .and_then(|mut c| c.account_quota_until(None, account, refresh, deadline))
            .map_err(|e| e.to_string());
        let _ = tx.send(AccountsUpdate::Quota(res));
    });
}

fn spawn_accounts_history_fetch(
    socket: PathBuf,
    account: String,
    period: crate::accounts_studio::HistoryPeriodTab,
    range: poimen_protocol::v2::history::HistoryRange,
    granularity: poimen_protocol::v2::history::HistoryGranularity,
    tx: mpsc::Sender<AccountsUpdate>,
) {
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(12);
        let res = poimen_sdk::ControlClient::connect_until(&socket, deadline)
            .and_then(|mut c| {
                c.account_usage_history_until(
                    None,
                    Some(account),
                    range,
                    granularity,
                    0,
                    None,
                    deadline,
                )
            })
            .map_err(|e| e.to_string());
        let _ = tx.send(AccountsUpdate::History(period, res));
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_role_in_tui(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
    router: &mut InputRouter,
    cfg: &Config,
    cfg_root: Option<&Path>,
    role_name: &str,
    choices: BTreeMap<String, bool>,
    task: Option<&str>,
) -> Option<(String, String, WorkspaceId, PaneId, Option<PathBuf>)> {
    let Some(role) = cfg.roles.get(role_name) else {
        state.status_message = Some(format!("unknown role {role_name:?} (press R for roles)"));
        return None;
    };
    let Some(ws) = state
        .active_workspace
        .or_else(|| state.active_session().and_then(|s| s.workspace))
    else {
        state.status_message = Some("no active workspace".into());
        return None;
    };

    let (vendor_name, model, program, prog_args, note) =
        match resolve_vendor_for_role(role, &cfg.roles, &cfg.vendors, None, None, true) {
            Ok(res) => {
                let mut argv = res.vendor.args.clone();
                if let (Some(flag), Some(mdl)) = (&res.vendor.model_flag, &res.model) {
                    argv.push(flag.clone());
                    argv.push(mdl.clone());
                }
                (res.vendor.name, res.model, res.vendor.command, argv, None)
            }
            Err(_) => (
                role.vendor.clone(),
                role.model.clone(),
                default_shell(),
                Vec::new(),
                Some("vendor CLI not on PATH; launched shell with role env & skills".to_string()),
            ),
        };

    // The account the user prefers in this workspace, else the default (#474).
    let account = match cfg_root.map(|root| {
        poimen_config::accounts::resolve(root, &vendor_name, None, Some(&ws.to_string()))
    }) {
        Some(Ok(account)) => account,
        Some(Err(code)) => {
            state.status_message = Some(format!(
                "{code}: choose an account with `poimen spawn {role_name} --account ALIAS`"
            ));
            return None;
        }
        None => None,
    };
    let plan = match poimen_daemon::adapters::Plan::check(cfg, role, &vendor_name, note.is_some()) {
        Ok(plan) => plan.with_skills(choices).with_account(account),
        Err(e) => {
            state.status_message = Some(e);
            return None;
        }
    };
    // Pick a unique agent name `<role>-<N>` in this workspace.
    let existing: Vec<AgentInfo> = match daemon.call(RequestBody::ListAgents {
        workspace: Some(ws),
    }) {
        Ok(ResponseBody::Agents { agents }) => agents,
        _ => Vec::new(),
    };
    let mut n = 1usize;
    let agent_name = loop {
        let cand = format!("{role_name}-{n}");
        if !existing.iter().any(|a| a.name == cand) {
            break cand;
        }
        n += 1;
    };

    let base_cwd = match std::env::current_dir() {
        Ok(path) => path,
        Err(e) => {
            state.status_message = Some(format!("cannot resolve launch directory: {e}"));
            return None;
        }
    };
    let worktree = if role.worktree {
        match poimen_daemon::adapters::maybe_create_git_worktree(&base_cwd, &agent_name) {
            Ok(worktree) => worktree,
            Err(e) => {
                state.status_message = Some(format!("worktree failed: {e}"));
                return None;
            }
        }
    } else {
        None
    };
    let effective_cwd = worktree.as_ref().map_or(base_cwd, |(path, _)| path.clone());
    let worktree_path = worktree.as_ref().map(|(path, _)| path.clone());
    // A failed launch must not leave a worktree behind. Git keeps any worktree with work in it.
    let undo = |state: &mut ViewState, message: String| {
        let kept = worktree.as_ref().and_then(|(path, branch)| {
            poimen_daemon::adapters::discard_unused_worktree(path, branch).err()
        });
        state.status_message = Some(match kept {
            Some(kept) => format!("{message}; {kept}"),
            None => message,
        });
    };

    let prepared = match plan.prepare(
        runtime_dir,
        cfg_root,
        Some(&effective_cwd),
        worktree_path.as_deref(),
        &agent_name,
        model.as_deref(),
        program,
        prog_args,
        task,
    ) {
        Ok(prepared) => prepared,
        Err(e) => {
            undo(state, format!("skill bundle: {e}"));
            return None;
        }
    };
    let tab = match daemon.call(RequestBody::CreateTab { workspace: ws }) {
        Ok(ResponseBody::TabCreated { tab }) => tab,
        Ok(ResponseBody::Error { code, message }) => {
            undo(state, format!("create tab failed ({code:?}): {message}"));
            return None;
        }
        Ok(other) => {
            undo(state, format!("unexpected tab reply: {other:?}"));
            return None;
        }
        Err(e) => {
            undo(state, e);
            return None;
        }
    };

    match create_command_session_with_env(
        daemon,
        prepared.launch.program,
        prepared.launch.args,
        Some(effective_cwd),
        Some(ws),
        Some(tab),
        prepared.env,
        Some(prepared.policy),
    ) {
        Ok((sid, _, _, pane_opt)) => {
            if note.is_none()
                && let Some(prompt_text) = prepared.first_prompt.as_deref()
                && let Ok(mut h) = ActiveHolder::connect(runtime_dir, sid, None)
            {
                thread::sleep(Duration::from_millis(60));
                let payload = poimen_local::bracketed_paste(prompt_text);
                let _ = h.write_input(payload);
            }
            if let Ok(fresh) = load_sessions(daemon, runtime_dir, &state.sessions) {
                state.sessions = fresh;
                if role.read_only_default {
                    state.read_only_panes.insert(sid);
                }
                switch_to_tab(state, tab_layouts, tab, Some(sid));
                router.focus = FocusMode::Pty;
                state.status_message = Some(match note {
                    Some(n) => format!("spawned @{agent_name} [{role_name}] ({n})"),
                    None => format!("spawned @{agent_name} [{role_name}·{vendor_name}] in {tab}"),
                });
            }
            pane_opt.map(|p| (agent_name, role.name.clone(), ws, p, worktree_path))
        }
        Err(e) => {
            undo(state, e);
            None
        }
    }
}

fn open_file_in_editor_tab(
    daemon: &mut DaemonConn,
    runtime_dir: &Path,
    state: &mut ViewState,
    tab_layouts: &mut BTreeMap<TabId, PaneLayout>,
    router: &mut InputRouter,
    file_path: &Path,
    skill_name: &str,
) {
    let editor = std::env::var("EDITOR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            ["nvim", "vim", "vi", "nano"]
                .into_iter()
                .find(|e| is_command_on_path(e))
                .map(str::to_owned)
        });
    let Some(editor_bin) = editor else {
        state.status_message = Some(format!(
            "created skill {skill_name:?} at {}",
            file_path.display()
        ));
        return;
    };
    let ws = state
        .active_workspace
        .or_else(|| state.active_session().and_then(|s| s.workspace));
    let tab_opt = ws.and_then(
        |w| match daemon.call(RequestBody::CreateTab { workspace: w }) {
            Ok(ResponseBody::TabCreated { tab }) => Some(tab),
            _ => None,
        },
    );
    match create_command_session(
        daemon,
        editor_bin.clone(),
        vec![file_path.display().to_string()],
        ws,
        tab_opt,
    ) {
        Ok((sid, _, tab_created, _)) => {
            if let Ok(fresh) = load_sessions(daemon, runtime_dir, &state.sessions) {
                state.sessions = fresh;
                if let Some(tab) = tab_created {
                    switch_to_tab(state, tab_layouts, tab, Some(sid));
                } else {
                    state.panes.focus_session(sid);
                    sync_selected_to_focused(state);
                }
                router.focus = FocusMode::Pty;
                state.status_message = Some(format!(
                    "created skill {skill_name:?} and opened in {editor_bin}"
                ));
            }
        }
        Err(e) => {
            state.status_message = Some(format!(
                "created skill at {} (editor launch failed: {e})",
                file_path.display()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_buttons_and_paste_only_edit_the_pinned_target() {
        let mut router = InputRouter::default();
        router.edit_label("w1:t2".into(), Some("old".into()));
        let mut layout = LayoutMetrics::default();
        for (x, action) in [
            (0, HitAction::ClearRename),
            (1, HitAction::SaveRename),
            (2, HitAction::CancelRename),
        ] {
            layout.regions.push(crate::layout::HitRegion {
                rect: ratatui::layout::Rect::new(x, 0, 1, 1),
                action,
            });
        }
        let click = |column| {
            Event::Mouse(event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row: 0,
                modifiers: event::KeyModifiers::NONE,
            })
        };
        assert_eq!(rename_input(&mut router, &click(0), &layout, false), None);
        assert_eq!(router.command_input, "old");
        rename_input(&mut router, &click(0), &layout, true);
        assert!(router.command_input.is_empty());
        rename_input(
            &mut router,
            &Event::Paste("Revisión\r\n".into()),
            &layout,
            true,
        );
        assert_eq!(rename_input(&mut router, &click(5), &layout, true), None);
        assert_eq!(
            rename_input(&mut router, &click(1), &layout, true),
            Some(Action::ApplyRename {
                target: "w1:t2".into(),
                name: "Revisión".into()
            })
        );
        router.edit_label("w2".into(), None);
        assert_eq!(
            rename_input(&mut router, &click(2), &layout, true),
            Some(Action::CancelCommand)
        );
        assert!(!router.editing_label());
    }

    #[test]
    fn close_requires_an_explicit_confirmation() {
        let layout = LayoutMetrics::default();
        for code in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('n')] {
            assert_eq!(
                close_decision(&Event::Key(code.into()), &layout, true),
                Some(false)
            );
        }
        let mut key = event::KeyEvent::from(KeyCode::Char('y'));
        assert_eq!(close_decision(&Event::Key(key), &layout, true), Some(true));
        key.kind = KeyEventKind::Repeat;
        assert_eq!(close_decision(&Event::Key(key), &layout, true), None);
        assert_eq!(
            close_decision(&Event::Paste("y".into()), &layout, true),
            None
        );
    }

    /// A daemon that answers one `MeshFleet` request with `body`.
    fn fleet_with(body: ResponseBody) -> FleetView {
        let (client, mut server) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            let request: Request = read_frame(&mut server).unwrap();
            assert!(matches!(request.body, RequestBody::MeshFleet));
            poimen_protocol::write_frame(
                &mut server,
                &Response {
                    id: request.id,
                    body,
                },
            )
            .unwrap();
        });
        let mut daemon = DaemonConn {
            stream: client,
            next_id: 1,
            pending_directory: None,
            seen: BTreeMap::new(),
            reported_activity: BTreeMap::new(),
            coordination: false,
            close_empty: false,
        };
        let view = load_fleet(&mut daemon);
        handle.join().unwrap();
        view
    }

    #[test]
    fn the_hosts_modal_always_has_something_to_say_about_the_network() {
        let row = poimen_protocol::FleetRowInfo {
            id: "a".repeat(64),
            state: "online".into(),
            transport: Some("direct".into()),
            rtt_ms: Some(3),
            age_secs: Some(2),
            sessions: Some(1),
            mem_total_mib: Some(8000),
            mem_available_mib: Some(4000),
        };
        let shown = fleet_with(ResponseBody::MeshFleet {
            rows: vec![row.clone()],
        });
        assert_eq!((shown.rows, shown.note), (vec![row], None));
        // A network with nobody else in it says how to grow it.
        let alone = fleet_with(ResponseBody::MeshFleet { rows: vec![] });
        assert!(alone.rows.is_empty() && alone.note.is_some_and(|n| n.contains("poimen mesh")));
        // A daemon with the link off says why, in its own words.
        let off = fleet_with(ResponseBody::Error {
            code: poimen_protocol::ErrorCode::InvalidState,
            message: "the network link is off".into(),
        });
        assert_eq!(off.note.as_deref(), Some("the network link is off"));
        // An answer the TUI does not know is a note too, never a crash.
        let odd = fleet_with(ResponseBody::Sessions { sessions: vec![] });
        assert!(odd.rows.is_empty() && odd.note.is_some());
    }
    #[test]
    fn approving_or_denying_names_the_id_and_code_and_reports_the_daemon_answer() {
        let ask = |approve: bool, reply: ResponseBody| {
            let (client, mut server) = UnixStream::pair().unwrap();
            let handle = thread::spawn(move || {
                let request: Request = read_frame(&mut server).unwrap();
                let who = match request.body {
                    RequestBody::MeshApprove { who } | RequestBody::MeshDeny { who } => who,
                    other => panic!("unexpected {other:?}"),
                };
                poimen_protocol::write_frame(
                    &mut server,
                    &Response {
                        id: request.id,
                        body: reply,
                    },
                )
                .unwrap();
                who
            });
            let mut daemon = DaemonConn {
                stream: client,
                next_id: 1,
                pending_directory: None,
                seen: BTreeMap::new(),
                reported_activity: BTreeMap::new(),
                coordination: false,
                close_empty: false,
            };
            let said = answer_pending(&mut daemon, "machine@123-456", approve);
            (said, handle.join().unwrap())
        };
        let ok = || ResponseBody::MeshPending { rows: vec![] };
        assert_eq!(
            ask(true, ok()),
            ("approved 123-456".into(), "machine@123-456".into())
        );
        assert_eq!(
            ask(false, ok()),
            ("denied 123-456".into(), "machine@123-456".into())
        );
        // A refusal from the daemon is shown as it is, never reported as done.
        let refused = ResponseBody::Error {
            code: poimen_protocol::ErrorCode::InvalidRequest,
            message: "no such request".into(),
        };
        assert_eq!(ask(true, refused).0, "no such request");
    }

    #[test]
    fn ssh_options_end_before_the_private_address() {
        let mut m = MachineOverlayRow {
            name: "dev".into(),
            address: "fd00::1".into(),
            port: 2222,
            role: "spoke".into(),
            user: Some("ops.user".into()),
            wireguard_iface: None,
            remote_poimen_bin: "/opt/bin/poimen".into(),
            presence: poimen_config::MachinePresence::Unknown,
            is_local: false,
        };
        assert_eq!(
            machine_ssh_args(&m),
            [
                "-t",
                "-p",
                "2222",
                "-l",
                "ops.user",
                "--",
                "fd00::1",
                "/opt/bin/poimen",
                "tui"
            ]
        );
        m.port = 22;
        m.user = None;
        assert_eq!(
            machine_ssh_args(&m),
            ["-t", "--", "fd00::1", "/opt/bin/poimen", "tui"]
        );
    }
}
