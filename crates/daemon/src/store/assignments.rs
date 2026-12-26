//! Placement offers on the origin machine and durable pull-wait records on the destination
//! machine (P16a, #161, A10/A15/A32/A33).
//!
//! Origin A publishes `Assignment` resources into `resources` with `spec.poimen_assignment = "v1"`
//! and `spec.target = <destination>`. A SQLite partial `UNIQUE` index (`one_active_assignment`)
//! enforces at most one active assignment per `(run_uid, node_uid)` under concurrent placement
//! decisions. Destination B tracks local quota/capacity waits in `pull_waits` without foreign keys
//! to A's database.
use super::peers::MAX_PEER_QUOTA_MIB;
use super::{Receipt, ResourceCommand, ResourceError, Store, db_err, now_ms, resources};
use poimen_domain::resource::{Mutation, Rejection, Resource, Spec, Status, Transition};
use poimen_domain::topology::MachineId;
use rusqlite::{ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::io;
use uuid::Uuid;

pub const ASSIGNMENT_KIND: &str = "Assignment";
pub const ASSIGNMENT_MARK: &str = "poimen_assignment";
pub const ASSIGNMENT_VERSION: &str = "v1";

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS pull_waits (
        origin TEXT NOT NULL,
        assignment_uid TEXT NOT NULL,
        observed_version INTEGER NOT NULL CHECK (observed_version > 0),
        memory_bytes INTEGER NOT NULL CHECK (memory_bytes > 0),
        reason TEXT NOT NULL,
        updated_at_ms INTEGER NOT NULL,
        PRIMARY KEY (origin, assignment_uid)
    ) STRICT;
";

/// Lifecycle phases of a delegated `Assignment` (A12 / `control.sql`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentPhase {
    Offered,
    Claimed,
    Committed,
    CancelPending,
    Closed,
    Expired,
}

impl AssignmentPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Offered => "offered",
            Self::Claimed => "claimed",
            Self::Committed => "committed",
            Self::CancelPending => "cancel_pending",
            Self::Closed => "closed",
            Self::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "offered" => Some(Self::Offered),
            "claimed" => Some(Self::Claimed),
            "committed" => Some(Self::Committed),
            "cancel_pending" => Some(Self::CancelPending),
            "closed" => Some(Self::Closed),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Expired)
    }
}

/// Authoritative `spec` stored inside an `Assignment` resource document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignmentSpec {
    pub poimen_assignment: String,
    pub run_uid: Uuid,
    pub node_uid: Uuid,
    pub target: String,
    pub memory_bytes: u64,
    pub cpu_millis: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_revision: Option<String>,
}

/// Origin-side command payload for publishing one node assignment offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignmentOffer {
    pub uid: Uuid,
    pub workspace: String,
    pub name: String,
    pub run_uid: Uuid,
    pub node_uid: Uuid,
    pub target: String,
    pub memory_bytes: u64,
    pub cpu_millis: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_revision: Option<String>,
}

/// Origin-side command payload for transitioning an active `Assignment` to a terminal phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishAssignment {
    pub uid: Uuid,
    pub expected_version: u64,
    pub phase: AssignmentPhase,
    pub reason: String,
}

/// Destination-side durable wait record persisted when an offered assignment cannot yet be
/// claimed locally (zero quota, quota exceeded, or insufficient/unknown local capacity).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullWait {
    pub origin: String,
    pub assignment_uid: Uuid,
    pub observed_version: u64,
    pub memory_bytes: u64,
    pub reason: String,
    pub updated_at_ms: i64,
}

const MAX_ASSIGNMENT_MEMORY_BYTES: u64 = MAX_PEER_QUOTA_MIB * 1024 * 1024;

fn valid_target(raw: &str) -> bool {
    MachineId::parse(raw).is_ok()
}

