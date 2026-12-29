//! External installations use separate identities and protocols (ADR-0023).
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const PAIR: &[u8] = b"poimen/client-pair/v1";
pub const ACCESS: &[u8] = b"poimen/client/v1";
/// Versions of the request format this build understands, in the version error.
pub const VERSIONS: &[u32] = &[1];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Right {
    Observe,
    Converse,
    Approve,
    TerminalRead,
    TerminalWrite,
    Git,
    Files,
    Admin,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum State {
    Pending,
    Active,
    Expired,
    Revoked,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Grant {
    pub host: String,
    pub id: Uuid,
    pub endpoint: String,
    pub workspace: String,
    pub rights: Vec<Right>,
    pub state: State,
    pub version: u64,
    pub expires_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Manage {
    Invite {
        endpoint: String,
        rights: Vec<Right>,
        verifier: String,
    },
    List,
    Revoke {
        id: Uuid,
    },
}

// External messages never carry a caller-supplied identity. No Debug on codes.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Pair {
        code: String,
    },
    Watch {
        workspace: String,
    },
    /// One v2 operation, checked against the grant's rights and workspace.
    Call {
        workspace: String,
        operation: serde_json::Value,
        timeout_ms: u64,
    },
    /// One terminal of the workspace. Once granted, the client opens one more
    /// stream on this connection, and it carries `crate::terminal` messages.
    Terminal {
        workspace: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Granted {
        grant: Grant,
    },
    Denied,
    Limited,
    /// The v2 reply, or its error, for a call.
    Result {
        result: Box<crate::v2::Reply>,
    },
    /// The request was not understood: the host lists what it speaks.
    Unsupported {
        versions: Vec<u32>,
    },
}

/// Only the private socketpair carries the authenticated endpoint to the daemon.
#[derive(Serialize, Deserialize)]
pub enum FromHelper {
    Ready(String),
    Ask {
        id: u64,
        endpoint: String,
        request: Request,
    },
    /// The connection with this id ended: its queued calls are dropped.
    Gone(u64),
}
#[derive(Serialize, Deserialize)]
pub enum ToHelper {
    Reply {
        id: u64,
        answer: Answer,
    },
    Disconnect(String),
    /// Where granted terminal streams go. The token stays between daemon and helper.
    Door {
        path: String,
        token: String,
    },
}
