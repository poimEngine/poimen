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
use sha2::{Digest, Sha256};
use std::io;
use uuid::{Uuid, Variant};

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

    -- Origin-side fencing & commitment state (P18, #163, A12/A15/A16, control.sql).
    CREATE TABLE IF NOT EXISTS node_fences (
        run_uid TEXT NOT NULL,
        node_uid TEXT NOT NULL,
        last_fence INTEGER NOT NULL DEFAULT 0 CHECK (last_fence >= 0),
        PRIMARY KEY (run_uid, node_uid)
    ) STRICT;

    CREATE TABLE IF NOT EXISTS assignment_claims (
        uid TEXT PRIMARY KEY REFERENCES resources(uid),
        run_uid TEXT NOT NULL,
        node_uid TEXT NOT NULL,
        destination TEXT NOT NULL,
        attempt_uid TEXT UNIQUE,
        fence INTEGER,
        claim_until_ms INTEGER,
        phase TEXT NOT NULL CHECK (phase IN
            ('offered','claimed','committed','cancel_pending','closed','expired')),
        FOREIGN KEY (run_uid, node_uid) REFERENCES node_fences(run_uid, node_uid),
        UNIQUE (run_uid, node_uid, fence),
        CHECK (phase NOT IN ('claimed','committed','cancel_pending')
                OR (attempt_uid IS NOT NULL AND fence IS NOT NULL AND fence > 0)),
        CHECK (phase <> 'claimed' OR claim_until_ms IS NOT NULL)
    ) STRICT;

    CREATE TRIGGER IF NOT EXISTS commitment_guard BEFORE UPDATE ON assignment_claims
    WHEN OLD.phase IN ('committed','cancel_pending') AND (
        NEW.phase NOT IN ('committed','cancel_pending','closed')
        OR (OLD.phase = 'cancel_pending' AND NEW.phase = 'committed')
        OR NEW.attempt_uid IS NOT OLD.attempt_uid OR NEW.fence IS NOT OLD.fence
        OR NEW.destination <> OLD.destination OR NEW.run_uid <> OLD.run_uid OR NEW.node_uid <> OLD.node_uid)
    BEGIN
        SELECT RAISE(ABORT, 'commitment_locked');
    END;

    -- Destination-side local reservations and attempts (no foreign keys to origin DB).
    CREATE TABLE IF NOT EXISTS remote_reservations (
        attempt_uid TEXT PRIMARY KEY,
        assignment_uid TEXT NOT NULL,
        origin TEXT NOT NULL,
        bytes INTEGER NOT NULL CHECK (bytes > 0),
        cpu_millis INTEGER NOT NULL CHECK (cpu_millis >= 0),
        expires_at_ms INTEGER NOT NULL,
        phase TEXT NOT NULL CHECK (phase IN ('held','consumed','released'))
    ) STRICT;

    CREATE TABLE IF NOT EXISTS remote_attempts (
        attempt_uid TEXT PRIMARY KEY,
        origin TEXT NOT NULL,
        assignment_uid TEXT NOT NULL,
        fence INTEGER NOT NULL CHECK (fence > 0),
        commit_request_id TEXT NOT NULL,
        holder_uid TEXT UNIQUE,
        phase TEXT NOT NULL CHECK (phase IN
            ('claiming','committed','spawn_intended','running','failed_before_start','finished','ambiguous')),
        UNIQUE (assignment_uid, fence)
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

/// Origin-side command payload for closing or expiring an unclaimed offer.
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
        Ok(()) => {
            tx.execute(
                "INSERT OR IGNORE INTO node_fences(run_uid,node_uid,last_fence) VALUES(?1,?2,0)",
                params![
                    spec_struct.run_uid.to_string(),
                    spec_struct.node_uid.to_string()
                ],
            )?;
            tx.execute(
                "INSERT INTO assignment_claims(uid,run_uid,node_uid,destination,attempt_uid,fence,claim_until_ms,phase)
                 VALUES(?1,?2,?3,?4,NULL,NULL,NULL,'offered')",
                params![
                    row.uid.to_string(),
                    spec_struct.run_uid.to_string(),
                    spec_struct.node_uid.to_string(),
                    spec_struct.target,
                ],
            )?;
            Ok(row)
        }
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
    // Once fenced, only the cancellation/stop and result paths can prove safe release.
    if current_phase != AssignmentPhase::Offered {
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
    tx.execute(
        "UPDATE assignment_claims SET phase=?2 WHERE uid=?1",
        params![uid.to_string(), phase.as_str()],
    )?;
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

    /// Transition an unclaimed offer to a terminal phase (`closed` or `expired`), releasing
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

/// Origin-side request to cancel an `Assignment` (P18a, #164, A15/A16/A32).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelAssignment {
    pub uid: Uuid,
    pub expected_version: u64,
    pub reason: String,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelOutcome {
    pub uid: Uuid,
    pub phase: AssignmentPhase,
    pub resource_version: u64,
}

/// Destination-side acknowledgement that a `cancel_pending` attempt has stopped cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckAssignmentStop {
    pub uid: Uuid,
    pub requester_peer: String,
    pub expected_version: u64,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopAckReceipt {
    pub uid: Uuid,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub resource_version: u64,
}

/// Summary of an origin-side `assignment_claims` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignmentClaimRecord {
    pub uid: Uuid,
    pub run_uid: Uuid,
    pub node_uid: Uuid,
    pub destination: String,
    pub attempt_uid: Option<Uuid>,
    pub fence: Option<u64>,
    pub claim_until_ms: Option<i64>,
    pub phase: AssignmentPhase,
}

/// Default claim preparation window on origin A (30 s, A15).
pub const DEFAULT_CLAIM_TTL_MS: i64 = 30_000;

/// Origin-side request to claim an offered (or claim-expired) `Assignment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimAssignment {
    pub uid: Uuid,
    pub requester_peer: String,
    pub expected_version: u64,
    pub attempt_uid: Uuid,
    pub claim_ttl_ms: i64,
    pub now_ms: i64,
}

/// Idempotent receipt returned by origin A when a claim succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimReceipt {
    pub uid: Uuid,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub resource_version: u64,
    pub claim_until_ms: i64,
}

