//! Remote result publication, per-destination mailbox (`remote_outbox` / `remote_inbox`),
//! durable evidence retention until `ack_result`, atomic receipt + wait resolution on origin A,
//! and idempotent `ack_result` recovery (P19, #165, A16/A18/A27/A32, `control.sql`, `pull.json`).
use super::assignments::AssignmentPhase;
use super::{ResourceError, Store, db_err, resources};
use poimen_domain::bus::WaitId;
use poimen_domain::resource::{Mutation, Rejection, Resource, Spec, Status};
use poimen_domain::topology::MachineId;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io;
use uuid::{Uuid, Variant};

pub const RESULT_KIND: &str = "Result";
pub const REMOTE_RESULT_MARK: &str = "poimen_remote_result";
pub const REMOTE_RESULT_VERSION: &str = "v1";
/// Ordinary 24 h TTL for per-destination outbox messages (A18).
pub const DEFAULT_OUTBOX_TTL_MS: i64 = 86_400_000;

pub(crate) const SCHEMA: &str = "
    -- Origin A durable acceptance receipts (control.sql `receipts` + ack tracking).
    CREATE TABLE IF NOT EXISTS result_receipts (
        attempt_uid TEXT NOT NULL,
        fence INTEGER NOT NULL CHECK (fence > 0),
        result_uid TEXT NOT NULL UNIQUE,
        assignment_uid TEXT NOT NULL,
        origin TEXT NOT NULL,
        destination TEXT NOT NULL,
        artifact_ref TEXT NOT NULL,
        digest TEXT NOT NULL CHECK (length(digest) = 64),
        accepted_at_ms INTEGER NOT NULL,
        ack_request_id TEXT NOT NULL,
        ack_confirmed INTEGER NOT NULL DEFAULT 0 CHECK (ack_confirmed IN (0, 1)),
        ack_version INTEGER,
        PRIMARY KEY (attempt_uid, fence)
    ) STRICT;

    -- Destination B retained evidence bytes independent of `changes` compaction (A18).
    CREATE TABLE IF NOT EXISTS remote_result_evidence (
        result_uid TEXT PRIMARY KEY,
        attempt_uid TEXT NOT NULL,
        assignment_uid TEXT NOT NULL,
        origin TEXT NOT NULL,
        fence INTEGER NOT NULL CHECK (fence > 0),
        artifact_ref TEXT NOT NULL,
        sha256 TEXT NOT NULL CHECK (length(sha256) = 64),
        payload BLOB NOT NULL,
        acknowledged_at_ms INTEGER,
        UNIQUE (attempt_uid, fence)
    ) STRICT;

    -- Per-destination outbox & inbox (A18, control.sql).
    CREATE TABLE IF NOT EXISTS remote_outbox (
        message_uid TEXT NOT NULL,
        sender TEXT NOT NULL,
        target TEXT NOT NULL,
        ordinal INTEGER NOT NULL CHECK (ordinal > 0),
        kind TEXT NOT NULL CHECK (kind IN ('brief','question','update','deliverable','system')),
        payload_ref TEXT NOT NULL,
        expires_at_ms INTEGER NOT NULL,
        received_at_ms INTEGER,
        PRIMARY KEY (message_uid, target),
        UNIQUE (sender, target, ordinal)
    ) STRICT;

    CREATE TABLE IF NOT EXISTS remote_inbox (
        message_uid TEXT NOT NULL,
        sender TEXT NOT NULL,
        target TEXT NOT NULL,
        ordinal INTEGER NOT NULL CHECK (ordinal > 0),
        kind TEXT NOT NULL CHECK (kind IN ('brief','question','update','deliverable','system')),
        payload_ref TEXT NOT NULL,
        processed_at_ms INTEGER,
        PRIMARY KEY (message_uid, target)
    ) STRICT;

    -- Origin A persisted Watch cursors for remote Result streams.
    CREATE TABLE IF NOT EXISTS result_watch_cursors (
        peer_id TEXT NOT NULL,
        workspace TEXT NOT NULL,
        attempt_uid TEXT NOT NULL,
        cursor TEXT NOT NULL,
        PRIMARY KEY (peer_id, workspace, attempt_uid)
    ) STRICT;
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteResultPhase {
    Ready,
    Acknowledged,
}

impl RemoteResultPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Acknowledged => "acknowledged",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ready" => Some(Self::Ready),
            "acknowledged" => Some(Self::Acknowledged),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteMessageKind {
    Brief,
    Question,
    Update,
    Deliverable,
    System,
}

