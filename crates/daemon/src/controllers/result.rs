//! Origin-side remote `Result` recovery controller (P19, #165, A16/A18/A27/A32, `pull.json`).
//!
//! Origin A watches `Result` resources owned by destination B, relists from authoritative
//! resources when `cursor_expired` occurs after B compacts its log while A was offline, validates
//! `(attempt_uid, fence, sha256)`, persists the receipt + resolves the coordinator wait atomically,
//! wakes the coordinator ONCE, and sends `ack_result` idempotently even across lost ack replies.
use crate::store::Store;
use crate::store::results::{
    AcceptRemoteResult, AckRemoteResult, AckResultReceipt, RemoteResultPhase, RemoteResultSpec,
    ResultReceiptRecord, parse_remote_result, sha256_hex,
};
use poimen_domain::bus::WaitId;
use poimen_domain::resource::Resource;
use poimen_domain::topology::MachineId;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultTransportError {
    /// Destination B compacted its stream past A's persisted cursor; A must relist.
    CursorExpired,
    /// Network cut or timeout (e.g. lost `ack_result` reply).
    NetworkCut,
    /// Peer refused the request (`forbidden`, `conflict`, `not_found`, etc.).
    Rejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteResultSnapshot {
    pub uid: Uuid,
    pub resource_version: u64,
    pub phase: RemoteResultPhase,
    pub spec: RemoteResultSpec,
}

impl RemoteResultSnapshot {
    pub fn from_resource(doc: &Resource) -> Result<Self, String> {
        let spec = parse_remote_result(doc).map_err(|e| e.code().to_owned())?;
        let phase = RemoteResultPhase::parse(&doc.status.phase)
            .ok_or_else(|| "invalid_result_phase".to_owned())?;
        Ok(Self {
            uid: doc.uid,
            resource_version: doc.resource_version,
            phase,
            spec,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultBatch {
    pub items: Vec<RemoteResultSnapshot>,
    pub cursor: String,
}

/// RPC adapter used by origin A's [`ResultController`] to pull `Result` objects and evidence from
/// destination B and deliver `ack_result`.
pub trait PeerResultClient {
    fn watch_results(
        &mut self,
        workspace: &str,
        attempt_uid: Uuid,
        cursor: &str,
    ) -> Result<ResultBatch, ResultTransportError>;

    fn list_results(
        &mut self,
        workspace: &str,
        attempt_uid: Uuid,
    ) -> Result<ResultBatch, ResultTransportError>;

    fn fetch_evidence(&mut self, result_uid: Uuid) -> Result<Vec<u8>, ResultTransportError>;

    fn ack_result(
        &mut self,
        request_id: Uuid,
        ack: AckRemoteResult,
    ) -> Result<AckResultReceipt, ResultTransportError>;
}

/// Parameters identifying the delegated attempt origin A is recovering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptTarget {
    pub target_peer: String,
    pub workspace: String,
    pub assignment_uid: Uuid,
    pub attempt_uid: Uuid,
    pub fence: u64,
    pub wait_id: Option<WaitId>,
}

/// Outcome of a single origin-side result reconciliation step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultOutcome {
    /// No matching `Result` has been published on B yet.
    Waiting,
    /// Evidence verified, receipt persisted + wait resolved, and `ack_result` confirmed by B.
    AcceptedAndAcked {
        receipt: ResultReceiptRecord,
        ack: AckResultReceipt,
        woke_coordinator: bool,
        relisted_after_expiry: bool,
    },
    /// Evidence verified, receipt persisted + wait resolved, coordinator woken once, but
    /// `ack_result` suffered a network cut; retrying will resend `ack_result` idempotently
    /// without waking the coordinator a second time.
    AcceptedAckPending {
        receipt: ResultReceiptRecord,
        woke_coordinator: bool,
        relisted_after_expiry: bool,
    },
    /// Peer rejected or supplied mismatched/corrupt evidence.
    Rejected(String),
}

pub struct ResultController {
    authority_a: MachineId,
}

impl ResultController {
    pub fn new(authority_a: MachineId) -> Self {
        Self { authority_a }
    }

    pub fn authority(&self) -> &MachineId {
        &self.authority_a
    }

    /// Reconcile a delegated attempt's result on origin A:
    /// 1. If A already accepted a receipt for `(attempt_uid, fence)`, never re-accept or wake
    ///    twice; retry `ack_result` idempotently if ack confirmation is still pending.
    /// 2. Otherwise watch (falling back to `list_results` on `CursorExpired` after compaction),
    ///    fetch & SHA-256-verify evidence, persist receipt + close assignment + resolve wait
    ///    atomically, invoke `wake_coordinator` ONCE, and send `ack_result`.
    pub fn reconcile_attempt<C, W>(
        &self,
        store_a: &mut Store,
        target: &AttemptTarget,
        now_ms: i64,
        client: &mut C,
        mut wake_coordinator: W,
    ) -> Result<ResultOutcome, String>
    where
        C: PeerResultClient,
        W: FnMut(&ResultReceiptRecord) -> Result<(), String>,
    {
        // Fast path: receipt already persisted on A (e.g. retrying after lost ack_result reply).
        if let Some(existing) = store_a
            .result_receipt(target.attempt_uid, target.fence)
            .map_err(|e| e.code().to_owned())?
        {
            if existing.ack_confirmed {
                let ack = AckResultReceipt {
                    result_uid: existing.result_uid,
                    attempt_uid: existing.attempt_uid,
                    fence: existing.fence,
                    sha256: existing.digest.clone(),
                    resource_version: existing.ack_version.unwrap_or(2),
                };
                return Ok(ResultOutcome::AcceptedAndAcked {
                    receipt: existing,
                    ack,
                    woke_coordinator: false,
                    relisted_after_expiry: false,
                });
            }
            // Retry ONLY ack_result with the persisted ack_request_id; NEVER wake twice!
            let ack_req = AckRemoteResult {
                result_uid: existing.result_uid,
                requester_peer: self.authority_a.as_str().into(),
                expected_version: 1,
                attempt_uid: existing.attempt_uid,
                fence: existing.fence,
                sha256: existing.digest.clone(),
                now_ms,
            };
            return match client.ack_result(existing.ack_request_id, ack_req) {
                Ok(ack) => {
                    store_a
                        .mark_result_ack_confirmed(
                            existing.attempt_uid,
                            existing.fence,
                            ack.resource_version,
                        )
                        .map_err(|e| e.to_string())?;
                    let mut updated = existing;
                    updated.ack_confirmed = true;
                    updated.ack_version = Some(ack.resource_version);
                    Ok(ResultOutcome::AcceptedAndAcked {
                        receipt: updated,
                        ack,
                        woke_coordinator: false,
                        relisted_after_expiry: false,
                    })
                }
                Err(ResultTransportError::NetworkCut) => Ok(ResultOutcome::AcceptedAckPending {
                    receipt: existing,
                    woke_coordinator: false,
                    relisted_after_expiry: false,
                }),
                Err(ResultTransportError::Rejected(code)) => Ok(ResultOutcome::Rejected(code)),
                Err(ResultTransportError::CursorExpired) => {
                    Ok(ResultOutcome::Rejected("unexpected_cursor_expired".into()))
                }
            };
        }

        // Step 1: Discover Result via Watch (with automatic relist on CursorExpired).
        let saved_cursor = store_a
            .result_watch_cursor(&target.target_peer, &target.workspace, target.attempt_uid)
            .map_err(|e| e.to_string())?;

        let (batch, relisted_after_expiry) = match saved_cursor {
            Some(ref cursor) => {
                match client.watch_results(&target.workspace, target.attempt_uid, cursor) {
                    Ok(batch) => (batch, false),
                    Err(ResultTransportError::CursorExpired) => {
                        match client.list_results(&target.workspace, target.attempt_uid) {
                            Ok(batch) => (batch, true),
                            Err(ResultTransportError::NetworkCut) => {
                                return Ok(ResultOutcome::Waiting);
                            }
                            Err(ResultTransportError::Rejected(code)) => {
                                return Ok(ResultOutcome::Rejected(code));
                            }
                            Err(ResultTransportError::CursorExpired) => {
                                return Ok(ResultOutcome::Rejected("relist_cursor_expired".into()));
                            }
                        }
                    }
                    Err(ResultTransportError::NetworkCut) => return Ok(ResultOutcome::Waiting),
                    Err(ResultTransportError::Rejected(code)) => {
                        return Ok(ResultOutcome::Rejected(code));
                    }
                }
            }
            None => match client.list_results(&target.workspace, target.attempt_uid) {
                Ok(batch) => (batch, false),
                Err(ResultTransportError::NetworkCut) => return Ok(ResultOutcome::Waiting),
                Err(ResultTransportError::Rejected(code)) => {
                    return Ok(ResultOutcome::Rejected(code));
                }
                Err(ResultTransportError::CursorExpired) => {
                    return Ok(ResultOutcome::Rejected("relist_cursor_expired".into()));
                }
            },
        };

        store_a
            .set_result_watch_cursor(
                &target.target_peer,
                &target.workspace,
                target.attempt_uid,
                &batch.cursor,
            )
            .map_err(|e| e.to_string())?;

        let Some(found) = batch.items.into_iter().find(|r| {
            r.spec.assignment_uid == target.assignment_uid
                && r.spec.attempt_uid == target.attempt_uid
                && r.spec.fence == target.fence
                && r.spec.origin == self.authority_a.as_str()
        }) else {
            return Ok(ResultOutcome::Waiting);
        };

        // Step 2: Fetch evidence bytes and verify SHA-256 before committing receipt.
        let payload = match client.fetch_evidence(found.uid) {
            Ok(bytes) => bytes,
            Err(ResultTransportError::NetworkCut) => return Ok(ResultOutcome::Waiting),
            Err(ResultTransportError::Rejected(code)) => return Ok(ResultOutcome::Rejected(code)),
            Err(ResultTransportError::CursorExpired) => {
                return Ok(ResultOutcome::Rejected("unexpected_cursor_expired".into()));
            }
        };
        if sha256_hex(&payload) != found.spec.sha256 {
            return Ok(ResultOutcome::Rejected("evidence_digest_mismatch".into()));
        }

        // Step 3: Persist receipt + close assignment + resolve coordinator wait atomically.
        let acceptance = match store_a.accept_remote_result(
            "result-controller",
            Uuid::now_v7(),
            &self.authority_a,
            AcceptRemoteResult {
                result_uid: found.uid,
                assignment_uid: target.assignment_uid,
                source_peer: target.target_peer.clone(),
                attempt_uid: target.attempt_uid,
                fence: target.fence,
                artifact_ref: found.spec.artifact_ref.clone(),
                expected_sha256: found.spec.sha256.clone(),
                payload,
                wait_id: target.wait_id,
                now_ms,
            },
        ) {
            Ok(a) => a,
            Err(e) => return Ok(ResultOutcome::Rejected(e.code().into())),
        };

        // Step 4: Wake the coordinator ONCE (never on duplicate acceptance).
        if acceptance.woke_coordinator {
            wake_coordinator(&acceptance.receipt)?;
        }

        // Step 5: Send `ack_result` using the persisted `ack_request_id`.
        let ack_req = AckRemoteResult {
            result_uid: found.uid,
            requester_peer: self.authority_a.as_str().into(),
            expected_version: found.resource_version,
            attempt_uid: target.attempt_uid,
            fence: target.fence,
            sha256: found.spec.sha256,
            now_ms,
        };
        match client.ack_result(acceptance.receipt.ack_request_id, ack_req) {
            Ok(ack) => {
                store_a
                    .mark_result_ack_confirmed(
                        acceptance.receipt.attempt_uid,
                        acceptance.receipt.fence,
                        ack.resource_version,
                    )
                    .map_err(|e| e.to_string())?;
                let mut receipt = acceptance.receipt;
                receipt.ack_confirmed = true;
                receipt.ack_version = Some(ack.resource_version);
                Ok(ResultOutcome::AcceptedAndAcked {
                    receipt,
                    ack,
                    woke_coordinator: acceptance.woke_coordinator,
                    relisted_after_expiry,
                })
            }
            Err(ResultTransportError::NetworkCut) => Ok(ResultOutcome::AcceptedAckPending {
                receipt: acceptance.receipt,
                woke_coordinator: acceptance.woke_coordinator,
                relisted_after_expiry,
            }),
            Err(ResultTransportError::Rejected(code)) => Ok(ResultOutcome::Rejected(code)),
            Err(ResultTransportError::CursorExpired) => {
                Ok(ResultOutcome::Rejected("unexpected_cursor_expired".into()))
            }
        }
    }
}
