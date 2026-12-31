//! Conditional writes for the local resource projection.
use super::{Store, lifecycle, now_ms};
use poimen_domain::lifecycle::Fault;
use poimen_domain::resource::{Mutation, Rejection, Resource, Spec, Transition};
use poimen_domain::topology::{MachineId, WorkspaceId};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

#[derive(Debug)]
pub enum ResourceError {
    Lifecycle(Fault),
    Missing,
    IdempotencyConflict,
    DeadlineExpired,
    Rejected(Rejection),
    Database(rusqlite::Error),
    Document(serde_json::Error),
    OutputQuota,
    OutputFile(std::io::Error),
}

impl ResourceError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Lifecycle(fault) => match fault {
                Fault::InvalidTransition => "invalid_transition",
                Fault::InvalidGraph => "invalid_graph",
                Fault::DuplicateUid => "conflict",
                Fault::StaleAttempt => "stale_attempt",
                Fault::InvalidEvidence => "invalid_evidence",
                Fault::MissingEvidence => "missing_evidence",
                Fault::CleanupRequired => "cleanup_required",
            },
            Self::DeadlineExpired => "deadline_expired",
            Self::OutputQuota => "quota_exceeded",
            Self::OutputFile(_) => "storage_error",
            Self::Missing => "not_found",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::Rejected(Rejection::Conflict) => "conflict",
            Self::Rejected(Rejection::WrongOwner) => "forbidden",
            Self::Rejected(Rejection::CleanupRequired) => "cleanup_required",
            Self::Rejected(Rejection::Deleting) => "deleting",
            Self::Rejected(Rejection::Invalid) => "invalid_request",
            Self::Rejected(Rejection::VersionExhausted) | Self::Database(_) | Self::Document(_) => {
                "internal"
            }
        }
    }
}

impl From<rusqlite::Error> for ResourceError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl From<serde_json::Error> for ResourceError {
    fn from(error: serde_json::Error) -> Self {
        Self::Document(error)
    }
}

pub(super) fn read(db: &Connection, uid: Uuid) -> Result<Resource, ResourceError> {
    let document: String = db
        .query_row(
            "SELECT document FROM resources WHERE uid=?1",
            [uid.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(ResourceError::Missing)?;
    Ok(serde_json::from_str(&document)?)
}

pub(super) fn apply(
    tx: &Transaction<'_>,
    uid: Uuid,
    authority: &MachineId,
    expected: u64,
    change: Mutation,
) -> Result<(Resource, Transition), ResourceError> {
    let current = read(tx, uid)?;
    lifecycle::check_generic(&current.spec)?;
    if let Mutation::ReplaceSpec(spec) = &change {
        lifecycle::check_generic(spec)?;
    }
    let (row, op) = current
        .transition(authority, expected, change, now_ms() as i64)
        .map_err(ResourceError::Rejected)?;
    write(tx, &row, expected, op)?;
    Ok((row, op))
}

pub(super) fn insert(tx: &Transaction<'_>, row: &Resource) -> Result<(), ResourceError> {
    let inserted = tx.execute(
        "INSERT INTO resources(uid,document) SELECT ?1,?2
         WHERE NOT EXISTS(SELECT 1 FROM retired_resources WHERE uid=?1)
         ON CONFLICT(uid) DO NOTHING",
        params![row.uid.to_string(), serde_json::to_string(row)?],
    )?;
    if inserted != 1 {
        return Err(ResourceError::Rejected(Rejection::Conflict));
    }
    Ok(())
}

pub(super) fn write(
    tx: &Transaction<'_>,
    row: &Resource,
    expected: u64,
    op: Transition,
) -> Result<(), ResourceError> {
    let uid = row.uid;
    let affected = match op {
        Transition::Unchanged => return Ok(()),
        Transition::Modified => tx.execute(
            "UPDATE resources SET document=?3 WHERE uid=?1 AND resource_version=?2",
            params![uid.to_string(), expected, serde_json::to_string(&row)?],
        )?,
        Transition::Deleted => tx.execute(
            "DELETE FROM resources WHERE uid=?1 AND resource_version=?2",
            params![uid.to_string(), expected],
        )?,
    };
    if affected != 1 {
        return Err(ResourceError::Rejected(Rejection::Conflict));
    }
    Ok(())
}

impl Store {
    pub fn create_resource(
        &mut self,
        kind: String,
        owner: MachineId,
        workspace: WorkspaceId,
        name: String,
        spec: Spec,
    ) -> Result<Resource, ResourceError> {
        lifecycle::check_generic(&spec)?;
        let row = Resource::new(
            Uuid::now_v7(),
            kind,
            owner,
            workspace,
            name,
            spec,
            now_ms() as i64,
        )
        .map_err(ResourceError::Rejected)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        insert(&tx, &row)?;
        tx.commit()?;
        Ok(row)
    }

    pub fn resource(&self, uid: Uuid) -> Result<Resource, ResourceError> {
        read(&self.conn, uid)
    }

    pub fn change_resource(
        &mut self,
        uid: Uuid,
        authority: &MachineId,
        expected: u64,
        change: Mutation,
    ) -> Result<(Resource, Transition), ResourceError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = apply(&tx, uid, authority, expected, change)?;
        tx.commit()?;
        Ok(result)
    }
}
