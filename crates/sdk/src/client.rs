//! Public Rust client speaking local protocol v1 over the per-user Unix socket (#44).

use poimen_domain::session::SessionId;
use poimen_domain::topology::{PaneId, TabId, WorkspaceId};
use poimen_local::deadline::Connection;
use poimen_protocol::{
    AgentMessageInfo, ErrorCode, FrameError, MessageKindInfo, Request, RequestBody, Response,
    ResponseBody, SUPPORTED_VERSIONS, SessionInfo, WaitInfo,
};
use std::fmt;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum SdkError {
    Io(io::Error),
    Frame(FrameError),
    Daemon { code: ErrorCode, message: String },
    UnexpectedResponse(String),
}

impl fmt::Display for SdkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::Frame(e) => write!(f, "protocol frame error: {e:?}"),
            Self::Daemon { code, message } => write!(f, "daemon error ({code:?}): {message}"),
            Self::UnexpectedResponse(msg) => write!(f, "unexpected daemon response: {msg}"),
        }
    }
}

impl std::error::Error for SdkError {}

impl SdkError {
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Io(e)|Self::Frame(FrameError::Io(e)) if e.kind()==io::ErrorKind::TimedOut)
    }
}

/// Authenticated local client for CLI, TUI, desktop apps, and external Rust tools.
pub struct PoimenClient {
    pub(crate) stream: Connection,
    pub(crate) next_id: u64,
    negotiated_version: u32,
    pub(crate) capabilities: Vec<String>,
}

impl PoimenClient {
    /// Connect to `daemon_sock` and negotiate local protocol v1.
    pub fn connect(daemon_sock: &Path) -> Result<Self, SdkError> {
        Self::connect_until(daemon_sock, Instant::now() + Duration::from_secs(10))
    }

    pub fn connect_until(daemon_sock: &Path, deadline: Instant) -> Result<Self, SdkError> {
        Self::connect_versions(daemon_sock, deadline, SUPPORTED_VERSIONS)
    }

    pub(crate) fn connect_versions(
        daemon_sock: &Path,
        deadline: Instant,
        versions: &[u32],
    ) -> Result<Self, SdkError> {
        let stream = Connection::connect(daemon_sock, deadline).map_err(SdkError::Io)?;
        let mut client = Self {
            stream,
            next_id: 1,
            negotiated_version: 0,
            capabilities: vec![],
        };
        match client.call_until(
            RequestBody::Hello {
                versions: versions.to_vec(),
            },
            deadline,
        )? {
            ResponseBody::HelloOk { version } if versions.contains(&version) => {
                client.negotiated_version = version;
                Ok(client)
            }
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            other => Err(SdkError::UnexpectedResponse(format!("{other:?}"))),
        }
    }

    /// Review an event run on its destination. It can query a provider catalog and never starts a worker.
    /// The returned digest must accompany a separately confirmed start.
    pub fn preflight_event_bindings(
        &mut self,
        mut action: poimen_protocol::coordination::EventRunAction,
    ) -> Result<serde_json::Value, SdkError> {
        use poimen_protocol::coordination::EventRunAction;
        let EventRunAction::Start {
            confirm,
            reviewed_binding,
            ..
        } = &mut action
        else {
            return Err(SdkError::UnexpectedResponse(
                "Expected an event run start request".into(),
            ));
        };
        *confirm = false;
        *reviewed_binding = None;
        match self.call(RequestBody::EventRun { action })? {
            ResponseBody::EventRun { data } if data["preview"] == true => Ok(data),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            _ => Err(SdkError::UnexpectedResponse(
                "Expected a binding preview".into(),
            )),
        }
    }

    pub fn protocol_version(&self) -> u32 {
        self.negotiated_version
    }

    pub fn call(&mut self, body: RequestBody) -> Result<ResponseBody, SdkError> {
        self.call_until(body, Instant::now() + Duration::from_secs(10))
    }

    pub fn call_until(
        &mut self,
        body: RequestBody,
        deadline: Instant,
    ) -> Result<ResponseBody, SdkError> {
        poimen_protocol::collect_pages(body, |request| self.page_until(request, deadline))
    }

    /// Exchange one frame without automatically following a page cursor.
    pub fn call_page(&mut self, body: RequestBody) -> Result<ResponseBody, SdkError> {
        self.page_until(body, Instant::now() + Duration::from_secs(10))
    }

    fn page_until(
        &mut self,
        body: RequestBody,
        deadline: Instant,
    ) -> Result<ResponseBody, SdkError> {
        if let RequestBody::Coordinate { action } = &body
            && action.requires_evidence()
            && !self.supports(poimen_protocol::coordination::EVIDENCE)
        {
            return Err(SdkError::Daemon {
                code: poimen_protocol::ErrorCode::UnsupportedVersion,
                message: "agent evidence requires an updated daemon".into(),
            });
        }
        if matches!(
            body,
            RequestBody::Coordinate { .. } | RequestBody::CreateAgent { .. }
        ) && !self.supports(poimen_protocol::coordination::COORDINATION)
        {
            return Err(SdkError::Daemon {
                code: poimen_protocol::ErrorCode::UnsupportedVersion,
                message: "agent coordination requires an updated daemon".into(),
            });
        }
        let id = self.next_id;
        self.next_id += 1;
        let hello = matches!(body, RequestBody::Hello { .. });
        let req = Request { id, body };
        let res: Response = if hello {
            let reply: poimen_protocol::HelloResponse = self
                .stream
                .exchange(&req, deadline)
                .map_err(SdkError::Frame)?;
            if reply.response.id == id
                && matches!(reply.response.body, ResponseBody::HelloOk { .. })
            {
                self.capabilities = reply.capabilities;
            }
            reply.response
        } else {
            self.stream
                .exchange(&req, deadline)
                .map_err(SdkError::Frame)?
        };
        if res.id != id {
            return Err(SdkError::UnexpectedResponse(format!(
                "response id mismatch: expected {id}, got {}",
                res.id
            )));
        }
        Ok(res.body)
    }

