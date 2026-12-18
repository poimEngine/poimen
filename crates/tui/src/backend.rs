//! Runtime backend connecting the interactive TUI to the per-user daemon and active holder.

use crate::focus::{Action, FocusMode, InputRouter};
use crate::layout::{SessionSummary, ViewState, render};
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use poimen_config::{Config, Current, config_root};
use poimen_daemon::{current_uid, read_meta, session_dir, socket_path};
use poimen_domain::session::SessionId;
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody, ScreenSnapshot,
};
use poimen_protocol::{
    FrameError, Request, RequestBody, Response, ResponseBody, StateInfo, read_frame, write_frame,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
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
    session: SessionId,
    ctrl: UnixStream,
    next_req_id: u64,
    next_input_seq: u64,
    last_size: (u16, u16),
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

        Ok(Self {
            session,
            ctrl,
            next_req_id: 10,
            next_input_seq: status.last_input_seq + 1,
            last_size: (status.rows, status.cols),
            sub_socket,
            signals: rx,
        })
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
}

impl TerminalGuard {
    fn enter() -> Result<Self, String> {
        enable_raw_mode().map_err(|e| format!("enable raw mode: {e}"))?;
        let mut stdout = io::stdout();
        if let Err(e) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(format!("enter alternate screen: {e}"));
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(e) => {
                let _ = disable_raw_mode();
                let _ = execute!(io::stdout(), LeaveAlternateScreen);
                return Err(format!("init terminal: {e}"));
            }
        };
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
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
                SessionSummary {
                    id: s.id,
                    state: s.state,
                    attached_clients: s.attached_clients,
                    child_pid,
                }
            })
            .collect()),
        other => Err(format!("unexpected list reply: {other:?}")),
    }
}

