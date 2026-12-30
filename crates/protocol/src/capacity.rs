//! Caller-scoped placement v1. No host totals, process names or provider inventory on the wire.
use crate::delegation::LaunchId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const VERSION: u8 = 1;
pub const MAX_PEERS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requirements {
    pub provider: String,
    pub role: String,
    pub cpu_millis: Option<u32>,
    pub disk_bytes: Option<u64>,
    pub gpu: bool,
}

impl Requirements {
    pub fn bounded(&self) -> bool {
        [&self.provider, &self.role].iter().all(|v| {
            !v.is_empty()
                && v.len() <= 64
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityReport {
    pub version: u8,
    pub usable_bytes: Option<u64>,
    pub slots: u32,
    pub active_sessions: u32,
    pub age_ms: Option<u64>,
    pub provider: Option<bool>,
    pub cpu: Option<bool>,
    pub disk: Option<bool>,
    pub gpu: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    pub name: String,
    pub policy: String,
    pub requirements: Requirements,
    pub memory_mib: u64,
    pub duration_secs: u64,
    pub priority: u8,
    pub prompt: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaskAction {
    Preview { spec: TaskSpec },
    Submit { request_id: Uuid, spec: TaskSpec },
    Show { request_id: Uuid },
    Cancel { request_id: Uuid },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub machine: String,
    pub report: Option<CapacityReport>,
    pub margin_bytes: Option<i64>,
    pub exclusion: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementDecision {
    pub demand_bytes: u64,
    pub pressure: Option<bool>,
    pub selected: Option<String>,
    pub candidates: Vec<Candidate>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Waiting,
    ApprovalRequired,
    Denied,
    Reserved,
    Reconciling,
    Running,
    CancelPending,
    Cancelled,
    Finished,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityTask {
    pub workspace: String,
    pub request_id: Uuid,
    pub name: String,
    pub created_ms: i64,
    pub priority: u8,
    pub state: TaskState,
    pub transitions: Vec<TaskState>,
    pub reason: String,
    pub decision: PlacementDecision,
    pub launch: Option<LaunchId>,
    pub session: Option<String>,
    pub result_uid: Option<Uuid>,
}
