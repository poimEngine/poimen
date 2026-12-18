//! Local protocol v1 server for the per-user daemon.

use crate::access::{DaemonAccess, from_role_info, to_grant_info, to_holder_role};
use crate::holder_client::{
    grant_holder_access, query_status, revoke_holder_access, spawn_holder, terminate_holder,
    to_domain_exit,
};
use crate::reconcile::reconcile_sessions;
use crate::topology_state::{PersistedTopology, save_persisted_topology};
use crate::transport::{OwnedSocket, session_dir, socket_path};
use poimen_domain::access::{ActorId, GrantId};
use poimen_domain::session::{AttachError, ClientId, Event, ExitStatus, Owner, Session, SessionId};
use poimen_domain::topology::{PaneContext, TabId, Topology, WorkspaceId};
use poimen_protocol::{
    AccessRoleInfo, ErrorCode, FrameError, Request, RequestBody, Response, ResponseBody,
    SessionInfo, SessionTopology, StateInfo, negotiate, read_frame, write_frame,
};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Config {
    /// Directory holding `daemon.sock` and `sessions/` (typically `$XDG_RUNTIME_DIR/poimen`).
    pub runtime_dir: PathBuf,
    /// Executable launched as a separate process to host each session PTY.
    pub holder_program: PathBuf,
    /// Fixed arguments passed to `holder_program` before `--session ...`.
    pub holder_args: Vec<String>,
    /// Numeric Unix user id that owns this daemon and its sessions.
    pub owner_uid: u32,
}

#[derive(Debug)]
pub(crate) struct SessionEntry {
    pub(crate) session: Session,
    pub(crate) dir: PathBuf,
    pub(crate) child_pid: Option<u32>,
    pub(crate) topology: Option<SessionTopology>,
}

impl SessionEntry {
    pub(crate) fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.session.id(),
            owner: self.session.owner().0,
            state: StateInfo::from(self.session.state()),
            attached_clients: self.session.attached().count() as u32,
            topology: self.topology.clone(),
        }
    }
}

struct Registry {
    next_id: u64,
    topology: Topology,
    access: DaemonAccess,
    sessions: BTreeMap<SessionId, SessionEntry>,
}

