//! Materialize a local execution inside the same transaction as the caller's
//! durable receipt. The Run is the concurrency boundary and is written last.
use super::{ResourceError, Store, now_ms, resources};
use crate::controllers::patterns::Frozen;
use poimen_domain::{
    lifecycle::{Action, Body, Command, Execution, Fault, Record},
    resource::{Mutation, Rejection, Resource, Spec, Status, Transition},
    thread::THREAD_MARK,
    topology::{MachineId, WorkspaceId},
};
use rusqlite::{Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

type Outcome<T> = Result<T, ResourceError>;
type Rows = BTreeMap<Uuid, Resource>;

#[derive(Serialize, Deserialize)]
struct Member {
    poimen_lifecycle: String,
    task_uid: Uuid,
    run_uid: Uuid,
    body: Body,
}

pub(super) fn check_generic(spec: &Spec) -> Outcome<()> {
    if spec.contains_key("poimen_lifecycle")
        || spec.contains_key(THREAD_MARK)
        || spec.contains_key(super::assignments::ASSIGNMENT_MARK)
    {
        return Err(ResourceError::Lifecycle(Fault::InvalidTransition));
    }
    Ok(())
}

fn invalid() -> ResourceError {
    ResourceError::Lifecycle(Fault::InvalidGraph)
}

fn read_run(
    tx: &Transaction<'_>,
    owner: &MachineId,
    workspace: WorkspaceId,
    run_uid: Uuid,
    expected: u64,
    purge: bool,
) -> Outcome<(Execution, Rows)> {
    let root = resources::read(tx, run_uid)?;
    if root.owner_machine != owner.as_str() || root.workspace != workspace.to_string() {
        return Err(ResourceError::Rejected(Rejection::WrongOwner));
    }
    if root.resource_version != expected {
        return Err(ResourceError::Rejected(Rejection::Conflict));
    }
    if root.kind != "Run"
        || root.spec.get("poimen_lifecycle").and_then(|v| v.as_str()) != Some("v1")
    {
        return Err(invalid());
    }
    let task_uid = serde_json::from_value(root.spec.get("task_uid").ok_or_else(invalid)?.clone())?;
    // Failed attempts are historical. Replaying a long series of retries
    // should not increase the working set of each subsequent action.
    let mut stmt = tx.prepare(
        "SELECT document FROM resources WHERE json_extract(spec,'$.poimen_lifecycle')='v1'
        AND json_extract(spec,'$.run_uid')=?1
        AND (?2 OR kind<>'Attempt' OR phase IN ('working','cancel_pending'))",
    )?;
    let mut rows = Rows::new();
    let mut records = BTreeMap::new();
    for doc in stmt.query_map(params![run_uid.to_string(), purge], |row| {
        row.get::<_, String>(0)
    })? {
        let row: Resource = serde_json::from_str(&doc?)?;
        let data: Member = serde_json::from_value(row.spec.clone().into())?;
        if row.owner_machine != root.owner_machine
            || row.workspace != root.workspace
            || data.task_uid != task_uid
            || data.run_uid != run_uid
            || row.kind != data.body.kind()
            || row.deletion_timestamp.is_some()
        {
            return Err(invalid());
        }
        let record = Record {
            body: data.body,
            phase: serde_json::from_value(row.status.phase.clone().into())?,
            reason: row.status.reason.clone(),
        };
        if row.finalizers != record.finalizer().into_iter().map(String::from).collect() {
            return Err(invalid());
        }
        records.insert(row.uid, record);
        rows.insert(row.uid, row);
    }
    if !matches!(
        records.get(&task_uid).map(|r| &r.body),
        Some(Body::Task { .. })
    ) {
        return Err(invalid());
    }
    Ok((
        Execution {
            run_uid,
            task_uid,
            records,
        },
        rows,
    ))
}

fn project(
    run: &Execution,
    uid: Uuid,
    owner: &MachineId,
    workspace: WorkspaceId,
    prior: Option<&Resource>,
    now: i64,
    pattern: Option<&Frozen>,
) -> Outcome<Resource> {
    let record = run.records.get(&uid).ok_or_else(invalid)?;
    let mut row = if let Some(row) = prior {
        row.clone()
    } else {
        let member = Member {
            poimen_lifecycle: "v1".into(),
            run_uid: run.run_uid,
            task_uid: run.task_uid,
            body: record.body.clone(),
        };
        let mut spec: Spec = serde_json::from_value(serde_json::to_value(&member)?)?;
        if uid == run.run_uid
            && let Some(pattern) = pattern
        {
            spec.insert("pattern".to_owned(), serde_json::to_value(pattern)?);
        }
        let name = match &record.body {
            Body::Task { goal, .. } => goal.as_str(),
            Body::Node(node) => node.name.as_str(),
            other => other.kind(),
        };
        Resource::new(
            uid,
            record.body.kind().into(),
            owner.clone(),
            workspace,
            name.into(),
            spec,
            now,
        )
        .map_err(ResourceError::Rejected)?
    };
    let phase = serde_json::to_value(record.phase)?
        .as_str()
        .ok_or_else(invalid)?
        .to_owned();
    if prior.is_some()
        && uid != run.run_uid
        && row.status.phase == phase
        && row.status.reason == record.reason
    {
        return Ok(row);
    }
    if prior.is_some() {
        // Every accepted command changes this aggregate, even when two
        // commands touch different nodes during the same millisecond.
        if row.resource_version >= i64::MAX as u64 {
            return Err(ResourceError::Rejected(Rejection::VersionExhausted));
        }
        row.resource_version += 1;
    }
    row.status = Status {
        phase,
        observed_generation: row.generation,
        conditions: vec![],
        reason: record.reason.clone(),
        updated_at: now,
    };
    row.finalizers = record.finalizer().into_iter().map(String::from).collect();
    // Reserve room for the watch envelope, cursor, finalizers and future
    // transitions so that a new record can never poison the shared stream.
    if prior.is_none() && serde_json::to_vec(&row)?.len() > poimen_protocol::MAX_FRAME_LEN - 1024 {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    Ok(row)
}

pub(super) fn apply(
    tx: &Transaction<'_>,
    owner: &MachineId,
    workspace: WorkspaceId,
    command: Command,
    pattern: Option<&Frozen>,
) -> Outcome<Resource> {
    let (run, old) = match command {
        Command::Create(plan) => (
            Execution::create(plan).map_err(ResourceError::Lifecycle)?,
            Rows::new(),
        ),
        Command::Advance {
            run_uid,
            expected_version,
            action,
        } => {
            let (run, old) = read_run(
                tx,
                owner,
                workspace,
                run_uid,
                expected_version,
                matches!(action, Action::Purge),
            )?;
            if let Action::Accept(output) = &action {
                super::evidence::verify_output(tx, workspace, output)?;
            }
            let next = run
                .advance(action.clone())
                .map_err(ResourceError::Lifecycle)?;
            match action {
                Action::Ask {
                    uid,
                    attempt_uid,
                    text,
                } => {
                    let staged: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM pattern_outputs WHERE attempt_uid=?1)",
                        [attempt_uid.to_string()],
                        |r| r.get(0),
                    )?;
                    if staged {
                        return Err(ResourceError::Lifecycle(Fault::InvalidTransition));
                    }
                    tx.execute(
                        "INSERT INTO pattern_questions(uid,run_uid,attempt_uid,prompt)
                         VALUES(?1,?2,?3,?4)",
                        params![
                            uid.to_string(),
                            run_uid.to_string(),
                            attempt_uid.to_string(),
                            text
                        ],
                    )?;
                }
                Action::Answer { question_uid, text } => {
                    let changed = tx.execute(
                        "UPDATE pattern_questions SET answer=?1
                         WHERE uid=?2 AND run_uid=?3 AND answer IS NULL",
                        params![text, question_uid.to_string(), run_uid.to_string()],
                    )?;
                    if changed != 1 {
                        return Err(ResourceError::Lifecycle(Fault::InvalidTransition));
                    }
                }
                _ => {}
            }
            (next, old)
        }
    };
    let now = now_ms() as i64;
    let purge = run.records.is_empty();
    if purge {
        tx.execute(
            "DELETE FROM flow_output_refs WHERE run=?",
            [run.run_uid.to_string()],
        )?;
        tx.execute(
            "DELETE FROM flow_pins WHERE owner=?",
            [run.run_uid.to_string()],
        )?;
        tx.execute(
            "DELETE FROM pattern_questions WHERE run_uid=?1",
            [run.run_uid.to_string()],
        )?;
        tx.execute(
            "DELETE FROM pattern_outputs WHERE run_uid=?1",
            [run.run_uid.to_string()],
        )?;
        tx.execute(
            "DELETE FROM managed_patterns WHERE run_uid=?1",
            [run.run_uid.to_string()],
        )?;
    }
    let ids: Vec<_> = if purge {
        old.keys().copied().collect()
    } else {
        run.records.keys().copied().collect()
    };
    for uid in ids
        .into_iter()
        .filter(|id| *id != run.run_uid)
        .chain([run.run_uid])
    {
        let row = if purge {
            let prior = old.get(&uid).ok_or_else(invalid)?;
            let (pending, op) = prior
                .transition(
                    owner,
                    prior.resource_version,
                    Mutation::RequestDeletion,
                    now,
                )
                .map_err(ResourceError::Rejected)?;
            resources::write(tx, &pending, prior.resource_version, op)?;
            let (deleted, op) = pending
                .transition(owner, pending.resource_version, Mutation::Delete, now)
                .map_err(ResourceError::Rejected)?;
            resources::write(tx, &deleted, pending.resource_version, op)?;
            deleted
        } else {
            let prior = old.get(&uid);
            let row = project(&run, uid, owner, workspace, prior, now, pattern)?;
            match prior {
                Some(previous) if previous.resource_version != row.resource_version => {
                    resources::write(tx, &row, previous.resource_version, Transition::Modified)?
                }
                None => resources::insert(tx, &row)?,
                _ => {}
            }
            row
        };
        if uid == run.run_uid {
            return Ok(row);
        }
    }
    Err(invalid())
}

impl Store {
    pub(crate) fn pattern_state(
        &mut self,
        owner: &MachineId,
        workspace: WorkspaceId,
        run_uid: Uuid,
        version: u64,
    ) -> Outcome<(Execution, Frozen)> {
        let tx = self.conn.transaction()?;
        let (run, mut rows) = read_run(&tx, owner, workspace, run_uid, version, false)?;
        let value = rows
            .get_mut(&run_uid)
            .and_then(|row| row.spec.remove("pattern"))
            .ok_or_else(invalid)?;
        let frozen: Frozen = serde_json::from_value(value)?;
        frozen.verify()?;
        tx.commit()?;
        Ok((run, frozen))
    }
}
