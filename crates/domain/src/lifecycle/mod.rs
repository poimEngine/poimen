//! Local execution decisions. Only the daemon persists these records, checks
//! ownership and versions, and acknowledges actual process termination.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::{Uuid, Variant};

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub task_uid: Uuid,
    pub run_uid: Uuid,
    pub goal: String,
    pub input_revision: String,
    pub nodes: Vec<Node>,
    pub dependencies: Vec<Dependency>,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub uid: Uuid,
    pub name: String,
    pub format: String,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
    pub uid: Uuid,
    pub node_uid: Uuid,
    pub requires: Uuid,
}

/// References only. A trusted controller verifies the producer and artifact
/// contents before submitting evidence for the current attempt.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Evidence {
    pub uid: Uuid,
    pub task_uid: Uuid,
    pub node_uid: Uuid,
    pub attempt_uid: Uuid,
    pub input_revision: String,
    pub format: String,
    pub artifact_ref: String,
}

#[derive(Clone, Debug, Serialize)]
pub enum Command {
    Create(Plan),
    Advance {
        run_uid: Uuid,
        expected_version: u64,
        action: Action,
    },
}

#[derive(Clone, Debug, Serialize)]
pub enum Action {
    Begin,
    Wait(WaitFor),
    Resume,
    Start {
        node_uid: Uuid,
        attempt_uid: Uuid,
    },
    /// Reserve a follow-up question before dispatch. The caller supplies
    /// a reference to the unresolved evidence, never its raw contents.
    Consult {
        uid: Uuid,
        attempt_uid: Uuid,
        evidence_ref: String,
    },
    /// Text is persisted privately, only the reference enters the projection.
    Ask {
        uid: Uuid,
        attempt_uid: Uuid,
        text: String,
    },
    Answer {
        question_uid: Uuid,
        text: String,
    },
    /// The attempt exited unsuccessfully. A retry requires a fresh UID.
    AttemptFailed {
        attempt_uid: Uuid,
    },
    /// The producer has exited and its verified output is available.
    Accept(Evidence),
    Finish,
    Fail,
    Cancel,
    StopConfirmed {
        attempt_uid: Uuid,
    },
    ReleaseArtifact {
        result_uid: Uuid,
    },
    Purge,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub enum WaitFor {
    Evidence,
    Operator,
    Capacity,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Working,
    Waiting,
    Ready,
    Satisfied,
    Done,
    Error,
    CancelPending,
    Cancelled,
    Retained,
    Released,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "object")]
pub enum Body {
    Task {
        goal: String,
        input_revision: String,
    },
    Run,
    Node(Node),
    Dependency(Dependency),
    Attempt {
        node_uid: Uuid,
    },
    Consultation {
        node_uid: Uuid,
        attempt_uid: Uuid,
        round: u8,
        evidence_ref: String,
    },
    Result(Evidence),
}

impl Body {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Task { .. } => "Task",
            Self::Run => "Run",
            Self::Node(_) => "Node",
            Self::Dependency(_) => "Dependency",
            Self::Attempt { .. } => "Attempt",
            Self::Result(_) => "Result",
            Self::Consultation { .. } => "Consultation",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub body: Body,
    pub phase: Phase,
    pub reason: String,
}

impl Record {
    fn new(body: Body, phase: Phase, reason: &str) -> Self {
        Self {
            body,
            phase,
            reason: reason.into(),
        }
    }

