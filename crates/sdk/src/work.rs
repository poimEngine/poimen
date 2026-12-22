//! Shared read model for managed runs. Finish pagination before publishing.
//! A Run is committed last in every transition, so a change to that row
//! invalidates the whole view without joining independent event streams.
use crate::{
    ControlClient, ControlError,
    control::{Change, Next, Operation, Reply, Selector, Uuid},
};
use poimen_protocol::v2::Question;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub struct Step {
    pub name: String,
    pub phase: String,
    pub reason: String,
    pub format: String,
}

#[derive(Debug, Clone, Default)]
pub struct Run {
    pub uid: Uuid,
    pub version: u64,
    pub goal: String,
    pub revision: String,
    pub phase: String,
    pub reason: String,
    pub nodes: Vec<Step>,
    pub pending: Vec<Uuid>,
    pub answered: Vec<Uuid>,
}

impl Run {
    pub fn needs_attention(&self) -> bool {
        !self.pending.is_empty() || self.phase == "waiting"
    }
    pub fn finished(&self) -> bool {
        matches!(self.phase.as_str(), "cancelled" | "done" | "error")
    }
}

pub struct Snapshot {
    pub runs: Vec<Run>,
    selector: Selector,
    cursor: String,
}

impl Snapshot {
    pub fn list(
        client: &mut ControlClient,
        workspace: &str,
        only: Option<Uuid>,
        deadline: Instant,
    ) -> Result<Self, ControlError> {
        let selector = Selector {
            workspace: workspace.into(),
            ..Default::default()
        };
        let mut continuation = None;
        let mut runs = BTreeMap::<Uuid, Run>::new();
        let cursor = loop {
            let Reply::Resources { page } = client.call_until(
                Operation::ListResources {
                    selector: selector.clone(),
                    continuation,
                },
                deadline,
            )?
            else {
                return Err(ControlError::InvalidReply);
            };
            for row in page.items {
                if row.spec.get("poimen_lifecycle").is_none_or(|v| v != "v1") {
                    continue;
                }
                let Some(uid) = row
                    .spec
                    .get("run_uid")
                    .and_then(|v| v.as_str())
                    .and_then(|v| Uuid::parse_str(v).ok())
                else {
                    continue;
                };
                if only.is_some_and(|id| id != uid) {
                    continue;
                }
                let run = runs.entry(uid).or_default();
                let body = |key: &str| {
                    row.spec
                        .get("body")
                        .and_then(|v| v.get(key))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_owned()
                };
                match row.kind.as_str() {
                    "Run" if row.uid == uid && row.spec.contains_key("pattern") => {
                        run.uid = uid;
                        run.version = row.resource_version;
                        run.phase = row.status.phase;
                        run.reason = row.status.reason;
                    }
                    "Task" => {
                        run.goal = row.name;
                        run.revision = body("input_revision");
                    }
                    "Node" => run.nodes.push(Step {
                        name: row.name,
                        phase: row.status.phase,
                        reason: row.status.reason,
                        format: body("format"),
                    }),
                    "Consultation" if row.status.phase == "waiting" => run.pending.push(row.uid),
                    "Consultation" if row.status.phase == "satisfied" => run.answered.push(row.uid),
                    _ => {}
                }
            }
            match page.next {
                Next::Continue(token) => continuation = Some(token),
                Next::Watch(cursor) => break cursor,
            }
        };
        let mut runs: Vec<_> = runs.into_values().filter(|r| r.version > 0).collect();
        runs.sort_by_key(|r| (r.pending.is_empty(), r.finished(), std::cmp::Reverse(r.uid)));
        Ok(Self {
            runs,
            selector,
            cursor,
        })
    }

    /// The caller re-lists after a change or an expired cursor. Idle returns
    /// retain the cursor, including progress past unrelated workspace events.
    pub fn changed(
        &mut self,
        client: &mut ControlClient,
        only: Option<Uuid>,
        watch_id: Uuid,
        wait_ms: u32,
    ) -> Result<bool, ControlError> {
        let op = Operation::Watch {
            selector: self.selector.clone(),
            cursor: self.cursor.clone(),
            watch_id,
            wait_ms,
        };
        let deadline = Instant::now() + Duration::from_millis(u64::from(wait_ms) + 3000);
        let frame = match client.call_until(op, deadline) {
            Err(ControlError::Rejected { code, .. }) if code == "cursor_expired" => {
                return Ok(true);
            }
            Ok(Reply::Watched { frame }) => frame,
            Err(e) => return Err(e),
            _ => return Err(ControlError::InvalidReply),
        };
        let Some(frame) = frame else { return Ok(false) };
        self.cursor = frame.cursor;
        Ok(match frame.change {
            Change::Added { resource } | Change::Modified { resource } => {
                resource.kind == "Run" && only.is_none_or(|id| id == resource.uid)
            }
            Change::Deleted { .. } => true,
            Change::Heartbeat | Change::Bookmark => false,
        })
    }
}

pub fn question(
    client: &mut ControlClient,
    workspace: &str,
    question_uid: Uuid,
    deadline: Instant,
) -> Result<Question, ControlError> {
    match client.call_until(
        Operation::WorkQuestion {
            workspace: workspace.into(),
            question_uid,
        },
        deadline,
    )? {
        Reply::Question { question } => Ok(question),
        _ => Err(ControlError::InvalidReply),
    }
}
