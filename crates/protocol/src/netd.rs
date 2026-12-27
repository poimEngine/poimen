//! What the daemon and the network helper `poimen-net` say to each other on the socket pair the
//! daemon opens when it starts the helper. The helper holds the network (iroh, relays, membership)
//! so the `poimen` binary the daemon, the holders and the clients run does not carry it; the daemon
//! keeps the data and the authority. Frames are the usual length-prefixed JSON (`crate::frame`).
use crate::v2;
use crate::{RequestBody, ResponseBody};
use serde::{Deserialize, Serialize};

/// The daemon's door for terminals that peers watch: a Unix socket only this user can open, and a
/// secret that exists only in the memory of the daemon and of the helper it started. Another
/// process of the same user (an agent in a pane, say) can find the socket but not the secret, so it
/// cannot present itself as a peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoorConfig {
    pub path: String,
    pub token: String,
}

/// The first frame the helper sends on the door for each terminal a peer opens; after it the
/// stream is `crate::terminal` messages, in both directions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoorHello {
    pub token: String,
    /// The machine on the other end, as the transport authenticated it.
    pub peer: String,
    /// What the stream is for. Absent means a terminal, as before.
    #[serde(default, skip_serializing_if = "DoorKind::is_terminal")]
    pub kind: DoorKind,
}

/// The conversation a door connection carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoorKind {
    /// `crate::terminal` messages.
    #[default]
    Terminal,
    /// `crate::ssh`: `open`, its answer, then [`crate::ssh::Chunk`]s.
    Ssh,
    /// `crate::delegation`: authenticated daemon-to-daemon remote delegation RPCs.
    Delegation,
}

impl DoorKind {
    fn is_terminal(&self) -> bool {
        *self == DoorKind::Terminal
    }
}

/// The first frame a local client sends on the helper's client door. The ticket names the machine;
/// it works once and for a short time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientHello {
    pub ticket: String,
    /// Which protocol to open to the machine. Absent means a terminal, as before.
    #[serde(default, skip_serializing_if = "DoorKind::is_terminal")]
    pub kind: DoorKind,
}

/// What the helper needs to start. Paths are the daemon's private state directory; nothing here is
/// a secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetdConfig {
    /// The machine's secret key, created with mode 0600 on first use.
    pub key_path: String,
    /// Where the helper keeps the network this machine belongs to.
    pub state_path: String,
    pub relays: Vec<String>,
    /// A PEM file with the authority of a relay of the user's own, trusted for relays besides the
    /// usual ones (`[mesh] relay_ca`). Absent: only the usual ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_ca: Option<String>,
    /// Machines allowed to connect from the start: the configuration's list and the holders of a grant.
    pub allowed: Vec<String>,
    /// Fixed UDP port, for a firewall rule or a test.
    pub port: Option<u16>,
    /// Specific local IPv4/IPv6 address to bind (for example a WireGuard `wg0` IP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
    /// Explicit direct `IP:port` endpoints advertised in invitations and route announcements.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advertise: Vec<String>,
    /// Seconds between announcements (60 when unset). Tests make it shorter.
    pub announce_secs: Option<u64>,
    /// Where the daemon serves terminals that peers watch. None: terminals are not served.
    #[serde(default)]
    pub door: Option<DoorConfig>,
    /// A socket the helper opens (mode 0600) for local clients that want a terminal on another
    /// machine. A client starts with a ticket the daemon gave it (`ClientHello`).
    #[serde(default)]
    pub client_door: Option<String>,
}

/// Daemon to helper.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToNetd {
    /// The first message.
    Start { config: NetdConfig },
    /// An operator request (`Mesh*`). The helper answers with `Reply` and the same `id`.
    Call { id: u64, request: RequestBody },
    /// Admit this machine to connect (it was granted access).
    Allow { peer: String },
    /// Stop admitting this machine and close its connection (its last grant was withdrawn).
    Revoke { peer: String },
    /// How loaded this machine is, for the heartbeat. Pushed every few seconds.
    Sample {
        sessions: u32,
        mem_total_mib: u64,
        mem_available_mib: u64,
    },
    /// The daemon's answer to a `Serve`.
    Served { id: u64, reply: v2::Reply },
    /// A one-use ticket the daemon handed to a local client that wants a terminal on `peer`.
    Ticket { ticket: String, peer: String },
}

/// Helper to daemon.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromNetd {
    /// The link is up: this machine's id and the sockets it listens on.
    Ready { id: String, listen: Vec<String> },
    /// The helper could not start; it exits right after.
    Failed { reason: String },
    /// The answer to a `Call`.
    Reply { id: u64, body: ResponseBody },
    /// A machine asks to read something and has an agreement for it. The daemon answers from its
    /// store under that machine's grant, with `Served`.
    Serve {
        id: u64,
        peer: String,
        request: v2::Request,
    },
    /// Two different authority-signed membership lists were observed for the same epoch (A25/P27).
    /// The daemon must block new remote grants until the conflict is resolved.
    MembershipConflict { epoch: u64 },
}
