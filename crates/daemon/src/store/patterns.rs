//! Only the daemon can bind a managed attempt to a session. A staged
//! submission becomes a Result after the session controller confirms exit.
use super::{ResourceError, Store, resources};
use crate::controllers::patterns::{LaunchProfile, result_hash};
use poimen_domain::{
    bus::Requirement,
    lifecycle::{Body, Evidence, Fault},
    session::SessionId,
    topology::{PaneId, WorkspaceId},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

type Result<T> = std::result::Result<T, ResourceError>;
fn invalid() -> ResourceError {
    ResourceError::Lifecycle(Fault::InvalidEvidence)
}
fn stale() -> ResourceError {
    ResourceError::Lifecycle(Fault::StaleAttempt)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Output {
    pub attempt_uid: Uuid,
    pub input_revision: String,
    pub format: String,
    pub payload: String,
    pub sha256: String,
}
impl Output {
    pub fn reference(&self) -> String {
        format!("poimen:pattern:{}:sha256:{}", self.attempt_uid, self.sha256)
    }
    fn validate(&self) -> Result<()> {
        let req = Requirement {
            format: &self.format,
            input_revision: &self.input_revision,
        };
        if !req.accepts(&self.payload) || result_hash(&self.payload) != self.sha256 {
            return Err(invalid());
        }
        Ok(())
    }
}

fn lookup(conn: &Connection, run: Uuid, attempt: Uuid) -> Result<Option<Output>> {
    let mut val = conn
        .query_row(
            "SELECT input_revision,format,payload,sha256 FROM pattern_outputs
         WHERE run_uid=?1 AND attempt_uid=?2",
            params![run.to_string(), attempt.to_string()],
            |r| {
                Ok(Output {
                    attempt_uid: attempt,
                    input_revision: r.get(0)?,
                    format: r.get(1)?,
                    payload: r.get(2)?,
                    sha256: r.get(3)?,
                })
            },
        )
        .optional()?;
    if let Some(output) = &mut val {
        if output.payload.is_empty()
            && let Some(scope) = conn
                .query_row(
                    "SELECT scope FROM flow_output_refs WHERE attempt=? AND run=? AND digest=?",
                    params![attempt.to_string(), run.to_string(), output.sha256],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
        {
            output.payload = super::library::outputs::read(conn, &scope, &output.sha256)?;
        }

        output.validate()?;
    }
    Ok(val)
}

pub(super) fn verify_result(db: &Connection, workspace: WorkspaceId, e: &Evidence) -> Result<()> {
    let attempt = resources::read(db, e.attempt_uid)?;
    let run = serde_json::from_value(attempt.spec["run_uid"].clone())?;
    let output = lookup(db, run, e.attempt_uid)?.ok_or_else(invalid)?;
    let confirmed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_attempts
         WHERE attempt_uid=?1 AND state='released' AND child_pid IS NOT NULL)",
        [e.attempt_uid.to_string()],
        |r| r.get(0),
    )?;
    if !confirmed
        || attempt.workspace != workspace.to_string()
        || output.reference() != e.artifact_ref
        || output.format != e.format
        || output.input_revision != e.input_revision
    {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) struct Managed {
    pub uid: Uuid,
    pub workspace: WorkspaceId,
    pub version: u64,
    pub profile: LaunchProfile,
}

pub(crate) struct Session {
    pub id: SessionId,
    pub released: bool,
    pub confirmed: bool,
}

impl Store {
    pub(crate) fn active_patterns(&self) -> Result<Vec<Managed>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.uid,r.workspace,r.resource_version,m.profile
             FROM resources r JOIN managed_patterns m ON m.run_uid=r.uid
             WHERE r.kind='Run' AND r.phase IN ('queued','working','waiting','cancel_pending')
             ORDER BY r.phase='cancel_pending' DESC,r.uid",
        )?;
        let mut rows = stmt.query([])?;
        let mut items = Vec::new();
        while let Some(r) = rows.next()? {
            items.push(Managed {
                uid: r.get::<_, String>(0)?.parse().map_err(|_| stale())?,
                workspace: r.get::<_, String>(1)?.parse().map_err(|_| stale())?,
                version: r.get(2)?,
                profile: serde_json::from_str(&r.get::<_, String>(3)?)?,
            });
        }
        Ok(items)
    }

    pub(crate) fn node_attempt_count(&self, run_uid: Uuid, node_uid: Uuid) -> Result<u32> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM resources
             WHERE json_extract(spec,'$.poimen_lifecycle')='v1'
             AND json_extract(spec,'$.run_uid')=?1
             AND kind='Attempt'
             AND json_extract(spec,'$.body.node_uid')=?2",
            params![run_uid.to_string(), node_uid.to_string()],
            |r| r.get(0),
        )?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    pub(crate) fn pattern_session(&self, attempt: Uuid) -> Result<Option<Session>> {
        Ok(self
            .conn
            .query_row(
                "SELECT session_id,state='released',child_pid IS NOT NULL
             FROM session_attempts WHERE attempt_uid=?1",
                [attempt.to_string()],
                |r| {
                    Ok(Session {
                        id: SessionId::new(r.get(0)?),
                        released: r.get(1)?,
                        confirmed: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn pattern_live(&self, attempt: Uuid) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM resources a
             JOIN resources r ON r.uid=json_extract(a.spec,'$.run_uid')
             JOIN managed_patterns m ON m.run_uid=r.uid
             WHERE a.uid=?1 AND a.kind='Attempt' AND a.phase='working'
             AND (r.phase='working' OR (r.phase='waiting' AND json_extract(r.status,'$.reason')='capacity')))",
            [attempt.to_string()],|r|r.get(0),
        )?)
    }

    pub(crate) fn pattern_actor(&self, pane: PaneId, attempt: Uuid) -> Result<(Uuid, u64)> {
        let (run, version): (String, u64) = self.conn.query_row(
            "SELECT r.uid,r.resource_version FROM agent_policies p JOIN session_attempts s ON s.attempt_uid=p.attempt
             JOIN resources a ON a.uid=p.attempt JOIN resources r ON r.uid=json_extract(a.spec,'$.run_uid')
             JOIN managed_patterns m ON m.run_uid=r.uid
             WHERE p.pane=?1 AND p.attempt=?2 AND s.state='running' AND r.workspace=?3
             AND a.phase='working' AND a.kind='Attempt' AND r.phase IN ('working','waiting')",
            params![pane.to_string(), attempt.to_string(), pane.workspace().to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?.ok_or_else(stale)?;
        Ok((run.parse().map_err(|_| stale())?, version))
    }

    pub(crate) fn question(
        &self,
        workspace: &str,
        uid: Uuid,
    ) -> Result<poimen_protocol::v2::Question> {
        let row = self
            .conn
            .query_row(
                "SELECT q.run_uid,q.attempt_uid,q.prompt,q.answer,r.phase,n.name
             FROM pattern_questions q JOIN resources r ON r.uid=q.uid
             JOIN resources n ON n.uid=json_extract(r.spec,'$.body.node_uid')
             WHERE q.uid=?1 AND r.workspace=?2 AND r.kind='Consultation'",
                params![uid.to_string(), workspace],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?
            .ok_or(ResourceError::Missing)?;
        Ok(poimen_protocol::v2::Question {
            uid,
            workspace: workspace.into(),
            run_uid: row.0.parse().map_err(|_| stale())?,
            attempt_uid: row.1.parse().map_err(|_| stale())?,
            text: row.2,
            answer: row.3,
            phase: row.4,
            node: row.5,
        })
    }

    pub(crate) fn submit_pattern(&self, pane: PaneId, output: &Output) -> Result<()> {
        output.validate()?;
        let (run, _) = self.pattern_actor(pane, output.attempt_uid)?;
        let pending:bool=self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pattern_questions WHERE attempt_uid=?1 AND answer IS NULL)",
            [output.attempt_uid.to_string()],
            |r|r.get(0),
        )?;
        if pending {
            return Err(ResourceError::Lifecycle(Fault::InvalidTransition));
        }
        let attempt = self.resource(output.attempt_uid)?;
        let task = self.resource(serde_json::from_value(attempt.spec["task_uid"].clone())?)?;
        let node = self.resource(serde_json::from_value(
            attempt.spec["body"]["node_uid"].clone(),
        )?)?;
        if task.spec["body"]["input_revision"] != output.input_revision
            || node.spec["body"]["format"] != output.format
        {
            return Err(invalid());
        }
        if let Some(prev) = lookup(&self.conn, run, output.attempt_uid)? {
            if prev.sha256 != output.sha256 {
                return Err(ResourceError::IdempotencyConflict);
            }
            return Ok(());
        }
        let scope = super::library::outputs::stage(&self.conn, run, output)?;
        let tx = self.conn.unchecked_transaction()?;
        if let Some(scope) = &scope {
            tx.execute(
                "INSERT INTO flow_output_refs VALUES(?,?,?,?)",
                params![
                    output.attempt_uid.to_string(),
                    scope,
                    output.sha256,
                    run.to_string()
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO pattern_outputs(attempt_uid,run_uid,format,input_revision,payload,sha256)
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                output.attempt_uid.to_string(),
                run.to_string(),
                output.format,
                output.input_revision,
                if scope.is_some() {
                    ""
                } else {
                    output.payload.as_str()
                },
                output.sha256
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn staged_output(&self, run: Uuid, attempt: Uuid) -> Result<Option<Output>> {
        lookup(&self.conn, run, attempt)
    }

    pub(crate) fn accepted_output(
        &self,
        workspace: WorkspaceId,
        run: Uuid,
        node: &str,
    ) -> Result<Output> {
        let body: String = self.conn.query_row(
            "SELECT json_extract(r.spec,'$.body') FROM resources r JOIN resources n ON n.uid=json_extract(r.spec,'$.body.node_uid')
            WHERE json_extract(r.spec,'$.poimen_lifecycle')='v1' AND json_extract(r.spec,'$.run_uid')=?1
            AND r.kind='Result' AND r.phase='retained' AND r.workspace=?2 AND n.name=?3",
            params![run.to_string(), workspace.to_string(), node], |r| r.get(0),
        ).optional()?.ok_or(ResourceError::Missing)?;
        let Body::Result(e) = serde_json::from_str(&body)? else {
            return Err(invalid());
        };
        verify_result(&self.conn, workspace, &e)?;
        lookup(&self.conn, run, e.attempt_uid)?.ok_or_else(invalid)
    }
}