struct Shared {
    cfg: Config,
    registry: Mutex<Registry>,
    next_client: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bind the user-owned daemon socket and serve local protocol v1 clients until `shutdown` becomes `true`.
pub fn serve_until(cfg: Config, shutdown: Arc<AtomicBool>) -> io::Result<()> {
    let owned = OwnedSocket::bind(&cfg.runtime_dir, cfg.owner_uid)?;
    let (sessions, next_id, topology, _) = reconcile_sessions(&cfg.runtime_dir, cfg.owner_uid)?;
    let shared = Arc::new(Shared {
        cfg,
        registry: Mutex::new(Registry {
            next_id,
            topology,
            access: DaemonAccess::default(),
            sessions,
        }),
        next_client: AtomicU64::new(1),
    });

    while !shutdown.load(Ordering::SeqCst) {
        match owned.listener().accept() {
            Ok((conn, _)) => {
                if conn.set_nonblocking(false).is_err() {
                    continue;
                }
                let s = shared.clone();
                let client_id = ClientId(s.next_client.fetch_add(1, Ordering::SeqCst));
                thread::spawn(move || handle_client(s, conn, client_id));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Run the daemon until the process exits.
pub fn serve(cfg: Config) -> io::Result<()> {
    serve_until(cfg, Arc::new(AtomicBool::new(false)))
}

fn send(conn: &mut UnixStream, id: u64, body: ResponseBody) -> Result<(), FrameError> {
    write_frame(conn, &Response { id, body })
}

fn err(code: ErrorCode, message: impl Into<String>) -> ResponseBody {
    ResponseBody::Error {
        code,
        message: message.into(),
    }
}

fn handle_client(shared: Arc<Shared>, mut conn: UnixStream, client_id: ClientId) {
    let mut greeted = false;
    loop {
        let req: Request = match read_frame(&mut conn) {
            Ok(r) => r,
            Err(FrameError::Json(e)) => {
                let _ = send(&mut conn, 0, err(ErrorCode::InvalidRequest, e.to_string()));
                continue;
            }
            Err(FrameError::TooLarge(_)) => {
                let _ = send(
                    &mut conn,
                    0,
                    err(ErrorCode::FrameTooLarge, "frame over the limit; closing"),
                );
                break;
            }
            Err(_) => break,
        };
        let id = req.id;
        let body = match req.body {
            RequestBody::Hello { versions } => match negotiate(&versions) {
                Some(version) => {
                    greeted = true;
                    ResponseBody::HelloOk { version }
                }
                None => err(
                    ErrorCode::UnsupportedVersion,
                    "this daemon speaks version 1",
                ),
            },
            _ if !greeted => err(ErrorCode::HandshakeRequired, "send hello first"),
            RequestBody::Create {
                program,
                args,
                cwd,
                workspace,
                tab,
            } => handle_create(&shared, &program, &args, cwd.as_deref(), workspace, tab),
            RequestBody::List => handle_list(&shared),
            RequestBody::Inspect { session } => handle_inspect(&shared, session),
            RequestBody::Attach { session } => handle_attach(&shared, session, client_id),
            RequestBody::Detach { session } => handle_detach(&shared, session, client_id),
            RequestBody::Stop { session } => handle_stop(&shared, session),
            RequestBody::GrantAccess {
                session,
                actor,
                role,
            } => handle_grant_access(&shared, session, &actor, role),
            RequestBody::RevokeAccess { session, grant_id } => {
                handle_revoke_access(&shared, session, &grant_id)
            }
            RequestBody::ListAccess { session } => handle_list_access(&shared, session),
        };
        if send(&mut conn, id, body).is_err() {
            break;
        }
    }

    // Detach this client from every session it attached to; never alters lifecycle state.
    let mut reg = lock(&shared.registry);
    for entry in reg.sessions.values_mut() {
        entry.session.detach(client_id);
    }
}

fn handle_create(
    shared: &Shared,
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    workspace: Option<WorkspaceId>,
    tab: Option<TabId>,
) -> ResponseBody {
    if program.trim().is_empty() {
        return err(ErrorCode::InvalidRequest, "program must not be empty");
    }
    let (id, dir, ctx) = {
        let mut reg = lock(&shared.registry);
        let id = SessionId::new(reg.next_id);
        let loc = match reg.topology.allocate_pane(workspace, tab, id) {
            Ok(loc) => loc,
            Err(e) => return err(ErrorCode::InvalidRequest, e.to_string()),
        };
        reg.next_id += 1;
        let machine = reg.topology.machine().clone();
        let persisted =
            PersistedTopology::from_state(&machine, reg.next_id, reg.topology.counters());
        if let Err(e) = save_persisted_topology(&shared.cfg.runtime_dir, &persisted) {
            reg.topology.close_pane(loc.pane);
            return err(
                ErrorCode::Internal,
                format!("failed to persist topology counters: {e}"),
            );
        }
        let session_topo = SessionTopology {
            machine: machine.clone(),
            workspace: loc.workspace,
            tab: loc.tab,
            pane: loc.pane,
        };
        let ctx = PaneContext::new(
            machine,
            loc.workspace,
            loc.tab,
            loc.pane,
            socket_path(&shared.cfg.runtime_dir).display().to_string(),
        );
        let dir = session_dir(&shared.cfg.runtime_dir, id);
        reg.sessions.insert(
            id,
            SessionEntry {
                session: Session::new(id, Owner(shared.cfg.owner_uid)),
                dir: dir.clone(),
                child_pid: None,
                topology: Some(session_topo),
            },
        );
        (id, dir, ctx)
    };

    match spawn_holder(
        &shared.cfg.holder_program,
        &shared.cfg.holder_args,
        id,
        &dir,
        &ctx,
        program,
        args,
        cwd,
    ) {
        Ok(meta) => {
            let mut reg = lock(&shared.registry);
            if let Some(entry) = reg.sessions.get_mut(&id) {
                let _ = entry.session.apply(Event::Started);
                entry.child_pid = Some(meta.child_pid);
                ResponseBody::Created { info: entry.info() }
            } else {
                err(ErrorCode::Internal, "session vanished during create")
            }
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&dir);
            let mut reg = lock(&shared.registry);
            reg.topology.close_pane(ctx.pane);
            if let Some(entry) = reg.sessions.get_mut(&id) {
                let _ = entry.session.apply(Event::StartFailed);
            }
            err(ErrorCode::Internal, format!("failed to start holder: {e}"))
        }
    }
}

fn refresh_entry(entry: &mut SessionEntry) {
    if entry.session.state().is_final() {
        return;
    }
    match query_status(&entry.dir, entry.session.id()) {
        Ok(st) => {
            entry.child_pid = Some(st.child_pid);
            if let Some(exit) = st.exit {
                let _ = entry
                    .session
                    .apply(Event::ProcessExited(to_domain_exit(exit)));
            }
        }
        Err(_) => {
            // Holder is gone after ending or being killed; record final exit if not already final.
            let _ = entry
                .session
                .apply(Event::ProcessExited(ExitStatus::Signal(9)));
        }
    }
}

fn handle_list(shared: &Shared) -> ResponseBody {
    let mut reg = lock(&shared.registry);
    let mut sessions = Vec::with_capacity(reg.sessions.len());
    for entry in reg.sessions.values_mut() {
        refresh_entry(entry);
        sessions.push(entry.info());
    }
    ResponseBody::Sessions { sessions }
}

fn handle_inspect(shared: &Shared, id: SessionId) -> ResponseBody {
    let mut reg = lock(&shared.registry);
    let Some(entry) = reg.sessions.get_mut(&id) else {
        return err(ErrorCode::UnknownSession, format!("unknown session {id}"));
    };
    refresh_entry(entry);
    ResponseBody::Info { info: entry.info() }
}

fn handle_attach(shared: &Shared, id: SessionId, client_id: ClientId) -> ResponseBody {
    let mut reg = lock(&shared.registry);
    let Some(entry) = reg.sessions.get_mut(&id) else {
        return err(ErrorCode::UnknownSession, format!("unknown session {id}"));
    };
    refresh_entry(entry);
    match entry.session.attach(client_id) {
        Ok(()) => ResponseBody::Attached { info: entry.info() },
        Err(AttachError::NotRunning(state)) => err(
            ErrorCode::InvalidState,
            format!("session {id} is not running ({state:?})"),
        ),
        Err(AttachError::AlreadyAttached(_)) => err(
            ErrorCode::InvalidState,
            format!("client is already attached to {id}"),
        ),
    }
}

fn handle_detach(shared: &Shared, id: SessionId, client_id: ClientId) -> ResponseBody {
    let mut reg = lock(&shared.registry);
    let Some(entry) = reg.sessions.get_mut(&id) else {
        return err(ErrorCode::UnknownSession, format!("unknown session {id}"));
    };
    entry.session.detach(client_id);
    ResponseBody::Detached
}

fn handle_stop(shared: &Shared, id: SessionId) -> ResponseBody {
    let (dir, info) = {
        let mut reg = lock(&shared.registry);
        let Some(entry) = reg.sessions.get_mut(&id) else {
            return err(ErrorCode::UnknownSession, format!("unknown session {id}"));
        };
        refresh_entry(entry);
        if let Err(e) = entry.session.apply(Event::TerminateRequested) {
            return err(
                ErrorCode::InvalidState,
                format!("cannot stop session {id} from state {:?}", e.from),
            );
        }
        (entry.dir.clone(), entry.info())
    };

    let _ = terminate_holder(&dir, id);
    ResponseBody::Stopping { info }
}

fn handle_grant_access(
    shared: &Shared,
    session: SessionId,
    actor: &str,
    role: AccessRoleInfo,
) -> ResponseBody {
    let actor_id = match ActorId::parse(actor) {
        Ok(a) => a,
        Err(msg) => return err(ErrorCode::InvalidRequest, msg),
    };
    let domain_role = from_role_info(role);
    let (dir, grant) = {
        let mut reg = lock(&shared.registry);
        let Some(entry) = reg.sessions.get_mut(&session) else {
            return err(
                ErrorCode::UnknownSession,
                format!("unknown session {session}"),
            );
        };
        refresh_entry(entry);
        let dir = entry.dir.clone();
        let grant = reg.access.grant(session, actor_id, domain_role);
        (dir, grant)
    };
    if let Err(e) = grant_holder_access(
        &dir,
        session,
        &grant.id.to_string(),
        to_holder_role(domain_role),
    ) {
        let mut reg = lock(&shared.registry);
        let _ = reg.access.revoke(session, grant.id);
        return err(
            ErrorCode::Internal,
            format!("failed to register grant on holder: {e}"),
        );
    }
    ResponseBody::AccessGranted {
        grant: to_grant_info(&grant),
    }
}

fn handle_revoke_access(shared: &Shared, session: SessionId, grant_id: &str) -> ResponseBody {
    let parsed: GrantId = match grant_id.parse() {
        Ok(g) => g,
        Err(e) => return err(ErrorCode::InvalidRequest, e.to_string()),
    };
    let dir = {
        let mut reg = lock(&shared.registry);
        let Some(entry) = reg.sessions.get(&session) else {
            return err(
                ErrorCode::UnknownSession,
                format!("unknown session {session}"),
            );
        };
        let dir = entry.dir.clone();
        if !reg.access.revoke(session, parsed) {
            return err(
                ErrorCode::InvalidRequest,
                format!("unknown or already revoked grant {grant_id} on {session}"),
            );
        }
        dir
    };
    let _ = revoke_holder_access(&dir, session, grant_id);
    ResponseBody::AccessRevoked {
        grant_id: grant_id.to_owned(),
    }
}

fn handle_list_access(shared: &Shared, session: SessionId) -> ResponseBody {
    let reg = lock(&shared.registry);
    if !reg.sessions.contains_key(&session) {
        return err(
            ErrorCode::UnknownSession,
            format!("unknown session {session}"),
        );
    }
    ResponseBody::AccessList {
        grants: reg.access.list(session),
    }
}