/// Origin-side request to irrevocably commit start for a claimed `Assignment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitStart {
    pub uid: Uuid,
    pub requester_peer: String,
    pub expected_version: u64,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub now_ms: i64,
}

/// Idempotent receipt returned by origin A when `commit_start` succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitStartReceipt {
    pub uid: Uuid,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub resource_version: u64,
}

/// Destination-side local capacity reservation (`remote_reservations`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteReservation {
    pub attempt_uid: Uuid,
    pub assignment_uid: Uuid,
    pub origin: String,
    pub bytes: u64,
    pub cpu_millis: u32,
    pub expires_at_ms: i64,
    pub phase: String,
}

/// Destination-side durable attempt lifecycle (`remote_attempts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteAttemptPhase {
    Claiming,
    Committed,
    SpawnIntended,
    Running,
    FailedBeforeStart,
    Finished,
    Ambiguous,
}

impl RemoteAttemptPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claiming => "claiming",
            Self::Committed => "committed",
            Self::SpawnIntended => "spawn_intended",
            Self::Running => "running",
            Self::FailedBeforeStart => "failed_before_start",
            Self::Finished => "finished",
            Self::Ambiguous => "ambiguous",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "claiming" => Some(Self::Claiming),
            "committed" => Some(Self::Committed),
            "spawn_intended" => Some(Self::SpawnIntended),
            "running" => Some(Self::Running),
            "failed_before_start" => Some(Self::FailedBeforeStart),
            "finished" => Some(Self::Finished),
            "ambiguous" => Some(Self::Ambiguous),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAttempt {
    pub attempt_uid: Uuid,
    pub origin: String,
    pub assignment_uid: Uuid,
    pub fence: u64,
    pub commit_request_id: Uuid,
    pub holder_uid: Option<String>,
    pub phase: RemoteAttemptPhase,
}