    pub fn finalizer(&self) -> Option<&'static str> {
        match (&self.body, self.phase) {
            (Body::Result(_), Phase::Retained) => Some("poimen/artifact"),
            (Body::Attempt { .. }, Phase::Working | Phase::CancelPending) => Some("poimen/process"),
            (
                Body::Run | Body::Task { .. },
                Phase::Queued | Phase::Working | Phase::Waiting | Phase::CancelPending,
            ) => Some("poimen/execution"),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    InvalidGraph,
    InvalidTransition,
    DuplicateUid,
    StaleAttempt,
    InvalidEvidence,
    MissingEvidence,
    CleanupRequired,
}

type Outcome<T> = Result<T, Fault>;

#[derive(Debug)]
pub struct Execution {
    pub run_uid: Uuid,
    pub task_uid: Uuid,
    pub records: BTreeMap<Uuid, Record>,
}

fn validate_text(text: &str) -> Outcome<()> {
    if text.trim().is_empty()
        || text.chars().any(|c| c.is_control())
        || crate::bus::validate_payload(text).is_err()
    {
        return Err(Fault::InvalidEvidence);
    }
    Ok(())
}

fn valid_uid(id: Uuid) -> bool {
    id.get_version_num() == 7 && id.get_variant() == Variant::RFC4122
}

impl Execution {
    pub fn create(plan: Plan) -> Outcome<Self> {
        use Phase::*;
        if plan.goal.trim().is_empty()
            || plan.input_revision.trim().is_empty()
            || plan.nodes.is_empty()
        {
            return Err(Fault::InvalidGraph);
        }
        let mut state = Self {
            run_uid: plan.run_uid,
            task_uid: plan.task_uid,
            records: BTreeMap::new(),
        };
        state.insert(
            plan.task_uid,
            Body::Task {
                goal: plan.goal,
                input_revision: plan.input_revision,
            },
            Queued,
            "submitted",
        )?;
        state.insert(plan.run_uid, Body::Run, Queued, "submitted")?;
        let mut degree = BTreeMap::new();
        let mut consumers = BTreeMap::<Uuid, BTreeSet<Uuid>>::new();
        for node in plan.nodes {
            if node.name.trim().is_empty() || node.format.trim().is_empty() {
                return Err(Fault::InvalidGraph);
            }
            degree.insert(node.uid, 0usize);
            state.insert(node.uid, Body::Node(node), Ready, "ready")?;
        }
        for edge in plan.dependencies {
            if !degree.contains_key(&edge.requires)
                || !consumers
                    .entry(edge.requires)
                    .or_default()
                    .insert(edge.node_uid)
            {
                return Err(Fault::InvalidGraph);
            }
            *degree.get_mut(&edge.node_uid).ok_or(Fault::InvalidGraph)? += 1;
            state.set(edge.node_uid, Waiting, "dependencies")?;
            state.insert(edge.uid, Body::Dependency(edge), Waiting, "evidence")?;
        }
        // Reject cycles without recursing on caller-provided graphs.
        let mut ready: Vec<_> = degree
            .iter()
            .filter_map(|(&k, &d)| (d == 0).then_some(k))
            .collect();
        while let Some(k) = ready.pop() {
            for next in consumers.get(&k).into_iter().flatten() {
                let d = degree.get_mut(next).ok_or(Fault::InvalidGraph)?;
                *d -= 1;
                if *d == 0 {
                    ready.push(*next);
                }
            }
        }
        if degree.values().any(|d| *d != 0) {
            return Err(Fault::InvalidGraph);
        }
        Ok(state)
    }

    fn insert(&mut self, uid: Uuid, body: Body, phase: Phase, reason: &str) -> Outcome<()> {
        if !valid_uid(uid) {
            return Err(Fault::InvalidGraph);
        }
        if self.records.contains_key(&uid) {
            return Err(Fault::DuplicateUid);
        }
        self.records.insert(uid, Record::new(body, phase, reason));
        Ok(())
    }

    fn set(&mut self, uid: Uuid, phase: Phase, reason: &str) -> Outcome<()> {
        let r = self.records.get_mut(&uid).ok_or(Fault::InvalidGraph)?;
        r.phase = phase;
        r.reason = reason.into();
        Ok(())
    }

    fn attempt(&self, uid: Uuid, phase: Phase) -> Outcome<Uuid> {
        match self.records.get(&uid) {
            Some(Record {
                body: Body::Attempt { node_uid },
                phase: p,
                ..
            }) if *p == phase => Ok(*node_uid),
            _ => Err(Fault::StaleAttempt),
        }
    }