fn create_shell_session(daemon: &mut DaemonConn, cfg: &Config) -> Result<SessionId, String> {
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
        workspace: None,
        tab: None,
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

/// Launch the interactive TUI workspace. Automatically starts the per-user daemon if not running,
/// reconciles existing live sessions, loads user/project configuration with live reload (`Ctrl-b r`),
/// and leaves all sessions alive on detach/quit.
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
        let _ = create_shell_session(&mut daemon, &initial_cfg)?;
        sessions = load_sessions(&mut daemon, &runtime_dir)?;
    }

    let mut router = InputRouter::from_keymap(initial_cfg.keymap.clone());
    let mut state = ViewState {
        host_label: host_label(),
        sessions,
        selected: 0,
        focus: router.focus,
        prefix_armed: router.prefix_armed,
        sidebar_open: initial_cfg.tui.sidebar_open,
        screen: None,
        status_message: startup_cfg_err,
        ascii_only,
        tui: initial_cfg.tui.clone(),
        theme: initial_cfg.theme.clone(),
        keymap: initial_cfg.keymap.clone(),
    };

    let mut active: Option<ActiveHolder> = None;
    let mut guard = TerminalGuard::enter()?;

    let mut last_pane_size = (0u16, 0u16);
    let mut needs_screen_refresh = true;
    let mut needs_draw = true;
    let mut last_refresh = Instant::now() - Duration::from_secs(1);

    loop {
        // Ensure active holder matches the currently selected session.
        let desired = state.active_session().map(|s| s.id);
        if active.as_ref().map(|a| a.session) != desired {
            if let Some(prev) = active.take() {
                let _ = daemon.call(RequestBody::Detach {
                    session: prev.session,
                });
            }
            state.screen = None;
            if let Some(id) = desired {
                let _ = daemon.call(RequestBody::Attach { session: id });
                match ActiveHolder::connect(&runtime_dir, id) {
                    Ok(mut h) => {
                        if last_pane_size.0 > 0 && last_pane_size.1 > 0 {
                            let _ = h.resize_if_needed(last_pane_size.0, last_pane_size.1);
                        }
                        state.screen = h.fetch_screen().ok();
                        active = Some(h);
                    }
                    Err(e) => {
                        state.status_message = Some(e);
                    }
                }
            }
            needs_screen_refresh = false;
            needs_draw = true;
        }

        // Drain holder dirty/exit signals without blocking.
        let mut session_exited = false;
        if let Some(ref h) = active {
            while let Ok(sig) = h.signals.try_recv() {
                match sig {
                    HolderSignal::Dirty => needs_screen_refresh = true,
                    HolderSignal::Exited => session_exited = true,
                }
            }
        }
        if session_exited {
            active = None;
            state.screen = None;
            if let Ok(fresh) = load_sessions(&mut daemon, &runtime_dir) {
                state.sessions = fresh;
                if state.selected >= state.sessions.len() {
                    state.selected = state.sessions.len().saturating_sub(1);
                }
            }
            state.status_message = Some("session exited".to_string());
            needs_draw = true;
        } else if needs_screen_refresh && last_refresh.elapsed() >= Duration::from_millis(16) {
            if let Some(ref mut h) = active {
                match h.fetch_screen() {
                    Ok(screen) => state.screen = Some(screen),
                    Err(e) => state.status_message = Some(e),
                }
            }
            needs_screen_refresh = false;
            needs_draw = true;
            last_refresh = Instant::now();
        }

        state.focus = router.focus;
        state.prefix_armed = router.prefix_armed;

        if needs_draw {
            let mut pane_rect = ratatui::layout::Rect::default();
            guard
                .terminal
                .draw(|f| {
                    pane_rect = render(f, &state);
                })
                .map_err(|e| format!("draw error: {e}"))?;
            needs_draw = false;

            let new_size = (pane_rect.height.max(1), pane_rect.width.max(1));
            if new_size != last_pane_size {
                last_pane_size = new_size;
                if let Some(ref mut h) = active
                    && h.resize_if_needed(new_size.0, new_size.1).unwrap_or(false)
                {
                    needs_screen_refresh = true;
                }
            }
        }

        if event::poll(Duration::from_millis(20)).map_err(|e| format!("poll error: {e}"))? {
            match event::read().map_err(|e| format!("read event: {e}"))? {
                Event::Key(key) => {
                    state.status_message = None;
                    needs_draw = true;
                    match router.handle_key(key) {
                        Action::None
                        | Action::PrefixChanged(_)
                        | Action::FocusPty
                        | Action::FocusNav => {}
                        Action::SendPty(bytes) => {
                            if let Some(ref mut h) = active {
                                if let Err(e) = h.write_input(bytes) {
                                    state.status_message = Some(e);
                                } else {
                                    needs_screen_refresh = true;
                                }
                            }
                        }
                        Action::SelectNext => {
                            if !state.sessions.is_empty() {
                                state.selected = (state.selected + 1) % state.sessions.len();
                            }
                        }
                        Action::SelectPrev => {
                            if !state.sessions.is_empty() {
                                state.selected = if state.selected == 0 {
                                    state.sessions.len() - 1
                                } else {
                                    state.selected - 1
                                };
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
                            match create_shell_session(&mut daemon, &active_cfg) {
                                Ok(new_id) => {
                                    if let Ok(fresh) = load_sessions(&mut daemon, &runtime_dir) {
                                        state.sessions = fresh;
                                        if let Some(pos) =
                                            state.sessions.iter().position(|s| s.id == new_id)
                                        {
                                            state.selected = pos;
                                        }
                                        router.focus = FocusMode::Pty;
                                        state.status_message = Some(format!("started {new_id}"));
                                    }
                                }
                                Err(e) => state.status_message = Some(e),
                            }
                        }
                        Action::ReloadConfig => {
                            if let Some(ref root_path) = cfg_root {
                                let res = match current_cfg.as_mut() {
                                    Some(cur) => {
                                        cur.reload(root_path, project_cfg.as_deref(), euid)
                                    }
                                    None => {
                                        match Current::load(root_path, project_cfg.as_deref(), euid)
                                        {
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
                                            router.set_keymap(c.keymap.clone());
                                            state.status_message =
                                                Some("reloaded config".to_string());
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
                                active = None;
                                state.screen = None;
                                let _ = daemon.call(RequestBody::Stop { session: id });
                                thread::sleep(Duration::from_millis(60));
                                if let Ok(fresh) = load_sessions(&mut daemon, &runtime_dir) {
                                    state.sessions = fresh;
                                    if state.selected >= state.sessions.len() {
                                        state.selected = state.sessions.len().saturating_sub(1);
                                    }
                                }
                                state.status_message = Some(format!("stopped {id}"));
                            }
                        }
                        Action::QuitDetach => {
                            if let Some(prev) = active.take() {
                                let _ = daemon.call(RequestBody::Detach {
                                    session: prev.session,
                                });
                            }
                            break;
                        }
                    }
                }
                Event::Resize(_, _) => {
                    needs_screen_refresh = true;
                    needs_draw = true;
                }
                _ => {}
            }
        }
    }

    drop(guard);
    Ok(())
}
