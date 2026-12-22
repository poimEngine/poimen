//! Pure resource transitions. The daemon supplies UUIDv7 identities and UTC milliseconds.
use crate::topology::{MachineId, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use uuid::{Uuid, Variant};

pub type Spec = Map<String, Value>;

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionValue {
    True,
    False,
    Unknown,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    #[serde(rename = "type")]
    pub kind: String,
    pub value: ConditionValue,
    pub reason: String,
    pub last_transition_at: i64,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub phase: String,
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    pub reason: String,
    pub updated_at: i64,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub api_version: String,
    pub kind: String,
    pub uid: Uuid,
    pub owner_machine: String,
    pub workspace: String,
    pub name: String,
    pub spec: Spec,
    pub status: Status,
    pub generation: u64,
    pub resource_version: u64,
    pub deletion_timestamp: Option<i64>,
    pub finalizers: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Mutation {
    ReplaceSpec(Spec),
    Observe(Status),
    AddFinalizer(String),
    RemoveFinalizer(String),
    RequestDeletion,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Invalid,
    WrongOwner,
    Conflict,
    Deleting,
    CleanupRequired,
    VersionExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Unchanged,
    Modified,
    Deleted,
}

fn next(n: u64) -> Result<u64, Rejection> {
    if n >= i64::MAX as u64 {
        Err(Rejection::VersionExhausted)
    } else {
        Ok(n + 1)
    }
}

impl Resource {
    pub fn new(
        uid: Uuid,
        kind: String,
        owner: MachineId,
        workspace: WorkspaceId,
        name: String,
        spec: Spec,
        now: i64,
    ) -> Result<Self, Rejection> {
        if uid.get_version_num() != 7
            || uid.get_variant() != Variant::RFC4122
            || kind.trim().is_empty()
            || name.trim().is_empty()
            || now < 0
        {
            return Err(Rejection::Invalid);
        }
        Ok(Self {
            api_version: "v2".into(),
            uid,
            kind,
            owner_machine: owner.to_string(),
            workspace: workspace.to_string(),
            name,
            spec,
            generation: 1,
            resource_version: 1,
            status: Status {
                phase: "pending".into(),
                observed_generation: 0,
                conditions: vec![],
                reason: "created".into(),
                updated_at: now,
            },
            deletion_timestamp: None,
            finalizers: BTreeSet::new(),
        })
    }

    /// The caller obtains the authority from the authenticated context, never the spec.
    pub fn transition(
        &self,
        owner: &MachineId,
        expected: u64,
        change: Mutation,
        now: i64,
    ) -> Result<(Self, Transition), Rejection> {
        if self.owner_machine != owner.as_str() {
            return Err(Rejection::WrongOwner);
        }
        if self.resource_version != expected {
            return Err(Rejection::Conflict);
        }
        if now < 0 {
            return Err(Rejection::Invalid);
        }
        let mut row = self.clone();
        let mut operation = Transition::Modified;
        match change {
            Mutation::ReplaceSpec(spec) => {
                if self.deletion_timestamp.is_some() {
                    return Err(Rejection::Deleting);
                }
                if spec != self.spec {
                    row.spec = spec;
                    row.generation = next(self.generation)?;
                }
            }
            Mutation::Observe(status) => {
                let mut types = BTreeSet::new();
                if status.observed_generation != self.generation
                    || status.phase.trim().is_empty()
                    || status.updated_at < 0
                    || status.conditions.iter().any(|c| {
                        c.kind.trim().is_empty()
                            || !types.insert(&c.kind)
                            || c.last_transition_at < 0
                            || c.last_transition_at > status.updated_at
                    })
                {
                    return Err(Rejection::Invalid);
                }
                row.status = status;
            }
            Mutation::AddFinalizer(key) => {
                if self.deletion_timestamp.is_some() {
                    return Err(Rejection::Deleting);
                }
                if key.trim().is_empty() {
                    return Err(Rejection::Invalid);
                }
                row.finalizers.insert(key);
            }
            Mutation::RemoveFinalizer(key) => {
                row.finalizers.remove(&key);
            }
            Mutation::RequestDeletion => {
                row.deletion_timestamp.get_or_insert(now);
            }
            Mutation::Delete => {
                if self.deletion_timestamp.is_none() || !self.finalizers.is_empty() {
                    return Err(Rejection::CleanupRequired);
                }
                operation = Transition::Deleted;
            }
        }
        if operation != Transition::Deleted && row == *self {
            return Ok((row, Transition::Unchanged));
        }
        row.resource_version = next(self.resource_version)?;
        Ok((row, operation))
    }
}