fn check_effect_key(actor: &str, request_id: Uuid) -> Result<(), ResourceError> {
    if actor.trim().is_empty()
        || request_id.get_version_num() != 7
        || request_id.get_variant() != Variant::RFC4122
    {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    Ok(())
}

fn effect_digest(value: &serde_json::Value) -> Result<String, ResourceError> {
    let mut v = value.clone();
    v.sort_all_objects();
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&v)?)))
}

impl Store {
    /// Origin A: atomically claim an `Assignment` on behalf of `claim.requester_peer`, allocating
    /// a strictly increasing `fence` for `(run_uid, node_uid)`. Idempotent by `(actor, request_id)`.
    pub fn claim_assignment(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority: &MachineId,
        claim: ClaimAssignment,
    ) -> Result<ClaimReceipt, ResourceError> {
        check_effect_key(actor, request_id)?;
        if claim.attempt_uid.get_version_num() != 7
            || claim.attempt_uid.get_variant() != Variant::RFC4122
            || claim.claim_ttl_ms <= 0
            || claim.now_ms < 0
        {
            return Err(ResourceError::Rejected(Rejection::Invalid));
        }
        let digest = effect_digest(&serde_json::to_value((
            "claim-v1",
            authority.as_str(),
            claim.uid,
            &claim.requester_peer,
            claim.expected_version,
            claim.attempt_uid,
        ))?)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let req_key = request_id.to_string();
        if let Some((old_digest, receipt_json)) = tx
            .query_row(
                "SELECT args_digest,receipt FROM effects WHERE actor=?1 AND request_id=?2",
                params![actor, &req_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            if old_digest != digest {
                return Err(ResourceError::IdempotencyConflict);
            }
            return Ok(serde_json::from_str(&receipt_json)?);
        }

        let current = resources::read(&tx, claim.uid)?;
        let spec = parse_assignment(&current)?;
        if current.owner_machine != authority.as_str() || spec.target != claim.requester_peer {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        if current.deletion_timestamp.is_some()
            || current.resource_version != claim.expected_version
        {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }
        let (cur_phase, cur_claim_until): (String, Option<i64>) = tx.query_row(
            "SELECT phase,claim_until_ms FROM assignment_claims WHERE uid=?1",
            [claim.uid.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let can_claim = match cur_phase.as_str() {
            "offered" => true,
            "claimed" => cur_claim_until.is_some_and(|until| claim.now_ms > until),
            _ => false,
        };
        if !can_claim {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }

        tx.execute(
            "UPDATE node_fences SET last_fence=last_fence+1 WHERE run_uid=?1 AND node_uid=?2",
            params![spec.run_uid.to_string(), spec.node_uid.to_string()],
        )?;
        let fence: u64 = tx.query_row(
            "SELECT last_fence FROM node_fences WHERE run_uid=?1 AND node_uid=?2",
            params![spec.run_uid.to_string(), spec.node_uid.to_string()],
            |r| r.get(0),
        )?;
        let claim_until_ms = claim
            .now_ms
            .checked_add(claim.claim_ttl_ms)
            .ok_or(ResourceError::Rejected(Rejection::Invalid))?;

        let status = Status {
            phase: AssignmentPhase::Claimed.as_str().into(),
            observed_generation: current.generation,
            conditions: current.status.conditions.clone(),
            reason: format!("claimed:fence={fence}"),
            updated_at: claim.now_ms,
        };
        let (next, op) = current
            .transition(
                authority,
                claim.expected_version,
                Mutation::Observe(status),
                claim.now_ms,
            )
            .map_err(ResourceError::Rejected)?;
        resources::write(&tx, &next, claim.expected_version, op)?;
        let update_res = tx.execute(
            "UPDATE assignment_claims SET attempt_uid=?2,fence=?3,claim_until_ms=?4,phase='claimed'
             WHERE uid=?1",
            params![
                claim.uid.to_string(),
                claim.attempt_uid.to_string(),
                fence as i64,
                claim_until_ms,
            ],
        );
        match update_res {
            Ok(1) => {}
            Ok(_) => return Err(ResourceError::Rejected(Rejection::Conflict)),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == ErrorCode::ConstraintViolation =>
            {
                return Err(ResourceError::Rejected(Rejection::Conflict));
            }
            Err(e) => return Err(ResourceError::Database(e)),
        }

        let receipt = ClaimReceipt {
            uid: claim.uid,
            attempt_uid: claim.attempt_uid,
            fence,
            resource_version: next.resource_version,
            claim_until_ms,
        };
        tx.execute(
            "INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
            params![actor, req_key, digest, serde_json::to_string(&receipt)?],
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    /// Origin A: irrevocably commit start for a claimed `Assignment`. Enforces A's clock
    /// (`commit.now_ms <= claim_until_ms`), matching `attempt_uid` and `fence`, and locks the
    /// commitment under `commitment_guard`. Idempotent by `(actor, request_id)`.
    pub fn commit_assignment_start(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority: &MachineId,
        commit: CommitStart,
    ) -> Result<CommitStartReceipt, ResourceError> {
        check_effect_key(actor, request_id)?;
        if commit.fence == 0 || commit.now_ms < 0 {
            return Err(ResourceError::Rejected(Rejection::Invalid));
        }
        let digest = effect_digest(&serde_json::to_value((
            "commit-start-v1",
            authority.as_str(),
            commit.uid,
            &commit.requester_peer,
            commit.expected_version,
            commit.attempt_uid,
            commit.fence,
        ))?)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let req_key = request_id.to_string();
        if let Some((old_digest, receipt_json)) = tx
            .query_row(
                "SELECT args_digest,receipt FROM effects WHERE actor=?1 AND request_id=?2",
                params![actor, &req_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            if old_digest != digest {
                return Err(ResourceError::IdempotencyConflict);
            }
            return Ok(serde_json::from_str(&receipt_json)?);
        }

        let current = resources::read(&tx, commit.uid)?;
        let spec = parse_assignment(&current)?;
        if current.owner_machine != authority.as_str() || spec.target != commit.requester_peer {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        if current.deletion_timestamp.is_some()
            || current.resource_version != commit.expected_version
        {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }
        let (cur_phase, cur_attempt, cur_fence, cur_until): (
            String,
            Option<String>,
            Option<i64>,
            Option<i64>,
        ) = tx.query_row(
            "SELECT phase,attempt_uid,fence,claim_until_ms FROM assignment_claims WHERE uid=?1",
            [commit.uid.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        if cur_phase != "claimed"
            || cur_attempt.as_deref() != Some(&commit.attempt_uid.to_string())
            || cur_fence != Some(commit.fence as i64)
        {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }
        // A's clock decides whether the claim window is still valid (A16).
        if cur_until.is_none_or(|until| commit.now_ms > until) {
            return Err(ResourceError::DeadlineExpired);
        }

        let status = Status {
            phase: AssignmentPhase::Committed.as_str().into(),
            observed_generation: current.generation,
            conditions: current.status.conditions.clone(),
            reason: format!("committed:fence={}", commit.fence),
            updated_at: commit.now_ms,
        };
        let (next, op) = current
            .transition(
                authority,
                commit.expected_version,
                Mutation::Observe(status),
                commit.now_ms,
            )
            .map_err(ResourceError::Rejected)?;
        resources::write(&tx, &next, commit.expected_version, op)?;
        tx.execute(
            "UPDATE assignment_claims SET phase='committed',claim_until_ms=NULL WHERE uid=?1",
            [commit.uid.to_string()],
        )?;

        let receipt = CommitStartReceipt {
            uid: commit.uid,
            attempt_uid: commit.attempt_uid,
            fence: commit.fence,
            resource_version: next.resource_version,
        };
        tx.execute(
            "INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
            params![actor, req_key, digest, serde_json::to_string(&receipt)?],
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    /// Origin A: cancel an `Assignment` (P18a, #164, A16/A32).
    ///
    /// - Before commitment (`offered` or `claimed`): transitions directly to `closed`, preventing
    ///   any later `claim` or `commit_start`.
    /// - After commitment (`committed`): transitions to `cancel_pending`, keeping `attempt_uid`
    ///   and `fence` locked until destination B confirms stop via [`Store::acknowledge_assignment_stop`].
    pub fn request_assignment_cancel(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority: &MachineId,
        cancel: CancelAssignment,
    ) -> Result<CancelOutcome, ResourceError> {
        check_effect_key(actor, request_id)?;
        if cancel.reason.trim().is_empty() || cancel.now_ms < 0 {
            return Err(ResourceError::Rejected(Rejection::Invalid));
        }
        let digest = effect_digest(&serde_json::to_value((
            "cancel-assignment-v1",
            authority.as_str(),
            cancel.uid,
            cancel.expected_version,
            &cancel.reason,
        ))?)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let req_key = request_id.to_string();
        if let Some((old_digest, receipt_json)) = tx
            .query_row(
                "SELECT args_digest,receipt FROM effects WHERE actor=?1 AND request_id=?2",
                params![actor, &req_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            if old_digest != digest {
                return Err(ResourceError::IdempotencyConflict);
            }
            return Ok(serde_json::from_str(&receipt_json)?);
        }

        let current = resources::read(&tx, cancel.uid)?;
        let _ = parse_assignment(&current)?;
        if current.owner_machine != authority.as_str() {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        if current.resource_version != cancel.expected_version {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }
        let cur_phase_raw: String = tx.query_row(
            "SELECT phase FROM assignment_claims WHERE uid=?1",
            [cancel.uid.to_string()],
            |r| r.get(0),
        )?;
        let next_phase = match cur_phase_raw.as_str() {
            "offered" | "claimed" => AssignmentPhase::Closed,
            "committed" => AssignmentPhase::CancelPending,
            _ => return Err(ResourceError::Rejected(Rejection::Conflict)),
        };

        let status = Status {
            phase: next_phase.as_str().into(),
            observed_generation: current.generation,
            conditions: current.status.conditions.clone(),
            reason: cancel.reason,
            updated_at: cancel.now_ms,
        };
        let (next, op) = current
            .transition(
                authority,
                cancel.expected_version,
                Mutation::Observe(status),
                cancel.now_ms,
            )
            .map_err(ResourceError::Rejected)?;
        resources::write(&tx, &next, cancel.expected_version, op)?;
        tx.execute(
            "UPDATE assignment_claims SET phase=?2,claim_until_ms=NULL WHERE uid=?1",
            params![cancel.uid.to_string(), next_phase.as_str()],
        )?;

        let outcome = CancelOutcome {
            uid: cancel.uid,
            phase: next_phase,
            resource_version: next.resource_version,
        };
        tx.execute(
            "INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
            params![actor, req_key, digest, serde_json::to_string(&outcome)?],
        )?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Origin A: accept stop acknowledgement from the committed destination for a `cancel_pending`
    /// assignment, transitioning it to terminal `closed` and freeing `(run_uid, node_uid)`.
    pub fn acknowledge_assignment_stop(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority: &MachineId,
        ack: AckAssignmentStop,
    ) -> Result<StopAckReceipt, ResourceError> {
        check_effect_key(actor, request_id)?;
        if ack.fence == 0 || ack.now_ms < 0 {
            return Err(ResourceError::Rejected(Rejection::Invalid));
        }
        let digest = effect_digest(&serde_json::to_value((
            "ack-stop-v1",
            authority.as_str(),
            ack.uid,
            &ack.requester_peer,
            ack.expected_version,
            ack.attempt_uid,
            ack.fence,
        ))?)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let req_key = request_id.to_string();
        if let Some((old_digest, receipt_json)) = tx
            .query_row(
                "SELECT args_digest,receipt FROM effects WHERE actor=?1 AND request_id=?2",
                params![actor, &req_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            if old_digest != digest {
                return Err(ResourceError::IdempotencyConflict);
            }
            return Ok(serde_json::from_str(&receipt_json)?);
        }

        let current = resources::read(&tx, ack.uid)?;
        let spec = parse_assignment(&current)?;
        if current.owner_machine != authority.as_str() || spec.target != ack.requester_peer {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        if current.resource_version != ack.expected_version {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }
        let (cur_phase, cur_attempt, cur_fence): (String, Option<String>, Option<i64>) = tx
            .query_row(
                "SELECT phase,attempt_uid,fence FROM assignment_claims WHERE uid=?1",
                [ack.uid.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        if cur_phase != "cancel_pending"
            || cur_attempt.as_deref() != Some(&ack.attempt_uid.to_string())
            || cur_fence != Some(ack.fence as i64)
        {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }

        let status = Status {
            phase: AssignmentPhase::Closed.as_str().into(),
            observed_generation: current.generation,
            conditions: current.status.conditions.clone(),
            reason: format!("cancelled_acked:fence={}", ack.fence),
            updated_at: ack.now_ms,
        };
        let (next, op) = current
            .transition(
                authority,
                ack.expected_version,
                Mutation::Observe(status),
                ack.now_ms,
            )
            .map_err(ResourceError::Rejected)?;
        resources::write(&tx, &next, ack.expected_version, op)?;
        tx.execute(
            "UPDATE assignment_claims SET phase='closed' WHERE uid=?1",
            [ack.uid.to_string()],
        )?;

        let receipt = StopAckReceipt {
            uid: ack.uid,
            attempt_uid: ack.attempt_uid,
            fence: ack.fence,
            resource_version: next.resource_version,
        };
        tx.execute(
            "INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
            params![actor, req_key, digest, serde_json::to_string(&receipt)?],
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    /// Origin A: read the authoritative `assignment_claims` row for `uid`.
    pub fn assignment_claim_record(
        &self,
        uid: Uuid,
    ) -> Result<Option<AssignmentClaimRecord>, ResourceError> {
        let row = self
            .conn
            .query_row(
                "SELECT uid,run_uid,node_uid,destination,attempt_uid,fence,claim_until_ms,phase
                 FROM assignment_claims WHERE uid=?1",
                [uid.to_string()],
                |r| {
                    let parse_u = |col: usize, raw: String| {
                        Uuid::parse_str(&raw).map_err(|e| {
                            rusqlite::Error::FromSqlConversionFailure(
                                col,
                                rusqlite::types::Type::Text,
                                Box::new(e),
                            )
                        })
                    };
                    let uid = parse_u(0, r.get(0)?)?;
                    let run_uid = parse_u(1, r.get(1)?)?;
                    let node_uid = parse_u(2, r.get(2)?)?;
                    let attempt_uid = r
                        .get::<_, Option<String>>(4)?
                        .map(|s| parse_u(4, s))
                        .transpose()?;
                    let phase_raw: String = r.get(7)?;
                    let phase = AssignmentPhase::parse(&phase_raw).ok_or_else(|| {
                        rusqlite::Error::FromSqlConversionFailure(
                            7,
                            rusqlite::types::Type::Text,
                            Box::new(io::Error::other("invalid assignment_claims phase")),
                        )
                    })?;
                    Ok(AssignmentClaimRecord {
                        uid,
                        run_uid,
                        node_uid,
                        destination: r.get(3)?,
                        attempt_uid,
                        fence: r.get::<_, Option<i64>>(5)?.map(|v| v as u64),
                        claim_until_ms: r.get(6)?,
                        phase,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Origin A: reconcile origin state after a complete shutdown/restart against destination B's
    /// preserved [`RemoteAttempt`] record (attempt UID, idempotency key, owner/destination).
    ///
    /// Verifies that the destination's preserved attempt matches A's locked assignment & idempotency
    /// receipt without creating any duplicate assignment or re-launching the measurement.
    pub fn reconcile_origin_from_peer_attempt(
        &self,
        authority: &MachineId,
        peer_id: &str,
        remote: &RemoteAttempt,
    ) -> Result<AssignmentClaimRecord, ResourceError> {
        if remote.origin != authority.as_str() {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        let rec = self
            .assignment_claim_record(remote.assignment_uid)?
            .ok_or(ResourceError::Missing)?;
        if rec.destination != peer_id {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        if rec.attempt_uid != Some(remote.attempt_uid) || rec.fence != Some(remote.fence) {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }
        // Confirm the commit_start idempotency receipt survived A's restart too.
        let Some((state, receipt_json)) =
            self.lookup_effect_receipt(peer_id, remote.commit_request_id)?
        else {
            return Err(ResourceError::Missing);
        };
        if state != "done" {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }
        let receipt: CommitStartReceipt = serde_json::from_str(&receipt_json)?;
        if receipt.uid != remote.assignment_uid
            || receipt.attempt_uid != remote.attempt_uid
            || receipt.fence != remote.fence
        {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }
        Ok(rec)
    }

    /// Limit quota accounting to live attempts. Do not scan completed launch history.
    pub(crate) fn active_remote_attempts(
        &self,
        origin: &str,
        now: i64,
    ) -> io::Result<Vec<RemoteAttempt>> {
        let mut stmt=self.conn.prepare(
            "SELECT a.attempt_uid,a.origin,a.assignment_uid,a.fence,a.commit_request_id,a.holder_uid,a.phase
            FROM remote_attempts a LEFT JOIN remote_reservations r USING(attempt_uid)
            WHERE a.origin=?1 AND a.phase NOT IN ('finished','failed_before_start')
            AND (a.phase!='claiming' OR r.expires_at_ms IS NULL OR r.expires_at_ms>=?2)
            LIMIT 1025").map_err(db_err)?;
        let attempts = stmt
            .query_map(params![origin, now], row_to_remote_attempt)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        if attempts.len() > super::peers::MAX_PEER_QUOTA_SESSIONS as usize {
            return Err(io::Error::other("live reservations exceed peer limit"));
        }
        Ok(attempts)
    }

    /// Destination B: list all preserved remote attempts owned by `origin` (survives both A and B
    /// restarts so A can reconcile against B without launching duplicates).
    pub fn remote_attempts_for_origin(&self, origin: &str) -> io::Result<Vec<RemoteAttempt>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT attempt_uid,origin,assignment_uid,fence,commit_request_id,holder_uid,phase
                 FROM remote_attempts WHERE origin=?1 ORDER BY fence ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([origin], row_to_remote_attempt)
            .map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    /// Origin A: recover a previously committed effect receipt for the SAME actor and `request_id`
    /// (`lookup_effect`, A16/A17/A32). Returns `None` if no effect was committed.
    pub fn lookup_effect_receipt(
        &self,
        actor: &str,
        request_id: Uuid,
    ) -> Result<Option<(String, String)>, ResourceError> {
        check_effect_key(actor, request_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT state,receipt FROM effects WHERE actor=?1 AND request_id=?2",
                params![actor, request_id.to_string()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(s, r)| r.map(|body| (s, body))))
    }

    // ---- Destination B durable reservation & attempt helpers ----

    pub fn hold_remote_reservation(&self, res: &RemoteReservation) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT INTO remote_reservations(attempt_uid,assignment_uid,origin,bytes,cpu_millis,expires_at_ms,phase)
                 VALUES(?1,?2,?3,?4,?5,?6,'held')
                 ON CONFLICT(attempt_uid) DO UPDATE SET
                   bytes=excluded.bytes,
                   cpu_millis=excluded.cpu_millis,
                   expires_at_ms=excluded.expires_at_ms,
                   phase='held'",
                params![
                    res.attempt_uid.to_string(),
                    res.assignment_uid.to_string(),
                    res.origin,
                    res.bytes as i64,
                    i64::from(res.cpu_millis),
                    res.expires_at_ms,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn remote_reservation(&self, attempt_uid: Uuid) -> io::Result<Option<RemoteReservation>> {
        self.conn
            .query_row(
                "SELECT attempt_uid,assignment_uid,origin,bytes,cpu_millis,expires_at_ms,phase
                 FROM remote_reservations WHERE attempt_uid=?1",
                [attempt_uid.to_string()],
                |r| {
                    let au = Uuid::parse_str(&r.get::<_, String>(0)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                    let asu = Uuid::parse_str(&r.get::<_, String>(1)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                    Ok(RemoteReservation {
                        attempt_uid: au,
                        assignment_uid: asu,
                        origin: r.get(2)?,
                        bytes: r.get::<_, i64>(3)? as u64,
                        cpu_millis: r.get::<_, i64>(4)? as u32,
                        expires_at_ms: r.get(5)?,
                        phase: r.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    pub fn set_remote_reservation_phase(&self, attempt_uid: Uuid, phase: &str) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE remote_reservations SET phase=?2 WHERE attempt_uid=?1",
                params![attempt_uid.to_string(), phase],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// Reserve once. A duplicate preparation must never overwrite an active reservation.
    pub(crate) fn prepare_remote_attempt(
        &self,
        attempt: &RemoteAttempt,
        res: &RemoteReservation,
    ) -> io::Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        self.record_remote_attempt(attempt)?;
        if self.remote_reservation(attempt.attempt_uid)?.is_some() {
            return Err(io::Error::other("remote reservation already exists"));
        }
        self.hold_remote_reservation(res)?;
        tx.commit().map_err(db_err)
    }

    pub fn record_remote_attempt(&self, attempt: &RemoteAttempt) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT INTO remote_attempts(attempt_uid,origin,assignment_uid,fence,commit_request_id,holder_uid,phase)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    attempt.attempt_uid.to_string(),
                    attempt.origin,
                    attempt.assignment_uid.to_string(),
                    attempt.fence as i64,
                    attempt.commit_request_id.to_string(),
                    attempt.holder_uid,
                    attempt.phase.as_str(),
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn remote_attempt_for_assignment(
        &self,
        origin: &str,
        assignment_uid: Uuid,
    ) -> io::Result<Option<RemoteAttempt>> {
        self.conn
            .query_row(
                "SELECT attempt_uid,origin,assignment_uid,fence,commit_request_id,holder_uid,phase
                 FROM remote_attempts WHERE origin=?1 AND assignment_uid=?2
                 ORDER BY fence DESC LIMIT 1",
                params![origin, assignment_uid.to_string()],
                row_to_remote_attempt,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn set_remote_attempt_phase(
        &self,
        attempt_uid: Uuid,
        phase: RemoteAttemptPhase,
    ) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE remote_attempts SET phase=?2 WHERE attempt_uid=?1",
                params![attempt_uid.to_string(), phase.as_str()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn bind_remote_attempt_holder(
        &self,
        attempt_uid: Uuid,
        holder_uid: &str,
    ) -> io::Result<()> {
        let changed = self
            .conn
            .execute(
                "UPDATE remote_attempts SET holder_uid=?2,phase='running'
                 WHERE attempt_uid=?1 AND phase='spawn_intended' AND holder_uid IS NULL",
                params![attempt_uid.to_string(), holder_uid],
            )
            .map_err(db_err)?;
        if changed != 1 {
            return Err(io::Error::other(
                "cannot bind holder: attempt not in spawn_intended or already bound",
            ));
        }
        Ok(())
    }
}

fn row_to_remote_attempt(r: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteAttempt> {
    let parse_u = |col: usize, raw: String| {
        Uuid::parse_str(&raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, Box::new(e))
        })
    };
    let attempt_uid = parse_u(0, r.get(0)?)?;
    let assignment_uid = parse_u(2, r.get(2)?)?;
    let commit_request_id = parse_u(4, r.get(4)?)?;
    let phase_str: String = r.get(6)?;
    let phase = RemoteAttemptPhase::parse(&phase_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            Box::new(io::Error::other("invalid remote_attempt phase")),
        )
    })?;
    Ok(RemoteAttempt {
        attempt_uid,
        origin: r.get(1)?,
        assignment_uid,
        fence: r.get::<_, i64>(3)? as u64,
        commit_request_id,
        holder_uid: r.get(5)?,
        phase,
    })
}
