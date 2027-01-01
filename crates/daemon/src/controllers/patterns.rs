//! Compile portable graphs and reserve one ready node per observed Run version.
//! This module never executes user commands. Only an authorized local worker
//! may turn a newly committed attempt into a launch after checking admission.
use crate::{Receipt, ResourceCommand, ResourceError, Store};
use poimen_config::Config;
use poimen_domain::{
    bus::{Requirement, validate_request_id},
    flow::Flow,
    lifecycle::{Action, Body, Command, Dependency, Evidence, Execution, Fault, Node, Phase, Plan},
    topology::{MachineId, WorkspaceId},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Frozen {
    revision: String,
    pub(crate) flow: Flow,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_revision: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) backlog_task: Option<Uuid>,
}

impl Frozen {
    pub(crate) fn verify(&self) -> Result<(), ResourceError> {
        let invalid = || ResourceError::Lifecycle(Fault::InvalidGraph);
        self.flow
            .require_supported_version(poimen_domain::flow::VERSION_V2)
            .map_err(|_| invalid())?;
        let saved = self.flow.to_json().map_err(|_| invalid())?;
        if self.revision != format!("sha256:{:x}", Sha256::digest(saved)) {
            return Err(invalid());
        }
        Ok(())
    }

    fn new(mut flow: Flow) -> Result<Self, String> {
        flow.topics.sort_by(|a, b| a.name.cmp(&b.name));
        flow.nodes.sort_by(|a, b| a.id.cmp(&b.id));
        for node in &mut flow.nodes {
            node.inputs.sort();
            node.publishes.sort();
            node.consumes.sort();
            node.position = None;
        }
        flow.edges.sort();
        let data = flow.to_json()?;
        // Reserve room for the watch envelope and resource metadata.
        if data.len() > poimen_protocol::MAX_FRAME_LEN - 4096 {
            return Err("compiled pattern exceeds the local resource budget".into());
        }
        Ok(Self {
            revision: format!("sha256:{:x}", Sha256::digest(data)),
            flow,
            source_revision: None,
            backlog_task: None,
        })
    }
}

/// Read-only after compilation. The persisted graph contains role names,
/// never local role definitions, credentials, or provider commands.
#[derive(Clone, Debug, Serialize)]
pub struct CompiledPattern {
    frozen: Frozen,
    plan: Plan,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) launch: Option<LaunchProfile>,
}

/// Private operator consent. A library registration or ordinary Apply has no
/// launch profile and can never be picked up by the process controller.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct LaunchProfile {
    pub cwd: String,
    pub fingerprint: String,
}

pub fn result_hash(payload: &str) -> String {
    format!("{:x}", Sha256::digest(payload.as_bytes()))
}

impl CompiledPattern {
    pub fn compile(
        mut flow: Flow,
        config: &Config,
        revision: &str,
        goal: &str,
    ) -> Result<Self, String> {
        flow.require_supported_version(poimen_domain::flow::VERSION_V2)?;
        validate_request_id(revision).map_err(|_| "invalid input revision")?;
        // Task projection includes the goal twice, in its name and body.
        let goal_bytes = serde_json::to_vec(goal).map_err(|e| e.to_string())?.len();
        if goal_bytes > (poimen_protocol::MAX_FRAME_LEN - 4096) / 2 {
            return Err("goal exceeds the local resource budget".into());
        }
        flow.validate()?;
        config.flow.bound_attempts(&mut flow, false);
        let frozen = Frozen::new(flow)?;
        if let Some(err) = poimen_config::patterns::validate_flow_with_config(&frozen.flow, config)
            .into_iter()
            .find(poimen_domain::flow::Diagnostic::is_error)
        {
            return Err(err.message);
        }
        let mut ids = BTreeMap::new();
        let mut nodes = Vec::new();
        for n in &frozen.flow.nodes {
            let role = config
                .roles
                .get(&n.role)
                .ok_or_else(|| format!("unknown role {} on node {}", n.role, n.id))?;
            if let Some(declared) = n.max_permission_ceiling.as_deref()
                && let Some(ceiling) = poimen_config::PermissionCeiling::parse_str(declared)
                && n.requires.is_none()
                && role.ceiling() > ceiling
            {
                return Err(format!(
                    "node {} assigns role {} ({}) exceeding max_permission_ceiling {}",
                    n.id,
                    role.name,
                    role.ceiling().as_str(),
                    ceiling.as_str()
                ));
            }
            let output = Requirement {
                format: &n.output,
                input_revision: revision,
            };
            if !output.valid() {
                return Err(format!(
                    "unsupported evidence format {} on node {}",
                    n.output, n.id
                ));
            }
            let uid = Uuid::now_v7();
            ids.insert(n.id.as_str(), uid);
            nodes.push(Node {
                uid,
                name: n.id.clone(),
                format: n.output.clone(),
            });
        }
        let dependencies = frozen
            .flow
            .edges
            .iter()
            .map(|edge| Dependency {
                uid: Uuid::now_v7(),
                node_uid: ids[edge.to.as_str()],
                requires: ids[edge.from.as_str()],
            })
            .collect();
        let plan = Plan {
            task_uid: Uuid::now_v7(),
            run_uid: Uuid::now_v7(),
            goal: goal.into(),
            input_revision: revision.into(),
            nodes,
            dependencies,
        };
        Execution::create(plan.clone()).map_err(|e| format!("invalid execution plan: {e:?}"))?;
        Ok(Self {
            frozen,
            plan,
            launch: None,
        })
    }