impl RemoteMessageKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Brief => "brief",
            Self::Question => "question",
            Self::Update => "update",
            Self::Deliverable => "deliverable",
            Self::System => "system",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "brief" => Some(Self::Brief),
            "question" => Some(Self::Question),
            "update" => Some(Self::Update),
            "deliverable" => Some(Self::Deliverable),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// Authoritative `Result` spec published on destination B (`pull.json` / A16 / A32).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteResultSpec {
    pub attempt_uid: Uuid,
    pub assignment_uid: Uuid,
    pub origin: String,
    pub fence: u64,
    pub artifact_ref: String,
    pub sha256: String,
}

/// Destination B request to publish a finished remote `Result` + evidence bytes + outbox notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishRemoteResult {
    pub result_uid: Uuid,
    pub workspace: String,
    pub name: String,
    pub attempt_uid: Uuid,
    pub assignment_uid: Uuid,
    pub origin: String,
    pub fence: u64,
    pub artifact_ref: String,
    pub payload: Vec<u8>,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedResultReceipt {
    pub result_uid: Uuid,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub sha256: String,
    pub resource_version: u64,
    pub outbox_message_uid: Uuid,
}

/// Origin A request sent to destination B to confirm receipt of a `Result` (`ack_result`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckRemoteResult {
    pub result_uid: Uuid,
    pub requester_peer: String,
    pub expected_version: u64,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub sha256: String,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckResultReceipt {
    pub result_uid: Uuid,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub sha256: String,
    pub resource_version: u64,
}

/// Origin A atomic request to validate evidence, store receipt, close assignment, and resolve wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptRemoteResult {
    pub result_uid: Uuid,
    pub assignment_uid: Uuid,
    pub source_peer: String,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub artifact_ref: String,
    pub expected_sha256: String,
    pub payload: Vec<u8>,
    pub wait_id: Option<WaitId>,
    pub now_ms: i64,
}

/// Durable receipt stored on origin A for `(attempt_uid, fence)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultReceiptRecord {
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub result_uid: Uuid,
    pub assignment_uid: Uuid,
    pub origin: String,
    pub destination: String,
    pub artifact_ref: String,
    pub digest: String,
    pub accepted_at_ms: i64,
    pub ack_request_id: Uuid,
    pub ack_confirmed: bool,
    pub ack_version: Option<u64>,
}

/// Result of atomic acceptance on origin A.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultAcceptance {
    pub receipt: ResultReceiptRecord,
    pub assignment_version: u64,
    pub wait_resolved: bool,
    pub woke_coordinator: bool,
    pub already_accepted: bool,
}

/// Per-destination mailbox entry (A18).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMailboxMessage {
    pub message_uid: Uuid,
    pub sender: String,
    pub target: String,
    pub ordinal: u64,
    pub kind: RemoteMessageKind,
    pub payload_ref: String,
    pub expires_at_ms: Option<i64>,
    pub received_or_processed_at_ms: Option<i64>,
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

fn effect_digest(mut value: serde_json::Value) -> Result<String, ResourceError> {
    value.sort_all_objects();
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&value)?)))
}

