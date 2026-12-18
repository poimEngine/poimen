//! Runtime backend connecting the interactive TUI to the per-user daemon and active holder.

use crate::focus::{Action, FocusMode, InputRouter};
use crate::layout::{HitAction, LayoutMetrics, SessionSummary, ViewState, render_with_layout};
use crate::mouse::encode_pty_mouse;
use crate::split::{PaneLayout, SplitAxis};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use poimen_config::{Config, Current, config_root};
use poimen_daemon::{current_uid, read_meta, session_dir, socket_path};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody, ScreenSnapshot,
};
use poimen_protocol::{
    FrameError, Request, RequestBody, Response, ResponseBody, StateInfo, read_frame, write_frame,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Stdout};
use std::net::Shutdown;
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
        let mut conn = Self { stream, next_id: 1 };
        match conn.call(RequestBody::Hello { versions: vec![1] })? {
            ResponseBody::HelloOk { version: 1 } => Ok(conn),
            other => Err(format!("daemon handshake failed: {other:?}")),
        }
    }

    fn call(&mut self, body: RequestBody) -> Result<ResponseBody, String> {
        let id = self.next_id;
        self.next_id += 1;
        write_frame(&mut self.stream, &Request { id, body })
            .map_err(|e| format!("daemon write failed: {e:?}"))?;
        let res: Response =
            read_frame(&mut self.stream).map_err(|e| format!("daemon read failed: {e:?}"))?;
        Ok(res.body)
    }
}

fn spawn_daemon_detached(poimen_exe: &Path, runtime_dir: &Path) -> Result<(), String> {
    let args = [
        "--runtime-dir".to_string(),
        runtime_dir.display().to_string(),
        "daemon".to_string(),
    ];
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
    sub_socket: UnixStream,
    signals: Receiver<HolderSignal>,
}

