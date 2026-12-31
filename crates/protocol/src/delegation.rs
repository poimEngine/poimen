//! Delegated remote agent execution protocol (`poimen/delegation/v1`) carried over a dedicated
//! authenticated stream in `poimen-net` between origin daemon A and destination daemon B.
//!
//! Security invariants:
//! - The requesting machine identity is NEVER read from the request body: destination B uses the
//!   cryptographically authenticated Ed25519 peer ID from `DoorHello.peer`.
//! - Destination B always validates its own local `peer_quotas` (`poimen mesh quota`) and local
//!   capacity before launching any session, refusing with `zero_quota` / `quota_sessions` /
//!   `quota_memory` / `capacity_wait` when unauthorized or full.
//! - Payloads and identifiers are strictly bounded.
use crate::v2::{artifacts::ArtifactChunk, context};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Dedicated ALPN for authenticated daemon-to-daemon remote delegation RPCs.
pub const ALPN: &str = "poimen/delegation/v1";
/// Default memory reservation requested when the caller omits `--memory-mib`.
pub const DEFAULT_REMOTE_MEMORY_MIB: u64 = 256;
/// Maximum UTF-8 output bytes returned in a single `Status` result payload (256 KiB).
pub const MAX_RESULT_PAYLOAD_BYTES: usize = 256 * 1024;
/// Maximum task prompt length (64 KiB).
pub const MAX_TASK_BYTES: usize = 64 * 1024;

/// Request sent from origin daemon A to destination daemon B over `poimen/delegation/v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DelegationRequest {
    LibraryV1 {
        request: Box<crate::library_mesh::PeerRequest>,
    },
    Capacity {
        version: u8,
        requirements: crate::capacity::Requirements,
    },
    CapacityLaunch {
        launch: LaunchId,
        workspace: String,
        name: String,
        task: String,
        memory_mib: u64,
        requirements: crate::capacity::Requirements,
    },
    /// Prepare without starting. A distinct wire name makes one-step peers fail closed
    /// in either direction. A permit is only valid on this same authenticated stream.
    #[serde(rename = "prepare_launch")]
    Launch {
        assignment_uid: Uuid,
        attempt_uid: Uuid,
        fence: u64,
        request_id: Uuid,
        workspace: String,
        name: String,
        role: String,
        task: String,
        memory_mib: u64,
        permission_ceiling: String,
        read_only: bool,
    },
    /// Distinct wire type. A legacy peer cannot start an uncontextualized task.
    LibraryContextLaunch {
        node: crate::library_mesh::NodeRef,
        scope: Box<context::Scope>,
        fence: u64,
        request_id: Uuid,
        name: String,
        permission_ceiling: String,
    },
    ContextLaunch {
        scope: Box<context::Scope>,
        fence: u64,
        request_id: Uuid,
        name: String,
        permission_ceiling: String,
    },
    ContextRead {
        scope: Box<context::Scope>,
        /// None requests the authorized manifest, including for cache hits.
        path: Option<String>,
        offset: u64,
    },
    /// A deferred path requires a fresh origin decision even on warm hits.
    /// None only revalidates retention, never authorizes content access.
    ContextCheck {
        scope: Box<context::Scope>,
        path: Option<String>,
    },
    ContextFetch {
        scope: Box<context::Scope>,
        path: String,
    },
    ContextRevoke {
        scope: Box<context::Scope>,
    },
    /// Query status (and finished result + SHA-256 evidence, if ready) of a delegated attempt on B.
    Status {
        assignment_uid: Uuid,
        attempt_uid: Uuid,
        fence: u64,
    },
    /// Stop a `cancel_pending` delegated attempt on B and release its local reservation.
    Cancel {
        assignment_uid: Uuid,
        attempt_uid: Uuid,
        fence: u64,
        reason: String,
    },
    /// Idempotently acknowledge receipt of a finished `Result` on B (`ack_result`).
    AckResult {
        result_uid: Uuid,
        attempt_uid: Uuid,
        fence: u64,
        sha256: String,
        request_id: Uuid,
    },
}