/// Parse and validate an `Assignment` resource's authoritative spec.
pub fn parse_assignment(resource: &Resource) -> Result<AssignmentSpec, ResourceError> {
    if resource.kind != ASSIGNMENT_KIND {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    let spec: AssignmentSpec = serde_json::from_value(resource.spec.clone().into())?;
    if spec.poimen_assignment != ASSIGNMENT_VERSION
        || !valid_target(&spec.target)
        || spec.memory_bytes == 0
        || spec.memory_bytes > MAX_ASSIGNMENT_MEMORY_BYTES
    {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    Ok(spec)
}

pub(super) fn stage_offer(
    tx: &Transaction<'_>,
    authority: &MachineId,
    offer: AssignmentOffer,
) -> Result<Resource, ResourceError> {
    if !valid_target(&offer.target)
        || offer.memory_bytes == 0
        || offer.memory_bytes > MAX_ASSIGNMENT_MEMORY_BYTES
        || offer.run_uid.is_nil()
        || offer.node_uid.is_nil()
    {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    let workspace = offer
        .workspace
        .parse()
        .map_err(|_| ResourceError::Rejected(Rejection::Invalid))?;
    let spec_struct = AssignmentSpec {
        poimen_assignment: ASSIGNMENT_VERSION.into(),
        run_uid: offer.run_uid,
        node_uid: offer.node_uid,
        target: offer.target,
        memory_bytes: offer.memory_bytes,
        cpu_millis: offer.cpu_millis,
        input_revision: offer.input_revision,
    };
    let spec: Spec = serde_json::from_value(serde_json::to_value(&spec_struct)?)?;
    let now = now_ms() as i64;
    let mut row = Resource::new(
        offer.uid,
        ASSIGNMENT_KIND.into(),
        authority.clone(),
        workspace,
        offer.name,
        spec,
        now,
    )
    .map_err(ResourceError::Rejected)?;
    row.status = Status {
        phase: AssignmentPhase::Offered.as_str().into(),
        observed_generation: row.generation,
        conditions: vec![],
        reason: "offered".into(),
        updated_at: now,
    };
    if serde_json::to_vec(&row)?.len() > poimen_protocol::MAX_FRAME_LEN - 1024 {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    match resources::insert(tx, &row) {
        Ok(()) => Ok(row),
        Err(ResourceError::Database(rusqlite::Error::SqliteFailure(err, _)))
            if err.code == ErrorCode::ConstraintViolation =>
        {
            Err(ResourceError::Rejected(Rejection::Conflict))
        }
        Err(err) => Err(err),
    }
}

pub(super) fn stage_finish(
    tx: &Transaction<'_>,
    authority: &MachineId,
    uid: Uuid,
    expected_version: u64,
    phase: AssignmentPhase,
    reason: String,
) -> Result<(Resource, Transition), ResourceError> {
    if !phase.is_terminal() || reason.trim().is_empty() {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    let current = resources::read(tx, uid)?;
    let _ = parse_assignment(&current)?;
    if current.owner_machine != authority.as_str() {
        return Err(ResourceError::Rejected(Rejection::WrongOwner));
    }
    if current.resource_version != expected_version {
        return Err(ResourceError::Rejected(Rejection::Conflict));
    }
    let current_phase = AssignmentPhase::parse(&current.status.phase)
        .ok_or(ResourceError::Rejected(Rejection::Invalid))?;
    if current_phase.is_terminal() {
        return Err(ResourceError::Rejected(Rejection::Conflict));
    }
    let now = now_ms() as i64;
    let status = Status {
        phase: phase.as_str().into(),
        observed_generation: current.generation,
        conditions: current.status.conditions.clone(),
        reason,
        updated_at: now,
    };
    let (next, op) = current
        .transition(authority, expected_version, Mutation::Observe(status), now)
        .map_err(ResourceError::Rejected)?;
    resources::write(tx, &next, expected_version, op)?;
    Ok((next, op))
}

impl Store {
    /// Publish an offered `Assignment` for `(run_uid, node_uid)` targeting `offer.target`.
    ///
    /// Idempotent by `(actor, request_id)`. If another active `Assignment` already exists for
    /// `(run_uid, node_uid)`, SQLite's `one_active_assignment` partial unique index rejects the
    /// second placement with `ResourceError::Rejected(Rejection::Conflict)`.
    pub fn offer_assignment(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority: &MachineId,
        offer: AssignmentOffer,
    ) -> Result<Receipt, ResourceError> {
        let notify = MachineId::parse(&offer.target)
            .map_err(|_| ResourceError::Rejected(Rejection::Invalid))?;
        self.commit_resource(
            actor,
            request_id,
            authority,
            ResourceCommand::OfferAssignment(offer),
            Some(&notify),
        )
    }

    /// Transition an active `Assignment` to a terminal phase (`closed` or `expired`), releasing
    /// the `(run_uid, node_uid)` slot for a later placement offer.
    pub fn finish_assignment(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority: &MachineId,
        finish: FinishAssignment,
    ) -> Result<Receipt, ResourceError> {
        self.commit_resource(
            actor,
            request_id,
            authority,
            ResourceCommand::FinishAssignment {
                uid: finish.uid,
                expected_version: finish.expected_version,
                phase: finish.phase,
                reason: finish.reason,
            },
            None,
        )
    }

    /// Origin-side pre-claim authorization guard (A15/A26): only the machine named in
    /// `spec.target` may claim an offered assignment at `expected_version`. Any other peer (such
    /// as a third machine C) is refused with `Rejection::WrongOwner` (`forbidden`).
    pub fn authorize_assignment_claim(
        &self,
        uid: Uuid,
        requester_peer: &str,
        expected_version: u64,
    ) -> Result<AssignmentSpec, ResourceError> {
        let resource = self.resource(uid)?;
        let spec = parse_assignment(&resource)?;
        if spec.target != requester_peer {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        if resource.deletion_timestamp.is_some()
            || resource.status.phase != AssignmentPhase::Offered.as_str()
            || resource.resource_version != expected_version
        {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }
        Ok(spec)
    }

    /// Compact historical `changes` rows for `origin`, retaining only the trailing `keep_tail`
    /// sequence numbers and advancing `stream_head.floor` atomically. Existing cursors older than
    /// the new floor receive `cursor_expired` and must relist from `resources`.
    pub fn compact_changes(&mut self, origin: &str, keep_tail: u64) -> io::Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let head: Option<(String, u64, u64)> = tx
            .query_row(
                "SELECT incarnation,seq,floor FROM stream_head WHERE origin=?1",
                [origin],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((incarnation, seq, old_floor)) = head else {
            tx.commit().map_err(db_err)?;
            return Ok(0);
        };
        let new_floor = seq.saturating_sub(keep_tail).max(old_floor);
        tx.execute(
            "UPDATE stream_head SET floor=?2 WHERE origin=?1 AND incarnation=?3",
            params![origin, new_floor, incarnation],
        )
        .map_err(db_err)?;
        let removed = tx
            .execute(
                "DELETE FROM changes WHERE origin=?1 AND incarnation=?2 AND seq<=?3",
                params![origin, incarnation, new_floor],
            )
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(removed)
    }

    /// Persist or update a local destination-side pull wait for `(origin, assignment_uid)`.
    pub fn record_pull_wait(&self, wait: &PullWait) -> io::Result<()> {
        if wait.origin.trim().is_empty()
            || wait.observed_version == 0
            || wait.memory_bytes == 0
            || wait.reason.trim().is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid pull wait record",
            ));
        }
        self.conn
            .execute(
                "INSERT INTO pull_waits(origin,assignment_uid,observed_version,memory_bytes,reason,updated_at_ms)
                 VALUES(?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(origin,assignment_uid) DO UPDATE SET
                   observed_version=excluded.observed_version,
                   memory_bytes=excluded.memory_bytes,
                   reason=excluded.reason,
                   updated_at_ms=excluded.updated_at_ms",
                params![
                    wait.origin,
                    wait.assignment_uid.to_string(),
                    wait.observed_version as i64,
                    wait.memory_bytes as i64,
                    wait.reason,
                    wait.updated_at_ms,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn clear_pull_wait(&self, origin: &str, assignment_uid: Uuid) -> io::Result<bool> {
        let removed = self
            .conn
            .execute(
                "DELETE FROM pull_waits WHERE origin=?1 AND assignment_uid=?2",
                params![origin, assignment_uid.to_string()],
            )
            .map_err(db_err)?;
        Ok(removed > 0)
    }

    pub fn clear_pull_waits_for_origin(&self, origin: &str) -> io::Result<usize> {
        self.conn
            .execute("DELETE FROM pull_waits WHERE origin=?1", [origin])
            .map_err(db_err)
    }

    pub fn pull_wait(&self, origin: &str, assignment_uid: Uuid) -> io::Result<Option<PullWait>> {
        self.conn
            .query_row(
                "SELECT origin,assignment_uid,observed_version,memory_bytes,reason,updated_at_ms
                 FROM pull_waits WHERE origin=?1 AND assignment_uid=?2",
                params![origin, assignment_uid.to_string()],
                row_to_pull_wait,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn pull_waits(&self, origin: Option<&str>) -> io::Result<Vec<PullWait>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT origin,assignment_uid,observed_version,memory_bytes,reason,updated_at_ms
                 FROM pull_waits WHERE (?1 IS NULL OR origin=?1)
                 ORDER BY origin,assignment_uid",
            )
            .map_err(db_err)?;
        let rows = stmt.query_map([origin], row_to_pull_wait).map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }
}

fn row_to_pull_wait(row: &rusqlite::Row<'_>) -> rusqlite::Result<PullWait> {
    let raw_uid: String = row.get(1)?;
    let assignment_uid = Uuid::parse_str(&raw_uid).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(PullWait {
        origin: row.get(0)?,
        assignment_uid,
        observed_version: row.get::<_, i64>(2)? as u64,
        memory_bytes: row.get::<_, i64>(3)? as u64,
        reason: row.get(4)?,
        updated_at_ms: row.get(5)?,
    })
}
