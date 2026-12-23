//! Common protocol between machines (P11, #153): negotiate a version, the allowed operations and a
//! frame limit before anything else is accepted. Independent of the transport (iroh, WireGuard,
//! SSH): it only defines messages and the decision, never touches a socket.
//!
//! Safety rules the negotiation enforces:
//! - The operations a peer may use are decided locally from [`PEER_CAPABILITIES`], never from what
//!   the peer asks for. Asking for more is reported in `ignored`, and nothing extra is enabled.
//! - [`PEER_CAPABILITIES`] holds read-only observation only: the first connection cannot mutate.
//!   The holder protocol (`crate::holder`) is never part of it, so it is never announced.
//! - A peer that shares no version, offers a frame limit that is too small, or sends a malformed
//!   offer is refused with a reason it can act on.
use crate::v2;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Protocol versions this build speaks between machines.
pub const PEER_VERSIONS: &[u32] = &[1];
/// Operations offered to a remote peer. Read-only on purpose (M2: the first connection observes).
pub const PEER_CAPABILITIES: &[&str] = &["list_resources", "get_resource", "watch", "cancel_watch"];
/// Largest frame between machines: the local frame budget.
pub const MAX_PEER_FRAME: u32 = 64 * 1024;
/// Below this a peer cannot carry even a page of resources.
pub const MIN_PEER_FRAME: u32 = 1024;
const MAX_VERSIONS: usize = 16;
const MAX_CAPABILITIES: usize = 64;
const MAX_NAME: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub versions: Vec<u32>,
    pub capabilities: Vec<String>,
    /// Largest frame this side accepts, in bytes.
    pub max_frame: u32,
}

impl Offer {
    /// What this build offers to any peer.
    pub fn local() -> Self {
        Self {
            versions: PEER_VERSIONS.to_vec(),
            capabilities: PEER_CAPABILITIES.iter().map(|c| c.to_string()).collect(),
            max_frame: MAX_PEER_FRAME,
        }
    }

    fn check(&self) -> Result<(), Rejection> {
        let bad = |s: &String| {
            s.is_empty()
                || s.len() > MAX_NAME
                || !s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        };
        if self.versions.is_empty() || self.versions.len() > MAX_VERSIONS {
            return Err(Rejection::Malformed {
                detail: "versions must hold 1 to 16 entries".into(),
            });
        }
        if self.capabilities.len() > MAX_CAPABILITIES || self.capabilities.iter().any(bad) {
            return Err(Rejection::Malformed {
                detail:
                    "capabilities must be at most 64 names of lowercase letters and underscores"
                        .into(),
            });
        }
        Ok(())
    }
}

/// What both sides agreed. Only this decides what a peer may do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Agreement {
    pub version: u32,
    /// Enabled operations: offered by both and allowed locally.
    pub capabilities: Vec<String>,
    /// Offered by the peer but not enabled here. Diagnostic only.
    pub ignored: Vec<String>,
    pub max_frame: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Rejection {
    NoCommonVersion {
        local: Vec<u32>,
        remote: Vec<u32>,
    },
    FrameLimitTooSmall {
        remote: u32,
        minimum: u32,
    },
    /// The peer shares no operation this machine allows, so there is nothing to enable.
    NoCommonCapabilities {
        ignored: Vec<String>,
    },
    Malformed {
        detail: String,
    },
    /// A message arrived before the agreement, or an operation outside it.
    NotAllowed {
        capability: String,
    },
    /// A join was refused. The reason is for the operator, not a code to branch on.
    Join {
        detail: String,
    },
}

/// Decide what a remote `Offer` gets. `local` is normally [`Offer::local`].
pub fn negotiate(local: &Offer, remote: &Offer) -> Result<Agreement, Rejection> {
    remote.check()?;
    let version = local
        .versions
        .iter()
        .filter(|v| remote.versions.contains(v))
        .copied()
        .max()
        .ok_or_else(|| Rejection::NoCommonVersion {
            local: local.versions.clone(),
            remote: remote.versions.clone(),
        })?;
    let max_frame = local.max_frame.min(remote.max_frame).min(MAX_PEER_FRAME);
    if max_frame < MIN_PEER_FRAME {
        return Err(Rejection::FrameLimitTooSmall {
            remote: remote.max_frame,
            minimum: MIN_PEER_FRAME,
        });
    }
    let mine: BTreeSet<&str> = local.capabilities.iter().map(String::as_str).collect();
    let allowed: BTreeSet<&str> = PEER_CAPABILITIES.iter().copied().collect();
    let theirs: BTreeSet<&str> = remote.capabilities.iter().map(String::as_str).collect();
    let capabilities: Vec<String> = theirs
        .iter()
        .filter(|c| mine.contains(*c) && allowed.contains(*c))
        .map(|c| c.to_string())
        .collect();
    let ignored: Vec<String> = theirs
        .iter()
        .filter(|c| !capabilities.iter().any(|e| e == **c))
        .map(|c| c.to_string())
        .collect();
    if capabilities.is_empty() {
        return Err(Rejection::NoCommonCapabilities { ignored });
    }
    Ok(Agreement {
        version,
        capabilities,
        ignored,
        max_frame,
    })
}

impl Agreement {
    /// Check one request against the agreement before anything runs it.
    pub fn gate(&self, operation: &v2::Operation) -> Result<(), Rejection> {
        let capability = operation.capability();
        if self.capabilities.iter().any(|c| c == capability) {
            Ok(())
        } else {
            Err(Rejection::NotAllowed {
                capability: capability.to_string(),
            })
        }
    }
}

/// One message between machines. Frames are JSON, at most [`MAX_PEER_FRAME`] bytes.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerMessage {
    Hello {
        offer: Offer,
    },
    Accepted {
        agreement: Agreement,
    },
    Rejected {
        rejection: Rejection,
    },
    Request {
        request: v2::Request,
    },
    Response {
        response: v2::Response,
    },
    /// A machine invited to a network asks to join. `token` is the invitation's secret.
    Join {
        token: String,
        member: String,
    },
    /// The authority's answer to a join: the signed list that now includes the member.
    Joined {
        payload: String,
        signature: String,
    },
    /// A signed membership list, pushed to a peer. Only the signature matters, not the sender.
    Membership {
        payload: String,
        signature: String,
    },
    /// Where the sender can be reached now: its relays (`https://` URLs) and socket addresses. A
    /// machine that changes relay says so, and its peers use the new route to find it.
    Route {
        relays: Vec<String>,
        addresses: Vec<String>,
    },
    /// A heartbeat: the sender is alive and this is how loaded it is. Metadata only, never output
    /// or file names (A25: a peer is observed without reading its terminals).
    /// The authority holds a request to join with an open invitation until a person approves it.
    /// `code` is the pairing code, for the person at the joining machine to compare.
    Pending {
        code: String,
    },
    Signal {
        sessions: u32,
        mem_total_mib: u64,
        mem_available_mib: u64,
    },
}