fn valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn parse_remote_result(resource: &Resource) -> Result<RemoteResultSpec, ResourceError> {
    if resource.kind != RESULT_KIND {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    let obj = &resource.spec;
    if obj.get(REMOTE_RESULT_MARK).and_then(|v| v.as_str()) != Some(REMOTE_RESULT_VERSION) {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    let attempt_uid = obj
        .get("attempt_uid")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or(ResourceError::Rejected(Rejection::Invalid))?;
    let assignment_uid = obj
        .get("assignment_uid")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or(ResourceError::Rejected(Rejection::Invalid))?;
    let origin = obj
        .get("target")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or(ResourceError::Rejected(Rejection::Invalid))?
        .to_owned();
    let fence = obj
        .get("fence")
        .and_then(|v| v.as_u64())
        .filter(|&f| f > 0)
        .ok_or(ResourceError::Rejected(Rejection::Invalid))?;
    let artifact_ref = obj
        .get("artifact_ref")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or(ResourceError::Rejected(Rejection::Invalid))?
        .to_owned();
    let sha256 = obj
        .get("sha256")
        .and_then(|v| v.as_str())
        .filter(|s| valid_sha256_hex(s))
        .ok_or(ResourceError::Rejected(Rejection::Invalid))?
        .to_owned();
    Ok(RemoteResultSpec {
        attempt_uid,
        assignment_uid,
        origin,
        fence,
        artifact_ref,
        sha256,
    })
}

impl Store {
    /// Destination B: publish a finished `Result` resource + durable evidence bytes + per-target
    /// `remote_outbox` deliverable entry in a single atomic SQLite transaction (A16/A18/A32).
    pub fn publish_remote_result(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority_b: &MachineId,
        req: PublishRemoteResult,
    ) -> Result<PublishedResultReceipt, ResourceError> {
        check_effect_key(actor, request_id)?;
        if req.fence == 0
            || req.now_ms < 0
            || req.origin.trim().is_empty()
            || req.artifact_ref.trim().is_empty()
            || req.name.trim().is_empty()
        {
            return Err(ResourceError::Rejected(Rejection::Invalid));
        }
        let workspace = req
            .workspace
            .parse()
            .map_err(|_| ResourceError::Rejected(Rejection::Invalid))?;
        let digest = sha256_hex(&req.payload);
        let eff_digest = effect_digest(serde_json::to_value((
            "publish-remote-result-v1",
            authority_b.as_str(),
            req.result_uid,
            &req.workspace,
            &req.name,
            req.attempt_uid,
            req.assignment_uid,
            &req.origin,
            req.fence,
            &req.artifact_ref,
            &digest,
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
            if old_digest != eff_digest {
                return Err(ResourceError::IdempotencyConflict);
            }
            return Ok(serde_json::from_str(&receipt_json)?);
        }

        let mut spec = Spec::new();
        spec.insert(
            REMOTE_RESULT_MARK.into(),
            serde_json::Value::String(REMOTE_RESULT_VERSION.into()),
        );
        spec.insert(
            "attempt_uid".into(),
            serde_json::Value::String(req.attempt_uid.to_string()),
        );
        spec.insert(
            "assignment_uid".into(),
            serde_json::Value::String(req.assignment_uid.to_string()),
        );
        spec.insert(
            "target".into(),
            serde_json::Value::String(req.origin.clone()),
        );
        spec.insert("fence".into(), serde_json::Value::from(req.fence));
        spec.insert(
            "artifact_ref".into(),
            serde_json::Value::String(req.artifact_ref.clone()),
        );
        spec.insert("sha256".into(), serde_json::Value::String(digest.clone()));

        let mut resource = Resource::new(
            req.result_uid,
            RESULT_KIND.into(),
            authority_b.clone(),
            workspace,
            req.name,
            spec,
            req.now_ms,
        )
        .map_err(ResourceError::Rejected)?;
        resource.status.phase = RemoteResultPhase::Ready.as_str().into();
        resource.status.reason = "ready".into();
        resources::insert(&tx, &resource)?;

        tx.execute(
            "INSERT INTO remote_result_evidence(
                result_uid,attempt_uid,assignment_uid,origin,fence,artifact_ref,sha256,payload,acknowledged_at_ms
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,NULL)",
            params![
                req.result_uid.to_string(),
                req.attempt_uid.to_string(),
                req.assignment_uid.to_string(),
                req.origin,
                req.fence as i64,
                req.artifact_ref,
                digest,
                req.payload,
            ],
        )?;

        tx.execute(
            "UPDATE remote_attempts SET phase='finished' WHERE attempt_uid=?1",
            [req.attempt_uid.to_string()],
        )?;

        let next_ordinal: i64 = tx.query_row(
            "SELECT coalesce(max(ordinal), 0) + 1 FROM remote_outbox WHERE sender=?1 AND target=?2",
            params![authority_b.as_str(), &req.origin],
            |r| r.get(0),
        )?;
        let outbox_message_uid = Uuid::now_v7();
        tx.execute(
            "INSERT INTO remote_outbox(
                message_uid,sender,target,ordinal,kind,payload_ref,expires_at_ms,received_at_ms
             ) VALUES(?1,?2,?3,?4,'deliverable',?5,?6,NULL)",
            params![
                outbox_message_uid.to_string(),
                authority_b.as_str(),
                &req.origin,
                next_ordinal,
                format!("result:{}:sha256:{digest}", req.result_uid),
                req.now_ms.saturating_add(DEFAULT_OUTBOX_TTL_MS),
            ],
        )?;

        let receipt = PublishedResultReceipt {
            result_uid: req.result_uid,
            attempt_uid: req.attempt_uid,
            fence: req.fence,
            sha256: digest,
            resource_version: resource.resource_version,
            outbox_message_uid,
        };
        tx.execute(
            "INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
            params![actor, req_key, eff_digest, serde_json::to_string(&receipt)?],
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    /// Destination B: look up an already-published `(result_uid, sha256, payload)` for
    /// `(attempt_uid, fence)` so repeated status queries return the exact same `Result`.
    pub fn remote_result_by_attempt(
        &self,
        attempt_uid: Uuid,
        fence: u64,
    ) -> Result<Option<(Uuid, String, Vec<u8>)>, ResourceError> {
        let row: Option<(String, String, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT result_uid,sha256,payload FROM remote_result_evidence
                 WHERE attempt_uid=?1 AND fence=?2",
                params![attempt_uid.to_string(), fence as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            Some((raw_uid, sha, bytes)) => {
                let uid = Uuid::parse_str(&raw_uid)
                    .map_err(|_| ResourceError::Rejected(Rejection::Invalid))?;
                Ok(Some((uid, sha, bytes)))
            }
            None => Ok(None),
        }
    }

    /// Destination B: read retained evidence bytes for `result_uid`, enforcing that only the
    /// owning origin peer (`origin == requester_peer`) can read it (A26/A27).
    pub fn read_remote_result_evidence(
        &self,
        result_uid: Uuid,
        requester_peer: &str,
    ) -> Result<(RemoteResultSpec, Vec<u8>), ResourceError> {
        let doc = self.resource(result_uid)?;
        let spec = parse_remote_result(&doc)?;
        if spec.origin != requester_peer {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        let payload: Vec<u8> = self
            .conn
            .query_row(
                "SELECT payload FROM remote_result_evidence WHERE result_uid=?1",
                [result_uid.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(ResourceError::Missing)?;
        Ok((spec, payload))
    }

    /// Destination B: list authoritative `Result` resources visible to `requester_peer` for an
    /// optional `(workspace, attempt_uid)` filter, together with B's current stream cursor
    /// (`<incarnation>:<seq>`). Works even after B has compacted `changes` (A16/A18/A32).
    pub fn list_remote_results_for_peer(
        &self,
        authority_b: &MachineId,
        requester_peer: &str,
        workspace: Option<&str>,
        attempt_uid: Option<Uuid>,
    ) -> Result<(Vec<Resource>, String), ResourceError> {
        let mut stmt = self.conn.prepare(
            "SELECT document FROM resources
             WHERE kind='Result'
               AND owner_machine=?1
               AND target=?2
               AND (?3 IS NULL OR workspace=?3)
               AND (?4 IS NULL OR json_extract(spec,'$.attempt_uid')=?4)
             ORDER BY uid ASC",
        )?;
        let attempt_str = attempt_uid.map(|u| u.to_string());
        let raw_docs: Vec<String> = stmt
            .query_map(
                params![
                    authority_b.as_str(),
                    requester_peer,
                    workspace,
                    attempt_str.as_deref()
                ],
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?;
        let mut items = Vec::with_capacity(raw_docs.len());
        for raw in raw_docs {
            let doc: Resource = serde_json::from_str(&raw)?;
            let _ = parse_remote_result(&doc)?;
            items.push(doc);
        }
        let cursor = self
            .conn
            .query_row(
                "SELECT incarnation,seq FROM stream_head WHERE origin=?1",
                [authority_b.as_str()],
                |r| {
                    Ok(format!(
                        "{}:{}",
                        r.get::<_, String>(0)?,
                        r.get::<_, u64>(1)?
                    ))
                },
            )
            .optional()?
            .unwrap_or_else(|| "empty:0".into());
        Ok((items, cursor))
    }

    /// Destination B: watch incremental `Result` changes after `cursor` (`<incarnation>:<seq>`).
    /// Returns `Ok(None)` when `cursor` has expired below `stream_head.floor` (after compaction)
    /// so the caller knows to relist authoritative `Result` resources (`cursor_expired`, A32).
    pub fn watch_remote_results_for_peer(
        &self,
        authority_b: &MachineId,
        requester_peer: &str,
        workspace: Option<&str>,
        attempt_uid: Option<Uuid>,
        cursor: &str,
    ) -> Result<Option<(Vec<Resource>, String)>, ResourceError> {
        let Some((cur_inc, cur_seq_str)) = cursor.split_once(':') else {
            return Ok(None);
        };
        let Ok(cur_seq) = cur_seq_str.parse::<u64>() else {
            return Ok(None);
        };
        let head: Option<(String, u64, u64)> = self
            .conn
            .query_row(
                "SELECT incarnation,seq,floor FROM stream_head WHERE origin=?1",
                [authority_b.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((incarnation, seq, floor)) = head else {
            return Ok(None);
        };
        if incarnation != cur_inc || cur_seq < floor || cur_seq > seq {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare(
            "SELECT after_doc FROM changes
             WHERE origin=?1 AND incarnation=?2 AND seq>?3
               AND after_doc IS NOT NULL
               AND json_extract(after_doc,'$.kind')='Result'
               AND json_extract(after_doc,'$.spec.target')=?4
               AND (?5 IS NULL OR json_extract(after_doc,'$.workspace')=?5)
               AND (?6 IS NULL OR json_extract(after_doc,'$.spec.attempt_uid')=?6)
             ORDER BY seq ASC",
        )?;
        let attempt_str = attempt_uid.map(|u| u.to_string());
        let raw_docs: Vec<String> = stmt
            .query_map(
                params![
                    authority_b.as_str(),
                    &incarnation,
                    cur_seq as i64,
                    requester_peer,
                    workspace,
                    attempt_str.as_deref()
                ],
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?;
        let mut items = Vec::with_capacity(raw_docs.len());
        for raw in raw_docs {
            let doc: Resource = serde_json::from_str(&raw)?;
            let _ = parse_remote_result(&doc)?;
            items.push(doc);
        }
        Ok(Some((items, format!("{incarnation}:{seq}"))))
    }

    /// Destination B: handle `ack_result` from origin A idempotently (A16/A18/A32).
    /// Retrying after a lost `ack_result` reply returns the exact same receipt without mutating
    /// twice or raising a spurious conflict.
    pub fn acknowledge_remote_result(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority_b: &MachineId,
        ack: AckRemoteResult,
    ) -> Result<AckResultReceipt, ResourceError> {
        check_effect_key(actor, request_id)?;
        if ack.fence == 0 || ack.now_ms < 0 || !valid_sha256_hex(&ack.sha256) {
            return Err(ResourceError::Rejected(Rejection::Invalid));
        }
        let eff_digest = effect_digest(serde_json::to_value((
            "ack-remote-result-v1",
            authority_b.as_str(),
            ack.result_uid,
            &ack.requester_peer,
            ack.expected_version,
            ack.attempt_uid,
            ack.fence,
            &ack.sha256,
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
            if old_digest != eff_digest {
                return Err(ResourceError::IdempotencyConflict);
            }
            return Ok(serde_json::from_str(&receipt_json)?);
        }

        let current = resources::read(&tx, ack.result_uid)?;
        let spec = parse_remote_result(&current)?;
        if current.owner_machine != authority_b.as_str() || spec.origin != ack.requester_peer {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        if spec.attempt_uid != ack.attempt_uid
            || spec.fence != ack.fence
            || spec.sha256 != ack.sha256
        {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }

        // If already acknowledged with matching identity and digest (e.g. retried with a fresh
        // request_id after losing the ack reply), return the exact same receipt idempotently.
        if current.status.phase == RemoteResultPhase::Acknowledged.as_str() {
            let receipt = AckResultReceipt {
                result_uid: ack.result_uid,
                attempt_uid: ack.attempt_uid,
                fence: ack.fence,
                sha256: ack.sha256,
                resource_version: current.resource_version,
            };
            tx.execute(
                "INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
                params![actor, req_key, eff_digest, serde_json::to_string(&receipt)?],
            )?;
            tx.commit()?;
            return Ok(receipt);
        }

        if current.status.phase != RemoteResultPhase::Ready.as_str()
            || current.resource_version != ack.expected_version
        {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }

        let status = Status {
            phase: RemoteResultPhase::Acknowledged.as_str().into(),
            observed_generation: current.generation,
            conditions: current.status.conditions.clone(),
            reason: format!("acknowledged:fence={}", ack.fence),
            updated_at: ack.now_ms,
        };
        let (next, op) = current
            .transition(
                authority_b,
                ack.expected_version,
                Mutation::Observe(status),
                ack.now_ms,
            )
            .map_err(ResourceError::Rejected)?;
        resources::write(&tx, &next, ack.expected_version, op)?;
        tx.execute(
            "UPDATE remote_result_evidence SET acknowledged_at_ms=?2 WHERE result_uid=?1",
            params![ack.result_uid.to_string(), ack.now_ms],
        )?;
        tx.execute(
            "UPDATE remote_outbox SET received_at_ms=?3
             WHERE sender=?1 AND target=?2 AND payload_ref=?4 AND received_at_ms IS NULL",
            params![
                authority_b.as_str(),
                &ack.requester_peer,
                ack.now_ms,
                format!("result:{}:sha256:{}", ack.result_uid, ack.sha256),
            ],
        )?;

        let receipt = AckResultReceipt {
            result_uid: ack.result_uid,
            attempt_uid: ack.attempt_uid,
            fence: ack.fence,
            sha256: ack.sha256,
            resource_version: next.resource_version,
        };
        tx.execute(
            "INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
            params![actor, req_key, eff_digest, serde_json::to_string(&receipt)?],
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    /// Origin A: validate attempt/fence/peer/SHA-256, persist `result_receipts`, close the
    /// committed `Assignment`, and resolve any pending coordinator `agent_waits` row — ALL inside
    /// a SINGLE atomic SQLite transaction (A16/A18/A32).
    ///
    /// If the exact same `(attempt_uid, fence, result_uid, sha256)` was already accepted, returns
    /// the stored receipt with `woke_coordinator = false` so the coordinator is NEVER woken twice!
    pub fn accept_remote_result(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority_a: &MachineId,
        req: AcceptRemoteResult,
    ) -> Result<ResultAcceptance, ResourceError> {
        check_effect_key(actor, request_id)?;
        if req.fence == 0
            || req.now_ms < 0
            || req.source_peer.trim().is_empty()
            || req.artifact_ref.trim().is_empty()
            || !valid_sha256_hex(&req.expected_sha256)
        {
            return Err(ResourceError::Rejected(Rejection::Invalid));
        }
        let actual_digest = sha256_hex(&req.payload);
        if actual_digest != req.expected_sha256 {
            return Err(ResourceError::Rejected(Rejection::Invalid));
        }

        let eff_digest = effect_digest(serde_json::to_value((
            "accept-remote-result-v1",
            authority_a.as_str(),
            req.result_uid,
            req.assignment_uid,
            &req.source_peer,
            req.attempt_uid,
            req.fence,
            &req.artifact_ref,
            &req.expected_sha256,
            req.wait_id.map(WaitId::number),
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
            if old_digest != eff_digest {
                return Err(ResourceError::IdempotencyConflict);
            }
            let mut prev: ResultAcceptance = serde_json::from_str(&receipt_json)?;
            prev.woke_coordinator = false;
            prev.already_accepted = true;
            return Ok(prev);
        }

        // Check if this (attempt_uid, fence) already has an accepted receipt (even across a new
        // request_id after crash or ack_result loss).
        if let Some(existing) = read_receipt_tx(&tx, req.attempt_uid, req.fence)? {
            if existing.result_uid != req.result_uid
                || existing.assignment_uid != req.assignment_uid
                || existing.destination != req.source_peer
                || existing.digest != req.expected_sha256
            {
                return Err(ResourceError::Rejected(Rejection::Conflict));
            }
            let cur_doc = resources::read(&tx, req.assignment_uid)?;
            let acceptance = ResultAcceptance {
                receipt: existing,
                assignment_version: cur_doc.resource_version,
                wait_resolved: false,
                woke_coordinator: false,
                already_accepted: true,
            };
            tx.execute(
                "INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
                params![actor, req_key, eff_digest, serde_json::to_string(&acceptance)?],
            )?;
            tx.commit()?;
            return Ok(acceptance);
        }

        let current = resources::read(&tx, req.assignment_uid)?;
        if current.owner_machine != authority_a.as_str() {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        let (destination, cur_attempt, cur_fence, cur_phase): (
            String,
            Option<String>,
            Option<i64>,
            String,
        ) = tx
            .query_row(
                "SELECT destination,attempt_uid,fence,phase FROM assignment_claims WHERE uid=?1",
                [req.assignment_uid.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .ok_or(ResourceError::Missing)?;
        if destination != req.source_peer {
            return Err(ResourceError::Rejected(Rejection::WrongOwner));
        }
        if cur_phase != AssignmentPhase::Committed.as_str()
            || cur_attempt.as_deref() != Some(&req.attempt_uid.to_string())
            || cur_fence != Some(req.fence as i64)
        {
            return Err(ResourceError::Rejected(Rejection::Conflict));
        }

        if req.payload.len() <= 40 * 1024
            && let Ok(wire) = serde_json::from_slice::<serde_json::Value>(&req.payload)
            && wire["flow_result_version"] == 1
            && wire["attempt"] == req.attempt_uid.to_string()
            && let Ok(body) =
                serde_json::from_value::<super::flow_native::ResultBody>(wire["body"].clone())
        {
            tx.execute("INSERT INTO flow_remote_results(context_attempt,result_uid,body)
                SELECT d.context_attempt,?,? FROM flow_remote_attempts d JOIN context_grants g ON g.attempt=d.context_attempt
                WHERE d.context_attempt=? AND d.assignment=? AND json_extract(g.scope,'$.machine')=? AND g.state='approved'
                AND d.phase IN ('dispatching','running','uncertain') ON CONFLICT DO NOTHING",
                params![req.result_uid.to_string(),serde_json::to_string(&body)?,req.attempt_uid.to_string(),req.assignment_uid.to_string(),req.source_peer])?;
        }

        let ack_request_id = Uuid::now_v7();
        tx.execute(
            "INSERT INTO result_receipts(
                attempt_uid,fence,result_uid,assignment_uid,origin,destination,
                artifact_ref,digest,accepted_at_ms,ack_request_id,ack_confirmed,ack_version
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0,NULL)",
            params![
                req.attempt_uid.to_string(),
                req.fence as i64,
                req.result_uid.to_string(),
                req.assignment_uid.to_string(),
                authority_a.as_str(),
                req.source_peer,
                req.artifact_ref,
                req.expected_sha256,
                req.now_ms,
                ack_request_id.to_string(),
            ],
        )?;

        let status = Status {
            phase: AssignmentPhase::Closed.as_str().into(),
            observed_generation: current.generation,
            conditions: current.status.conditions.clone(),
            reason: format!("result_accepted:{}", req.result_uid),
            updated_at: req.now_ms,
        };
        let expected_version = current.resource_version;
        let (next, op) = current
            .transition(
                authority_a,
                expected_version,
                Mutation::Observe(status),
                req.now_ms,
            )
            .map_err(ResourceError::Rejected)?;
        resources::write(&tx, &next, expected_version, op)?;
        tx.execute(
            "UPDATE assignment_claims SET phase='closed' WHERE uid=?1",
            [req.assignment_uid.to_string()],
        )?;

        let wait_resolved = if let Some(wait_id) = req.wait_id {
            let outcome = format!("result:{}:sha256:{}", req.result_uid, req.expected_sha256);
            let changed = tx.execute(
                "UPDATE agent_waits SET status='resolved', outcome=?2
                 WHERE id=?1 AND status='pending'",
                params![wait_id.number() as i64, outcome],
            )?;
            changed == 1
        } else {
            false
        };

        let receipt = ResultReceiptRecord {
            attempt_uid: req.attempt_uid,
            fence: req.fence,
            result_uid: req.result_uid,
            assignment_uid: req.assignment_uid,
            origin: authority_a.as_str().into(),
            destination: req.source_peer,
            artifact_ref: req.artifact_ref,
            digest: req.expected_sha256,
            accepted_at_ms: req.now_ms,
            ack_request_id,
            ack_confirmed: false,
            ack_version: None,
        };
        let acceptance = ResultAcceptance {
            receipt,
            assignment_version: next.resource_version,
            wait_resolved,
            woke_coordinator: true,
            already_accepted: false,
        };
        tx.execute(
            "INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
            params![actor, req_key, eff_digest, serde_json::to_string(&acceptance)?],
        )?;
        tx.commit()?;
        Ok(acceptance)
    }

    pub fn result_receipt(
        &self,
        attempt_uid: Uuid,
        fence: u64,
    ) -> Result<Option<ResultReceiptRecord>, ResourceError> {
        read_receipt_conn(&self.conn, attempt_uid, fence)
    }

    pub fn mark_result_ack_confirmed(
        &self,
        attempt_uid: Uuid,
        fence: u64,
        ack_version: u64,
    ) -> io::Result<()> {
        let changed = self
            .conn
            .execute(
                "UPDATE result_receipts SET ack_confirmed=1, ack_version=?3
                 WHERE attempt_uid=?1 AND fence=?2",
                params![attempt_uid.to_string(), fence as i64, ack_version as i64],
            )
            .map_err(db_err)?;
        if changed != 1 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "result receipt not found",
            ));
        }
        Ok(())
    }

    pub fn result_watch_cursor(
        &self,
        peer_id: &str,
        workspace: &str,
        attempt_uid: Uuid,
    ) -> io::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT cursor FROM result_watch_cursors
                 WHERE peer_id=?1 AND workspace=?2 AND attempt_uid=?3",
                params![peer_id, workspace, attempt_uid.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
    }

    pub fn set_result_watch_cursor(
        &self,
        peer_id: &str,
        workspace: &str,
        attempt_uid: Uuid,
        cursor: &str,
    ) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT INTO result_watch_cursors(peer_id,workspace,attempt_uid,cursor)
                 VALUES(?1,?2,?3,?4)
                 ON CONFLICT(peer_id,workspace,attempt_uid) DO UPDATE SET cursor=excluded.cursor",
                params![peer_id, workspace, attempt_uid.to_string(), cursor],
            )
            .map_err(db_err)?;
        Ok(())
    }

    // ---- Per-destination remote outbox & inbox helpers (A18) ----

    pub fn enqueue_remote_outbox(
        &self,
        sender: &str,
        target: &str,
        kind: RemoteMessageKind,
        payload_ref: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> io::Result<RemoteMailboxMessage> {
        if sender.trim().is_empty()
            || target.trim().is_empty()
            || payload_ref.trim().is_empty()
            || ttl_ms <= 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid remote outbox message",
            ));
        }
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let ordinal: i64 = tx
            .query_row(
                "SELECT coalesce(max(ordinal), 0) + 1 FROM remote_outbox WHERE sender=?1 AND target=?2",
                params![sender, target],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        let message_uid = Uuid::now_v7();
        let expires_at_ms = now_ms.saturating_add(ttl_ms);
        tx.execute(
            "INSERT INTO remote_outbox(
                message_uid,sender,target,ordinal,kind,payload_ref,expires_at_ms,received_at_ms
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,NULL)",
            params![
                message_uid.to_string(),
                sender,
                target,
                ordinal,
                kind.as_str(),
                payload_ref,
                expires_at_ms,
            ],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(RemoteMailboxMessage {
            message_uid,
            sender: sender.into(),
            target: target.into(),
            ordinal: ordinal as u64,
            kind,
            payload_ref: payload_ref.into(),
            expires_at_ms: Some(expires_at_ms),
            received_or_processed_at_ms: None,
        })
    }

    pub fn pending_remote_outbox(&self, target: &str) -> io::Result<Vec<RemoteMailboxMessage>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT message_uid,sender,target,ordinal,kind,payload_ref,expires_at_ms,received_at_ms
                 FROM remote_outbox WHERE target=?1 AND received_at_ms IS NULL
                 ORDER BY ordinal ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([target], row_to_outbox_msg)
            .map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    /// Deduplicates by `(message_uid, target)` on the receiving peer (A18).
    /// Returns `true` if newly inserted, `false` if already present.
    pub fn deliver_remote_inbox(&self, msg: &RemoteMailboxMessage) -> io::Result<bool> {
        let changed = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO remote_inbox(
                    message_uid,sender,target,ordinal,kind,payload_ref,processed_at_ms
                 ) VALUES(?1,?2,?3,?4,?5,?6,NULL)",
                params![
                    msg.message_uid.to_string(),
                    msg.sender,
                    msg.target,
                    msg.ordinal as i64,
                    msg.kind.as_str(),
                    msg.payload_ref,
                ],
            )
            .map_err(db_err)?;
        Ok(changed == 1)
    }

    pub fn ack_remote_inbox_processed(
        &self,
        message_uid: Uuid,
        target: &str,
        now_ms: i64,
    ) -> io::Result<bool> {
        let changed = self
            .conn
            .execute(
                "UPDATE remote_inbox SET processed_at_ms=?3
                 WHERE message_uid=?1 AND target=?2 AND processed_at_ms IS NULL",
                params![message_uid.to_string(), target, now_ms],
            )
            .map_err(db_err)?;
        Ok(changed == 1)
    }
}

fn read_receipt_tx(
    tx: &rusqlite::Transaction<'_>,
    attempt_uid: Uuid,
    fence: u64,
) -> Result<Option<ResultReceiptRecord>, ResourceError> {
    read_receipt_conn(tx, attempt_uid, fence)
}

fn read_receipt_conn(
    conn: &rusqlite::Connection,
    attempt_uid: Uuid,
    fence: u64,
) -> Result<Option<ResultReceiptRecord>, ResourceError> {
    let row = conn
        .query_row(
            "SELECT attempt_uid,fence,result_uid,assignment_uid,origin,destination,
                    artifact_ref,digest,accepted_at_ms,ack_request_id,ack_confirmed,ack_version
             FROM result_receipts WHERE attempt_uid=?1 AND fence=?2",
            params![attempt_uid.to_string(), fence as i64],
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
                Ok(ResultReceiptRecord {
                    attempt_uid: parse_u(0, r.get(0)?)?,
                    fence: r.get::<_, i64>(1)? as u64,
                    result_uid: parse_u(2, r.get(2)?)?,
                    assignment_uid: parse_u(3, r.get(3)?)?,
                    origin: r.get(4)?,
                    destination: r.get(5)?,
                    artifact_ref: r.get(6)?,
                    digest: r.get(7)?,
                    accepted_at_ms: r.get(8)?,
                    ack_request_id: parse_u(9, r.get(9)?)?,
                    ack_confirmed: r.get::<_, i64>(10)? != 0,
                    ack_version: r.get::<_, Option<i64>>(11)?.map(|v| v as u64),
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn row_to_outbox_msg(r: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteMailboxMessage> {
    let raw_uid: String = r.get(0)?;
    let message_uid = Uuid::parse_str(&raw_uid).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let kind_raw: String = r.get(4)?;
    let kind = RemoteMessageKind::parse(&kind_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(io::Error::other("invalid remote_outbox kind")),
        )
    })?;
    Ok(RemoteMailboxMessage {
        message_uid,
        sender: r.get(1)?,
        target: r.get(2)?,
        ordinal: r.get::<_, i64>(3)? as u64,
        kind,
        payload_ref: r.get(5)?,
        expires_at_ms: Some(r.get(6)?),
        received_or_processed_at_ms: r.get(7)?,
    })
}
