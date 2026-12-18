//! Public Rust SDK for Poimen clients (CLI, TUI, desktop, external tools) and external resource
//! governors such as `poimen-lowmem` (#44, #59, #60).
//!
//! This crate depends only on `poimen-domain` and `poimen-protocol` — never on private packages,
//! GUI libraries, or OS/PTY internals.

pub mod client;
pub mod policy;

pub use client::{PoimenClient, SdkError};
pub use poimen_domain::session::SessionId;
pub use poimen_domain::topology::{MachineId, PaneId, TabId, WorkspaceId};
pub use poimen_protocol::{
    AgentMessageInfo, ErrorCode, MessageKindInfo, SUPPORTED_VERSIONS, SessionInfo, SessionTopology,
    StateInfo, WaitInfo, WaitStatusInfo,
};
pub use policy::{
    AdmissionDecision, AdmissionRequest, CleanupCapability, CleanupReport, CommunityGovernor,
    HostMemorySnapshot, ReclaimAction, ResourceGovernor, ResourceRole, SessionResourceSnapshot,
};
