//! What the operator approved for plugins on this machine, and the `Session` resources that
//! plugins follow (#178).
use super::{ResourceError, Store, db_err, now_ms, resources};
use poimen_domain::resource::{Mutation, Resource, Spec, Status};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{MachineId, WorkspaceId};
use poimen_protocol::watch::SESSION_KIND;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::io;
use uuid::Uuid;

/// This database belongs to one user on one machine, and so does an approval.
pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS plugin_approvals (
        id TEXT PRIMARY KEY, fingerprint TEXT NOT NULL, permissions TEXT NOT NULL,
        approved_at_ms INTEGER NOT NULL
    ) WITHOUT ROWID;
";

type Outcome<T> = Result<T, ResourceError>;

impl Store {
    /// Approve this version, in place of any other one of the same plugin.
    pub(crate) fn approve_plugin(
        &self,
        id: &str,
        fingerprint: &str,
        permissions: &str,
    ) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO plugin_approvals VALUES(?1,?2,?3,?4)",
                params![id, fingerprint, permissions, now_ms() as i64],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    pub(crate) fn revoke_plugin(&self, id: &str) -> io::Result<()> {
        self.conn
            .execute("DELETE FROM plugin_approvals WHERE id=?1", [id])
            .map(|_| ())
            .map_err(db_err)
    }

    /// The approved fingerprint.
    pub(crate) fn plugin_approval(&self, id: &str) -> io::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT fingerprint FROM plugin_approvals WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
    }

    /// The `Session` resources of this machine: identity, session and phase.
    pub(crate) fn published_sessions(&self) -> io::Result<Vec<(Uuid, String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT document FROM resources WHERE kind=?1 AND owner_machine=?2")
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![SESSION_KIND, MachineId::local().as_str()], |r| {
                r.get::<_, String>(0)
            })
            .map_err(db_err)?;
        rows.map(|text| {
            let row: Resource = serde_json::from_str(&text.map_err(db_err)?)?;
            Ok((row.uid, row.name, row.status.phase))
        })
        .collect()
    }

    /// Publish the phase of a session, and nothing else about it. A session that is first seen
    /// when it has already ended still gets its earlier phase, so that its end is a change.
    pub(crate) fn publish_session(
        &mut self,
        known: Option<Uuid>,
        id: SessionId,
        workspace: WorkspaceId,
        phase: &str,
    ) -> Outcome<Uuid> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let uid = match known {
            Some(uid) => uid,
            None => {
                let mut row = Resource::new(
                    Uuid::now_v7(),
                    SESSION_KIND.into(),
                    MachineId::local(),
                    workspace,
                    id.to_string(),
                    Spec::new(),
                    now_ms() as i64,
                )
                .map_err(ResourceError::Rejected)?;
                row.status.phase = "Starting".into();
                resources::insert(&tx, &row)?;
                row.uid
            }
        };
        let row = resources::read(&tx, uid)?;
        if row.status.phase != phase {
            let status = Status {
                phase: phase.into(),
                observed_generation: row.generation,
                conditions: vec![],
                reason: "observed".into(),
                updated_at: now_ms() as i64,
            };
            change(&tx, &row, Mutation::Observe(status))?;
        }
        tx.commit()?;
        Ok(uid)
    }

    /// Remove the resource of a session that no longer exists.
    pub(crate) fn forget_session(&mut self, uid: Uuid) -> Outcome<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = resources::read(&tx, uid)?;
        let row = change(&tx, &row, Mutation::RequestDeletion)?;
        change(&tx, &row, Mutation::Delete)?;
        tx.commit()?;
        Ok(())
    }
}

fn change(tx: &Transaction<'_>, row: &Resource, change: Mutation) -> Outcome<Resource> {
    let local = MachineId::local();
    resources::apply(tx, row.uid, &local, row.resource_version, change).map(|(row, _)| row)
}