impl DelegationRequest {
    pub fn check(&self) -> Result<(), &'static str> {
        match self {
            Self::LibraryV1 { .. } => Ok(()),
            Self::Capacity {
                version,
                requirements,
            } => {
                if *version != crate::capacity::VERSION || !requirements.bounded() {
                    return Err("unsupported_capacity");
                }
                Ok(())
            }
            Self::CapacityLaunch {
                launch,
                workspace,
                name,
                task,
                memory_mib,
                requirements,
            } => {
                if !requirements.bounded()
                    || launch.fence == 0
                    || *memory_mib == 0
                    || *memory_mib > 16 * 1024 * 1024
                    || workspace.len() > 64
                    || workspace.trim().is_empty()
                    || name.len() > 64
                    || name.trim().is_empty()
                    || task.len() > MAX_TASK_BYTES
                    || task.trim().is_empty()
                {
                    return Err("invalid_request");
                }
                Ok(())
            }
            Self::Launch {
                fence,
                workspace,
                name,
                role,
                task,
                memory_mib,
                permission_ceiling,
                ..
            } => {
                if *fence == 0
                    || *memory_mib == 0
                    || workspace.trim().is_empty()
                    || workspace.len() > 64
                    || name.trim().is_empty()
                    || name.len() > 64
                    || role.trim().is_empty()
                    || role.len() > 64
                    || task.trim().is_empty()
                    || task.len() > MAX_TASK_BYTES
                    || permission_ceiling.trim().is_empty()
                {
                    return Err("invalid_request");
                }
                Ok(())
            }
            Self::LibraryContextLaunch { node, .. }
                if node.scope.key().is_err()
                    || !crate::library_mesh::revision_id(&node.revision)
                    || !crate::library_mesh::valid_name(&node.node) =>
            {
                Err("invalid_request")
            }
            Self::LibraryContextLaunch {
                scope, fence, name, ..
            }
            | Self::ContextLaunch {
                scope, fence, name, ..
            } => {
                if scope.version != context::VERSION {
                    return Err("context_incompatible");
                }
                if *fence == 0 || name.is_empty() || name.len() > 64 {
                    return Err("invalid_request");
                }
                Ok(())
            }
            Self::ContextRead { scope, .. }
            | Self::ContextCheck { scope, .. }
            | Self::ContextFetch { scope, .. }
            | Self::ContextRevoke { scope } => (scope.version == context::VERSION)
                .then_some(())
                .ok_or("context_incompatible"),
            Self::Status { fence, .. } => {
                if *fence == 0 {
                    return Err("invalid_request");
                }
                Ok(())
            }
            Self::Cancel { fence, reason, .. } => {
                if *fence == 0 || reason.len() > 512 {
                    return Err("invalid_request");
                }
                Ok(())
            }
            Self::AckResult { fence, sha256, .. } => {
                if *fence == 0
                    || sha256.len() != 64
                    || !sha256.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err("invalid_request");
                }
                Ok(())
            }
        }
    }
}

/// Identity of one launch and its durable commit_start receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchId {
    pub assignment_uid: Uuid,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub request_id: Uuid,
}

/// Sent only after the origin has committed. Never accepted as a standalone RPC.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartPermit {
    pub committed: LaunchId,
}

/// Reply returned by destination daemon B over `poimen/delegation/v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DelegationReply {
    LibraryV1 {
        answer: Box<crate::library_mesh::Answer>,
    },
    Capacity {
        report: crate::capacity::CapacityReport,
    },
    ContextManifest {
        manifest: Box<context::Manifest>,
    },
    ContextBlock {
        chunk: ArtifactChunk,
    },
    ContextDone,
    Prepared {
        launch: LaunchId,
    },
    Launched {
        assignment_uid: Uuid,
        attempt_uid: Uuid,
        fence: u64,
        session_id: String,
        pane_id: Option<String>,
        workspace: String,
    },
    Status {
        assignment_uid: Uuid,
        attempt_uid: Uuid,
        fence: u64,
        state: String,
        session_id: Option<String>,
        result_uid: Option<Uuid>,
        result_sha256: Option<String>,
        result_payload: Option<String>,
    },
    /// An older peer could return `stopped: true` without confirming termination.
    #[serde(rename = "stop_confirmed")]
    Cancelled {
        assignment_uid: Uuid,
        attempt_uid: Uuid,
        fence: u64,
        stopped: bool,
    },
    ResultAcked {
        result_uid: Uuid,
        attempt_uid: Uuid,
        fence: u64,
        sha256: String,
        resource_version: u64,
    },
    Refused {
        code: String,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpn_is_stable_and_bounds_reject_zero_fence_or_bad_digest() {
        assert_eq!(ALPN, "poimen/delegation/v1");
        let bad = DelegationRequest::AckResult {
            result_uid: Uuid::from_u128(1),
            attempt_uid: Uuid::from_u128(2),
            fence: 0,
            sha256: "abc".into(),
            request_id: Uuid::from_u128(3),
        };
        assert!(bad.check().is_err());
    }
}