    fn accept(&mut self, output: Evidence) -> Outcome<()> {
        use Phase::*;
        let node = self.attempt(output.attempt_uid, Working)?;
        let Some(Body::Task { input_revision, .. }) =
            self.records.get(&self.task_uid).map(|r| &r.body)
        else {
            return Err(Fault::InvalidGraph);
        };
        let Some(Record {
            body: Body::Node(spec),
            phase: Working,
            ..
        }) = self.records.get(&node)
        else {
            return Err(Fault::StaleAttempt);
        };
        if output.task_uid != self.task_uid
            || output.node_uid != node
            || output.artifact_ref.trim().is_empty()
            || input_revision != &output.input_revision
            || spec.format != output.format
        {
            return Err(Fault::InvalidEvidence);
        }
        let attempt = output.attempt_uid;
        self.insert(output.uid, Body::Result(output), Retained, "accepted")?;
        self.set(attempt, Done, "completed")?;
        self.set(node, Done, "completed")?;
        let mut blocked = BTreeSet::new();
        for row in self.records.values_mut() {
            if let Body::Dependency(edge) = &row.body {
                if edge.requires == node {
                    row.phase = Satisfied;
                    row.reason = "accepted".into();
                } else if row.phase != Satisfied {
                    blocked.insert(edge.node_uid);
                }
            }
        }
        for (uid, row) in &mut self.records {
            if matches!(row.body, Body::Node(_)) && row.phase == Waiting && !blocked.contains(uid) {
                row.phase = Ready;
                row.reason = "ready".into();
            }
        }
        Ok(())
    }

    fn has_live_attempts(&self) -> bool {
        self.records.values().any(|r| {
            matches!(r.body, Body::Attempt { .. })
                && matches!(r.phase, Phase::Working | Phase::CancelPending)
        })
    }

    fn complete(&self) -> bool {
        let delivered: BTreeSet<_> = self
            .records
            .values()
            .filter_map(|r| match &r.body {
                Body::Result(output) if r.phase == Phase::Retained => Some(output.node_uid),
                _ => None,
            })
            .collect();
        !delivered.is_empty()
            && !self.has_live_attempts()
            && self.records.iter().all(|(uid, r)| match &r.body {
                Body::Node(_) => r.phase == Phase::Done && delivered.contains(uid),
                Body::Dependency(_) => r.phase == Phase::Satisfied,
                _ => true,
            })
    }

    fn close_questions(&mut self, attempt: Option<Uuid>, reason: &str) {
        for row in self.records.values_mut() {
            if row.phase == Phase::Waiting
                && matches!(row.body,Body::Consultation{attempt_uid,..} if attempt.is_none_or(|id|id==attempt_uid))
            {
                row.phase = Phase::Cancelled;
                row.reason = reason.into();
            }
        }
    }

    fn has_question(&self, attempt: Uuid) -> bool {
        self.records.values().any(|r| {
            r.phase == Phase::Waiting
                && matches!(r.body,Body::Consultation{attempt_uid,..} if attempt_uid==attempt)
        })
    }

    fn end_unfinished(&mut self, phase: Phase, reason: &str) {
        for row in self.records.values_mut() {
            if matches!(
                row.body,
                Body::Node(_) | Body::Dependency(_) | Body::Attempt { .. }
            ) && matches!(row.phase, Phase::Working | Phase::Ready | Phase::Waiting)
            {
                row.phase = phase;
                row.reason = reason.into();
            }
        }
    }