    pub(crate) fn enable(&mut self, uid: Uuid, profile: LaunchProfile) {
        self.plan.run_uid = uid;
        self.launch = Some(profile);
    }

    pub(crate) fn pin_source(&mut self, revision: Uuid) {
        self.frozen.source_revision = Some(revision);
    }
    pub(crate) fn pin_backlog_task(&mut self, id: Option<Uuid>) {
        self.frozen.backlog_task = id;
    }
    pub(crate) fn backlog_task(&self) -> Option<Uuid> {
        self.frozen.backlog_task
    }
    pub(crate) fn source_revision(&self) -> Option<Uuid> {
        self.frozen.source_revision
    }

    pub fn revision(&self) -> &str {
        &self.frozen.revision
    }
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub(crate) fn into_parts(self) -> (Plan, Frozen) {
        (self.plan, self.frozen)
    }
}

/// Callers must reconcile an existing attempt by UID. Neither a lost reply
/// nor a restart grants permission to repeat a launch.
#[derive(Debug)]
pub enum Decision {
    Start {
        receipt: Receipt,
        node_uid: Uuid,
        attempt_uid: Uuid,
        role: String,
        inputs: BTreeMap<String, Evidence>,
    },
    Reconcile(Vec<Uuid>),
    Paused {
        phase: Phase,
        reason: String,
    },
    Exhausted {
        node: String,
        attempts: u32,
        max_attempts: u32,
    },
    ReadyToFinish,
}

/// Called after an authorized List or Watch observation. The writer checks
/// the same version again when publishing the intent. No external I/O occurs
/// inside the transaction. A stale observation cannot reserve a second attempt.
pub fn claim_ready(
    store: &mut Store,
    owner: &MachineId,
    workspace: WorkspaceId,
    run_uid: Uuid,
    version: u64,
) -> Result<Decision, ResourceError> {
    let (run, frozen) = store.pattern_state(owner, workspace, run_uid, version)?;
    let invalid = || ResourceError::Lifecycle(Fault::InvalidGraph);
    let status = run.records.get(&run_uid).ok_or_else(invalid)?;
    if status.phase != Phase::Working {
        return Ok(Decision::Paused {
            phase: status.phase,
            reason: status.reason.clone(),
        });
    }
    let mut nodes = BTreeMap::new();
    let mut active = Vec::new();
    let mut results = BTreeMap::new();
    for (&uid, row) in &run.records {
        match &row.body {
            Body::Node(n) => {
                nodes.insert(n.name.as_str(), (uid, row.phase));
            }
            Body::Attempt { .. } if row.phase == Phase::Working => {
                active.push(uid);
            }
            Body::Result(e) if row.phase == Phase::Retained => {
                results.insert(e.node_uid, e);
            }
            _ => {}
        }
    }
    for node in &frozen.flow.nodes {
        let &(node_uid, phase) = nodes.get(node.id.as_str()).ok_or_else(invalid)?;
        if phase != Phase::Ready {
            continue;
        }
        let used = store.node_attempt_count(run_uid, node_uid)?;
        let max_attempts = frozen.flow.effective_max_attempts(node);
        if used >= max_attempts {
            return Ok(Decision::Exhausted {
                node: node.id.clone(),
                attempts: used,
                max_attempts,
            });
        }
        let mut inputs = BTreeMap::new();
        for edge in frozen.flow.edges.iter().filter(|e| e.to == node.id) {
            let (producer, _) = nodes.get(edge.from.as_str()).ok_or_else(invalid)?;
            let evidence = results
                .get(producer)
                .ok_or(ResourceError::Lifecycle(Fault::MissingEvidence))?;
            inputs.insert(edge.input.clone(), (*evidence).clone());
        }
        let attempt_uid = Uuid::now_v7();
        let command = Command::Advance {
            run_uid,
            expected_version: version,
            action: Action::Start {
                node_uid,
                attempt_uid,
            },
        };
        let receipt = store.commit_resource(
            "pattern-controller",
            Uuid::now_v7(),
            owner,
            ResourceCommand::Execution {
                workspace: workspace.to_string(),
                command,
            },
            None,
        )?;
        return Ok(Decision::Start {
            receipt,
            node_uid,
            attempt_uid,
            role: node.role.clone(),
            inputs,
        });
    }
    if !active.is_empty() {
        return Ok(Decision::Reconcile(active));
    }
    if nodes.values().all(|(_, p)| *p == Phase::Done) {
        return Ok(Decision::ReadyToFinish);
    }
    Err(ResourceError::Lifecycle(Fault::MissingEvidence))
}