    pub fn supports(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|name| name == capability)
    }

    /// Reuse this connection. Only pre-capability v1 daemons need List.
    /// A refusal by a capable daemon must never trigger a wider query.
    pub fn resolve_pane(&mut self, pane: PaneId) -> Result<SessionInfo, SdkError> {
        self.resolve_pane_until(pane, Instant::now() + Duration::from_secs(10))
    }

    pub fn resolve_pane_until(
        &mut self,
        pane: PaneId,
        deadline: Instant,
    ) -> Result<SessionInfo, SdkError> {
        let owns = |info: &SessionInfo| {
            info.topology
                .as_ref()
                .is_some_and(|t| t.pane == pane && t.workspace == pane.workspace())
                && matches!(info.state, poimen_protocol::StateInfo::Running)
        };
        if !self.supports(poimen_protocol::RESOLVE_PANE) {
            return self
                .list_sessions_until(deadline)?
                .into_iter()
                .find(owns)
                .ok_or_else(|| SdkError::Daemon {
                    code: ErrorCode::UnknownSession,
                    message: format!("no live session owns pane {pane}"),
                });
        }
        match self.call_until(RequestBody::ResolvePane { pane }, deadline)? {
            ResponseBody::Info { info } if owns(&info) => Ok(info),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            _ => Err(SdkError::UnexpectedResponse(
                "invalid pane resolution".into(),
            )),
        }
    }

    /// Enumerate workspace roots and tabs, even before the first pane opens.
    pub fn list_topology(&mut self) -> Result<Vec<poimen_protocol::TopologyEntry>, SdkError> {
        match self.call(RequestBody::ListTopology { cursor: None })? {
            ResponseBody::Topology {
                entries,
                next: None,
            } => Ok(entries),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            other => Err(SdkError::UnexpectedResponse(format!("{other:?}"))),
        }
    }

    pub fn list_sessions(&mut self) -> Result<Vec<SessionInfo>, SdkError> {
        self.list_sessions_until(Instant::now() + Duration::from_secs(10))
    }
    fn list_sessions_until(&mut self, deadline: Instant) -> Result<Vec<SessionInfo>, SdkError> {
        match self.call_until(RequestBody::List, deadline)? {
            ResponseBody::Sessions { sessions } => Ok(sessions),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            other => Err(SdkError::UnexpectedResponse(format!("{other:?}"))),
        }
    }

    pub fn create_session(
        &mut self,
        program: impl Into<String>,
        args: Vec<String>,
        cwd: Option<String>,
        workspace: Option<WorkspaceId>,
        tab: Option<TabId>,
        request_id: Option<String>,
    ) -> Result<SessionInfo, SdkError> {
        match self.call(RequestBody::Create {
            program: program.into(),
            args,
            cwd,
            workspace,
            tab,
            request_id,
            extra_env: Default::default(),
        })? {
            ResponseBody::Created { info } => Ok(info),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            other => Err(SdkError::UnexpectedResponse(format!("{other:?}"))),
        }
    }

    pub fn inspect_session(&mut self, session: SessionId) -> Result<SessionInfo, SdkError> {
        match self.call(RequestBody::Inspect { session })? {
            ResponseBody::Info { info } => Ok(info),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            other => Err(SdkError::UnexpectedResponse(format!("{other:?}"))),
        }
    }

    pub fn stop_session(&mut self, session: SessionId) -> Result<SessionInfo, SdkError> {
        match self.call(RequestBody::Stop { session })? {
            ResponseBody::Stopping { info } => Ok(info),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            other => Err(SdkError::UnexpectedResponse(format!("{other:?}"))),
        }
    }

    pub fn send_message(
        &mut self,
        workspace: WorkspaceId,
        from: PaneId,
        to: Option<PaneId>,
        kind: MessageKindInfo,
        payload: impl Into<String>,
    ) -> Result<AgentMessageInfo, SdkError> {
        match self.call(RequestBody::SendMessage {
            workspace,
            from,
            to,
            kind,
            payload: payload.into(),
        })? {
            ResponseBody::MessageSent { message } => Ok(message),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            other => Err(SdkError::UnexpectedResponse(format!("{other:?}"))),
        }
    }

    pub fn read_messages(
        &mut self,
        workspace: WorkspaceId,
        pane: PaneId,
        unread_only: bool,
        limit: Option<u32>,
    ) -> Result<Vec<AgentMessageInfo>, SdkError> {
        match self.call(RequestBody::ReadMessages {
            workspace,
            pane,
            unread_only,
            limit,
        })? {
            ResponseBody::Messages { messages } => Ok(messages),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            other => Err(SdkError::UnexpectedResponse(format!("{other:?}"))),
        }
    }

    pub fn list_waits(
        &mut self,
        workspace: WorkspaceId,
        waiter: Option<PaneId>,
    ) -> Result<Vec<WaitInfo>, SdkError> {
        match self.call(RequestBody::ListWaits { workspace, waiter })? {
            ResponseBody::Waits { waits } => Ok(waits),
            ResponseBody::Error { code, message } => Err(SdkError::Daemon { code, message }),
            other => Err(SdkError::UnexpectedResponse(format!("{other:?}"))),
        }
    }
}