    /// Consume the snapshot so that a rejected transition cannot escape as
    /// a partially modified state. Persistence checks the run version first.
    pub fn advance(mut self, action: Action) -> Outcome<Self> {
        use Phase::*;
        let run = self
            .records
            .get(&self.run_uid)
            .filter(|r| r.body == Body::Run)
            .ok_or(Fault::InvalidGraph)?;
        let phase = run.phase;
        let live = matches!(phase, Working | Waiting);
        let terminal = matches!(phase, Done | Error | Cancelled);
        let next = match action {
            Action::Begin if phase == Queued => Some((Working, "started")),
            Action::Wait(reason) if phase == Working => Some((
                Waiting,
                match reason {
                    WaitFor::Operator => "operator",
                    WaitFor::Evidence => "evidence",
                    WaitFor::Capacity => "capacity",
                },
            )),
            Action::Resume if phase == Waiting => Some((Working, "resumed")),
            Action::Start {
                node_uid,
                attempt_uid,
            } if phase == Working => {
                if !matches!(
                    self.records.get(&node_uid),
                    Some(Record {
                        body: Body::Node(_),
                        phase: Ready,
                        ..
                    })
                ) {
                    return Err(Fault::InvalidTransition);
                }
                self.insert(attempt_uid, Body::Attempt { node_uid }, Working, "started")?;
                self.set(node_uid, Working, "started")?;
                None
            }
            Action::Ask {
                uid,
                attempt_uid,
                text,
            } if phase == Working => {
                if self.has_question(attempt_uid) {
                    return Err(Fault::InvalidTransition);
                }
                validate_text(&text)?;
                // Both APIs spend the same three-round budget for the logical node.
                let mut next = self.advance(Action::Consult {
                    uid,
                    attempt_uid,
                    evidence_ref: format!("question:{uid}"),
                })?;
                next.set(uid, Waiting, "operator_question")?;
                return Ok(next);
            }
            Action::Answer { question_uid, text } if live => {
                validate_text(&text)?;
                let Some(Record {
                    body: Body::Consultation { attempt_uid, .. },
                    phase: Waiting,
                    ..
                }) = self.records.get(&question_uid)
                else {
                    return Err(Fault::InvalidTransition);
                };
                self.attempt(*attempt_uid, Working)?;
                self.set(question_uid, Satisfied, "operator_answer")?;
                None
            }
            Action::Consult {
                uid,
                attempt_uid,
                evidence_ref,
            } if phase == Working => {
                let node_uid = self.attempt(attempt_uid, Working)?;
                if crate::bus::validate_request_id(&evidence_ref).is_err() {
                    return Err(Fault::InvalidEvidence);
                }
                // Follow the logical node across restarts and replacement
                // attempts. An ordinary process retry consumes no round.
                let used = self
                    .records
                    .values()
                    .filter(|r| {
                        matches!(
                            r.body, Body::Consultation {node_uid:id,..} if id==node_uid
                        )
                    })
                    .count();
                if used >= 3 {
                    return Err(Fault::InvalidTransition);
                }
                let round = used as u8 + 1;
                self.insert(
                    uid,
                    Body::Consultation {
                        node_uid,
                        attempt_uid,
                        round,
                        evidence_ref,
                    },
                    Retained,
                    "consultation_requested",
                )?;
                (round == 3).then_some((Waiting, "consultation_limit"))
            }
            Action::AttemptFailed { attempt_uid } if live => {
                let node = self.attempt(attempt_uid, Working)?;
                self.close_questions(Some(attempt_uid), "attempt_failed");
                self.set(attempt_uid, Error, "attempt_failed")?;
                self.set(node, Ready, "retry_available")?;
                None
            }
            Action::Accept(output) if live => {
                if self.has_question(output.attempt_uid) {
                    return Err(Fault::MissingEvidence);
                }
                self.accept(output)?;
                None
            }
            Action::Finish if phase == Working => {
                if !self.complete() {
                    return Err(Fault::MissingEvidence);
                }
                Some((Done, "completed"))
            }
            Action::Fail if live && !self.has_live_attempts() => {
                self.end_unfinished(Error, "run_failed");
                Some((Error, "run_failed"))
            }
            Action::Cancel if live || phase == Queued => {
                self.close_questions(None, "run_cancelled");
                if self.has_live_attempts() {
                    for row in self.records.values_mut() {
                        if row.phase == Working
                            && matches!(row.body, Body::Node(_) | Body::Attempt { .. })
                        {
                            row.phase = CancelPending;
                            row.reason = "cancel_requested".into();
                        }
                    }
                    Some((CancelPending, "cancel_requested"))
                } else {
                    self.end_unfinished(Cancelled, "cancelled");
                    Some((Cancelled, "cancelled"))
                }
            }
            Action::StopConfirmed { attempt_uid } if phase == CancelPending => {
                let node = self.attempt(attempt_uid, CancelPending)?;
                self.set(attempt_uid, Cancelled, "stopped")?;
                self.set(node, Cancelled, "stopped")?;
                if self.has_live_attempts() {
                    None
                } else {
                    self.end_unfinished(Cancelled, "cancelled");
                    Some((Cancelled, "cancelled"))
                }
            }
            Action::ReleaseArtifact { result_uid } if terminal => {
                if !matches!(
                    self.records.get(&result_uid),
                    Some(Record {
                        body: Body::Result(_),
                        phase: Retained,
                        ..
                    })
                ) {
                    return Err(Fault::InvalidTransition);
                }
                self.set(result_uid, Released, "released")?;
                None
            }
            Action::Purge => {
                if !terminal || self.records.values().any(|r| r.finalizer().is_some()) {
                    return Err(Fault::CleanupRequired);
                }
                self.records.clear();
                return Ok(self);
            }
            _ => return Err(Fault::InvalidTransition),
        };
        if let Some((phase, reason)) = next {
            self.set(self.task_uid, phase, reason)?;
            self.set(self.run_uid, phase, reason)?;
        }
        Ok(self)
    }
}