impl ActiveHolder {
    fn connect(runtime_dir: &Path, session: SessionId) -> Result<Self, String> {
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
        holder_hello(&mut sub_read, session)?;
        write_frame(
            &mut sub_read,
            &HolderRequest {
                id: 2,
                body: HolderRequestBody::Subscribe { from: None },
            },
        )
        .map_err(|e| format!("subscribe write failed: {e:?}"))?;
        // Consume initial empty Snapshot for `from: None`.
        let _ = read_frame::<_, HolderResponse>(&mut sub_read);

        let sub_socket = sub_read
            .try_clone()
            .map_err(|e| format!("clone subscribe socket: {e}"))?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            loop {
                match read_frame::<_, HolderResponse>(&mut sub_read) {
                    Ok(HolderResponse {
                        body: HolderResponseBody::Output { .. },
                        ..
                    }) => {
                        if tx.send(HolderSignal::Dirty).is_err() {
                            break;
                        }
                    }
                    Ok(HolderResponse {
                        body: HolderResponseBody::Exited { .. },
                        ..
                    }) => {
                        let _ = tx.send(HolderSignal::Exited);
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        let _ = tx.send(HolderSignal::Exited);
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

    fn fetch_screen(&mut self) -> Result<ScreenSnapshot, String> {
        let id = self.next_req_id;
        self.next_req_id += 1;
        match holder_call(&mut self.ctrl, id, HolderRequestBody::Screen)? {
            HolderResponseBody::Screen { screen } => Ok(screen),
            other => Err(format!("unexpected screen reply: {other:?}")),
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
        let rows = rows.max(1);
        let cols = cols.max(1);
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

fn holder_call(
    stream: &mut UnixStream,
    id: u64,
    body: HolderRequestBody,
) -> Result<HolderResponseBody, String> {
    write_frame(stream, &HolderRequest { id, body })
        .map_err(|e| format!("holder write failed: {e:?}"))?;
    match read_frame::<_, HolderResponse>(stream) {
        Ok(res) => Ok(res.body),
        Err(FrameError::Closed) => Err("holder closed connection".to_string()),
        Err(e) => Err(format!("holder read failed: {e:?}")),
    }
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    mouse_enabled: bool,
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
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(e) => {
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
        })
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
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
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
) -> Result<Vec<SessionSummary>, String> {
    match daemon.call(RequestBody::List)? {
        ResponseBody::Sessions { sessions } => Ok(sessions
            .into_iter()
            .filter(|s| matches!(s.state, StateInfo::Running | StateInfo::Starting))
            .map(|s| {
                let child_pid = read_meta(&session_dir(runtime_dir, s.id))
                    .ok()
                    .map(|m| m.child_pid);
                let (workspace, tab, pane_id) = match s.topology {
                    Some(t) => (Some(t.workspace), Some(t.tab), Some(t.pane.to_string())),
                    None => (None, None, None),
                };
                SessionSummary {
                    id: s.id,
                    state: s.state,
                    attached_clients: s.attached_clients,
                    child_pid,
                    workspace,
                    tab,
                    pane_id,
                    memory_bytes: None,
                }
            })
            .collect()),
        other => Err(format!("unexpected list reply: {other:?}")),
    }
}

fn create_shell_session(
    daemon: &mut DaemonConn,
    cfg: &Config,
    workspace: Option<WorkspaceId>,
    tab: Option<TabId>,
) -> Result<SessionId, String> {
    let (program, args) = if let Some(ref name) = cfg.session.default_shell_profile
        && let Some(profile) = cfg.shell_profiles.get(name)
    {
        (profile.program.clone(), profile.args.clone())
    } else {
        (default_shell(), Vec::new())
    };
    match daemon.call(RequestBody::Create {
        program,
        args,
        cwd: std::env::current_dir()
            .ok()
            .map(|p| p.display().to_string()),
        workspace,
        tab,
        request_id: None,
    })? {
        ResponseBody::Created { info } => Ok(info.id),
        ResponseBody::Error { code, message } => {
            Err(format!("create failed ({code:?}): {message}"))
        }
        other => Err(format!("unexpected create reply: {other:?}")),
    }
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
    } else if state.selected >= state.sessions.len() {
        state.selected = state.sessions.len().saturating_sub(1);
    }
}

/// Launch the interactive TUI workspace. Automatically starts the per-user daemon if not running,
/// reconciles existing live sessions, loads user/project configuration with live reload (`Ctrl-b r`),
/// supports horizontal/vertical splits and pane zoom, and leaves all sessions alive on detach/quit.
pub fn run_tui(runtime_dir: &Path, poimen_exe: &Path, ascii_only: bool) -> Result<(), String> {
    let runtime_dir = PathBuf::from(runtime_dir);
    let (cfg_root, project_cfg, euid, mut current_cfg, startup_cfg_err) = load_initial_config();
    let initial_cfg = current_cfg
        .as_ref()
        .map(|c| c.get().config.clone())
        .unwrap_or_default();

    let mut daemon = DaemonConn::connect_or_spawn(&runtime_dir, poimen_exe)?;
    let mut sessions = load_sessions(&mut daemon, &runtime_dir)?;
    if sessions.is_empty() {
        let _ = create_shell_session(&mut daemon, &initial_cfg, None, None)?;
        sessions = load_sessions(&mut daemon, &runtime_dir)?;
    }

    let initial_panes = sessions
        .first()
        .map(|s| PaneLayout::single(s.id))
        .unwrap_or_else(PaneLayout::empty);

    let mut router = InputRouter::from_keymap(initial_cfg.keymap.clone());
    let mut state = ViewState {
        host_label: host_label(),
        sessions,
        selected: 0,
        panes: initial_panes,
        focus: router.focus,
        prefix_armed: router.prefix_armed,
        sidebar_open: initial_cfg.tui.sidebar_open,
        screens: BTreeMap::new(),
        status_message: startup_cfg_err,
        ascii_only,
        tui: initial_cfg.tui.clone(),
        theme: initial_cfg.theme.clone(),
        keymap: initial_cfg.keymap.clone(),
    };

    let mut holders: BTreeMap<SessionId, ActiveHolder> = BTreeMap::new();
    let mut last_pane_sizes: BTreeMap<SessionId, (u16, u16)> = BTreeMap::new();
    let mut dirty_panes: BTreeSet<SessionId> = BTreeSet::new();
    let mut last_layout = LayoutMetrics::default();
    let mut guard = TerminalGuard::enter(initial_cfg.tui.mouse)?;

    let mut needs_draw = true;
    let mut last_refresh = Instant::now() - Duration::from_secs(1);
    let mut last_mem_refresh = Instant::now();

    loop {
        // Reconcile connected holders with the set of sessions currently present in the pane layout.
        let desired_panes: BTreeSet<SessionId> = state.panes.leaves().into_iter().collect();
        let stale_holders: Vec<SessionId> = holders
            .keys()
            .copied()
            .filter(|id| !desired_panes.contains(id))
            .collect();
        for id in stale_holders {
            holders.remove(&id);
            state.screens.remove(&id);
            last_pane_sizes.remove(&id);
            dirty_panes.remove(&id);
            let _ = daemon.call(RequestBody::Detach { session: id });
            needs_draw = true;
        }
        for &id in &desired_panes {
            if let std::collections::btree_map::Entry::Vacant(slot) = holders.entry(id) {
                let _ = daemon.call(RequestBody::Attach { session: id });
                match ActiveHolder::connect(&runtime_dir, id) {
                    Ok(mut h) => {
                        if let Some(&(rows, cols)) = last_pane_sizes.get(&id)
                            && rows > 0
                            && cols > 0
                        {
                            let _ = h.resize_if_needed(rows, cols);
                        }
                        if let Ok(screen) = h.fetch_screen() {
                            state.screens.insert(id, screen);
                        }
                        if let Some(s) = state.sessions.iter_mut().find(|s| s.id == id) {
                            s.memory_bytes = h.last_memory_bytes;
                        }
                        slot.insert(h);
                    }
                    Err(e) => {
                        state.status_message = Some(e);
                    }
                }
                needs_draw = true;
            }
        }

        // Drain holder dirty/exit signals across ALL visible panes so unfocused splits stay live.
        let mut exited_sessions = Vec::new();
        for (&sid, h) in &holders {
            while let Ok(sig) = h.signals.try_recv() {
                match sig {
                    HolderSignal::Dirty => {
                        dirty_panes.insert(sid);
                    }
                    HolderSignal::Exited => {
                        exited_sessions.push(sid);
                    }
                }
            }
        }
        if !exited_sessions.is_empty() {
            for sid in exited_sessions {
                holders.remove(&sid);
                state.screens.remove(&sid);
                last_pane_sizes.remove(&sid);
                dirty_panes.remove(&sid);
                state.panes.remove_session(sid);
            }
            if let Ok(fresh) = load_sessions(&mut daemon, &runtime_dir) {
                state.sessions = fresh;
                if state.panes.pane_count() == 0
                    && let Some(first) = state.sessions.first()
                {
                    state.panes = PaneLayout::single(first.id);
                }
                sync_selected_to_focused(&mut state);
            }
            state.status_message = Some("session exited".to_string());
            needs_draw = true;
        } else if !dirty_panes.is_empty() && last_refresh.elapsed() >= Duration::from_millis(16) {
            let to_refresh: Vec<SessionId> = dirty_panes.iter().copied().collect();
            dirty_panes.clear();
            for sid in to_refresh {
                if let Some(h) = holders.get_mut(&sid) {
                    match h.fetch_screen() {
                        Ok(screen) => {
                            state.screens.insert(sid, screen);
                        }
                        Err(e) => state.status_message = Some(e),
                    }
                }
            }
            needs_draw = true;
            last_refresh = Instant::now();
        }

        if last_mem_refresh.elapsed() >= Duration::from_secs(2) {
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
            last_mem_refresh = Instant::now();
        }

        state.focus = router.focus;
        state.prefix_armed = router.prefix_armed;

        if needs_draw {
            let mut layout_metrics = LayoutMetrics::default();
            guard
                .terminal
                .draw(|f| {
                    layout_metrics = render_with_layout(f, &state);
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

        if event::poll(Duration::from_millis(20)).map_err(|e| format!("poll error: {e}"))? {
            let pending_action: Option<Action> = match event::read()
                .map_err(|e| format!("read event: {e}"))?
            {
                Event::Key(key) => {
                    state.status_message = None;
                    needs_draw = true;
                    Some(router.handle_key(key))
                }
                Event::Mouse(mouse) if state.tui.mouse => {
                    let col = mouse.column;
                    let row = mouse.row;
                    match mouse.kind {
                        MouseEventKind::Down(MouseButton::Left) => {
                            router.prefix_armed = false;
                            match last_layout.hit_test(col, row) {
                                Some(HitAction::DismissStatus) => {
                                    state.status_message = None;
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::ToggleFocusMode) => {
                                    router.focus = match router.focus {
                                        FocusMode::Pty => FocusMode::Nav,
                                        FocusMode::Nav => FocusMode::Pty,
                                    };
                                    needs_draw = true;
                                    None
                                }
                                Some(HitAction::SelectSession(idx)) => {
                                    if let Some(s) = state.sessions.get(idx) {
                                        let sid = s.id;
                                        state.selected = idx;
                                        state.panes.focus_session(sid);
                                        router.focus = FocusMode::Pty;
                                        state.status_message = None;
                                        needs_draw = true;
                                    }
                                    None
                                }
                                Some(HitAction::FocusPane(sid)) => {
                                    let already_focused = state.panes.focused() == Some(sid)
                                        && router.focus == FocusMode::Pty;
                                    if !already_focused {
                                        state.panes.focus_session(sid);
                                        sync_selected_to_focused(&mut state);
                                        router.focus = FocusMode::Pty;
                                        state.status_message = None;
                                        needs_draw = true;
                                        None
                                    } else {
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
                                Some(HitAction::ReloadConfig) => {
                                    needs_draw = true;
                                    Some(Action::ReloadConfig)
                                }
                                Some(HitAction::QuitDetach) => Some(Action::QuitDetach),
                                None => None,
                            }
                        }
                        MouseEventKind::ScrollUp if last_layout.sidebar_contains(col, row) => {
                            needs_draw = true;
                            Some(Action::SelectPrev)
                        }
                        MouseEventKind::ScrollDown if last_layout.sidebar_contains(col, row) => {
                            needs_draw = true;
                            Some(Action::SelectNext)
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
                match action {
                    Action::None
                    | Action::PrefixChanged(_)
                    | Action::FocusPty
                    | Action::FocusNav => {}
                    Action::SendPty(bytes) => {
                        if let Some(fid) = state.panes.focused()
                            && let Some(h) = holders.get_mut(&fid)
                        {
                            if let Err(e) = h.write_input(bytes) {
                                state.status_message = Some(e);
                            } else {
                                dirty_panes.insert(fid);
                            }
                        }
                    }
                    Action::SelectNext => {
                        if !state.sessions.is_empty() {
                            state.selected = (state.selected + 1) % state.sessions.len();
                            let sid = state.sessions[state.selected].id;
                            state.panes.focus_session(sid);
                        }
                    }
                    Action::SelectPrev => {
                        if !state.sessions.is_empty() {
                            state.selected = if state.selected == 0 {
                                state.sessions.len() - 1
                            } else {
                                state.selected - 1
                            };
                            let sid = state.sessions[state.selected].id;
                            state.panes.focus_session(sid);
                        }
                    }
                    Action::ToggleSidebar => {
                        state.sidebar_open = !state.sidebar_open;
                    }
                    Action::NewSession => {
                        let active_cfg = current_cfg
                            .as_ref()
                            .map(|c| c.get().config.clone())
                            .unwrap_or_default();
                        match create_shell_session(&mut daemon, &active_cfg, None, None) {
                            Ok(new_id) => {
                                if let Ok(fresh) = load_sessions(&mut daemon, &runtime_dir) {
                                    state.sessions = fresh;
                                    state.panes.focus_session(new_id);
                                    sync_selected_to_focused(&mut state);
                                    router.focus = FocusMode::Pty;
                                    state.status_message = Some(format!("started {new_id}"));
                                }
                            }
                            Err(e) => state.status_message = Some(e),
                        }
                    }
                    Action::SplitVertical => {
                        let active_cfg = current_cfg
                            .as_ref()
                            .map(|c| c.get().config.clone())
                            .unwrap_or_default();
                        let (ws, tab) = state
                            .active_session()
                            .map(|s| (s.workspace, s.tab))
                            .unwrap_or((None, None));
                        match create_shell_session(&mut daemon, &active_cfg, ws, tab) {
                            Ok(new_id) => {
                                if let Ok(fresh) = load_sessions(&mut daemon, &runtime_dir) {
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
                        let active_cfg = current_cfg
                            .as_ref()
                            .map(|c| c.get().config.clone())
                            .unwrap_or_default();
                        let (ws, tab) = state
                            .active_session()
                            .map(|s| (s.workspace, s.tab))
                            .unwrap_or((None, None));
                        match create_shell_session(&mut daemon, &active_cfg, ws, tab) {
                            Ok(new_id) => {
                                if let Ok(fresh) = load_sessions(&mut daemon, &runtime_dir) {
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
                        if let Some(next_id) = state.panes.focus_next_pane() {
                            sync_selected_to_focused(&mut state);
                            router.focus = FocusMode::Pty;
                            state.status_message = Some(format!("focused {next_id}"));
                        }
                    }
                    Action::ToggleZoom => {
                        let zoomed = state.panes.toggle_zoom();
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
                    Action::StopSession => {
                        if let Some(id) = state.active_session().map(|s| s.id) {
                            holders.remove(&id);
                            state.screens.remove(&id);
                            last_pane_sizes.remove(&id);
                            dirty_panes.remove(&id);
                            state.panes.remove_session(id);
                            let _ = daemon.call(RequestBody::Stop { session: id });
                            thread::sleep(Duration::from_millis(60));
                            if let Ok(fresh) = load_sessions(&mut daemon, &runtime_dir) {
                                state.sessions = fresh;
                                if state.panes.pane_count() == 0
                                    && let Some(first) = state.sessions.first()
                                {
                                    state.panes = PaneLayout::single(first.id);
                                }
                                sync_selected_to_focused(&mut state);
                            }
                            state.status_message = Some(format!("stopped {id}"));
                        }
                    }
                    Action::QuitDetach => {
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

    drop(guard);
    Ok(())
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
