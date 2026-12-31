//! Public Rust SDK for Poimen clients (CLI, TUI, desktop, external tools) and external resource
//! governors such as `poimen-lowmem` (#44, #59, #60).
//!
//! Local clients use `poimen-local` to authenticate the Unix socket. The SDK has no private, GUI or PTY dependencies.

pub use poimen_local::history;
pub mod capacity;
pub mod client;
pub mod control;
pub mod files;
pub mod git;
pub mod library;
pub mod library_mesh;
pub mod pulls;
pub use control::{ControlClient, ControlError};
pub mod output;
pub mod policy;
pub mod remote;
pub use output::{OutputMatch, OutputReader};
pub use remote::{InterventionMode, RemoteInterventionView};
pub mod watch;
pub mod work;

pub use client::{PoimenClient, SdkError};
pub use poimen_domain::placement;
pub use poimen_domain::session::SessionId;
pub use poimen_domain::topology::{MachineId, PaneId, TabId, WorkspaceId};
pub use poimen_protocol::{
    AgentMessageInfo, ErrorCode, MessageKindInfo, SUPPORTED_VERSIONS, SessionInfo, SessionTopology,
    StateInfo, TopologyEntry, WaitInfo, WaitStatusInfo,
};
pub use policy::{
    AdmissionDecision, AdmissionQueue, AdmissionRequest, CapacityRequest, CleanupCapability,
    CleanupReport, CommunityGovernor, HostMemorySnapshot, ReclaimAction, ResourceGovernor,
    ResourceRole, SessionResourceSnapshot, WorkloadClass,
};
pub mod validation;
pub use validation::{
    ScheduledWork, ValidationHeadroom, ValidationInput, ValidationJob, ValidationLimits,
    ValidationMode, ValidationPlan, ValidationProfile, ValidationQueueReason, ValidationReason,
    ValidationStop, plan_validation,
};
