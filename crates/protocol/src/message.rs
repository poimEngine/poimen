use poimen_domain::session::{ExitStatus, SessionId, State};
use poimen_domain::topology::{MachineId, PaneId, TabId, WorkspaceId};
use serde::{Deserialize, Serialize};

mod session_id {
    use super::SessionId;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(id: &SessionId, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(id)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SessionId, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(|e: poimen_domain::session::ParseIdError| {
                D::Error::custom(format!("invalid session id {:?}", e.0))
            })
    }
}

macro_rules! string_id_serde {
    ($mod_name:ident, $opt_mod_name:ident, $ty:ident, $label:expr) => {
        mod $mod_name {
            use super::$ty;
            use serde::{Deserialize, Deserializer, Serializer, de::Error};

            pub fn serialize<S: Serializer>(id: &$ty, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(id)
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<$ty, D::Error> {
                String::deserialize(d)?
                    .parse()
                    .map_err(|e| D::Error::custom(format!("invalid {} ({e})", $label)))
            }
        }

        #[allow(dead_code)]
        mod $opt_mod_name {
            use super::$ty;
            use serde::{Deserialize, Deserializer, Serializer, de::Error};

            pub fn serialize<S: Serializer>(id: &Option<$ty>, s: S) -> Result<S::Ok, S::Error> {
                match id {
                    Some(v) => s.collect_str(v),
                    None => s.serialize_none(),
                }
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<$ty>, D::Error> {
                match Option::<String>::deserialize(d)? {
                    Some(raw) => raw
                        .parse()
                        .map(Some)
                        .map_err(|e| D::Error::custom(format!("invalid {} ({e})", $label))),
                    None => Ok(None),
                }
            }
        }
    };
}

string_id_serde!(machine_id, opt_machine_id, MachineId, "machine id");
string_id_serde!(workspace_id, opt_workspace_id, WorkspaceId, "workspace id");
string_id_serde!(tab_id, opt_tab_id, TabId, "tab id");
string_id_serde!(pane_id, opt_pane_id, PaneId, "pane id");

/// Client to daemon. `id` is chosen by the client and echoed in the response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub body: RequestBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestBody {
    /// First message on a connection: the protocol versions the client speaks.
    Hello {
        versions: Vec<u32>,
    },
    Create {
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_workspace_id"
        )]
        workspace: Option<WorkspaceId>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_tab_id")]
        tab: Option<TabId>,
    },
    List,
    Inspect {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    Attach {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    Detach {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    Stop {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    GrantAccess {
        #[serde(with = "session_id")]
        session: SessionId,
        actor: String,
        role: AccessRoleInfo,
    },
    RevokeAccess {
        #[serde(with = "session_id")]
        session: SessionId,
        grant_id: String,
    },
    ListAccess {
        #[serde(with = "session_id")]
        session: SessionId,
    },
}

/// Daemon to client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(flatten)]
    pub body: ResponseBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseBody {
    HelloOk {
        version: u32,
    },
    Created {
        info: SessionInfo,
    },
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    Info {
        info: SessionInfo,
    },
    Attached {
        info: SessionInfo,
    },
    Detached,
    /// The stop request was accepted; the session ends when its process does.
    Stopping {
        info: SessionInfo,
    },
    AccessGranted {
        grant: GrantInfo,
    },
    AccessRevoked {
        grant_id: String,
    },
    AccessList {
        grants: Vec<GrantInfo>,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// No common protocol version. The message lists what the daemon supports.
    UnsupportedVersion,
    /// A request other than `hello` arrived before the handshake.
    HandshakeRequired,
    InvalidRequest,
    FrameTooLarge,
    UnknownSession,
    PermissionDenied,
    /// The session's state does not allow the operation (for example attaching to a stopped session).
    InvalidState,
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessRoleInfo {
    Observer,
    Writer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantInfo {
    pub grant_id: String,
    #[serde(with = "session_id")]
    pub session: SessionId,
    pub actor: String,
    pub role: AccessRoleInfo,
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTopology {
    #[serde(with = "machine_id")]
    pub machine: MachineId,
    #[serde(with = "workspace_id")]
    pub workspace: WorkspaceId,
    #[serde(with = "tab_id")]
    pub tab: TabId,
    #[serde(with = "pane_id")]
    pub pane: PaneId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    #[serde(with = "session_id")]
    pub id: SessionId,
    pub owner: u32,
    pub state: StateInfo,
    pub attached_clients: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<SessionTopology>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StateInfo {
    Starting,
    Running,
    Stopping,
    Exited { status: ExitInfo },
    Terminated { status: ExitInfo },
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitInfo {
    Code(i32),
    Signal(i32),
}

impl From<ExitStatus> for ExitInfo {
    fn from(s: ExitStatus) -> Self {
        match s {
            ExitStatus::Code(c) => ExitInfo::Code(c),
            ExitStatus::Signal(n) => ExitInfo::Signal(n),
        }
    }
}

impl From<&State> for StateInfo {
    fn from(s: &State) -> Self {
        match s {
            State::Starting => StateInfo::Starting,
            State::Running => StateInfo::Running,
            State::Stopping => StateInfo::Stopping,
            State::Exited(x) => StateInfo::Exited {
                status: (*x).into(),
            },
            State::Terminated(x) => StateInfo::Terminated {
                status: (*x).into(),
            },
            State::Failed => StateInfo::Failed,
        }
    }
}
