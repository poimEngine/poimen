//! Destination-side claim, `commit_start`, cut-before-reply recovery via `lookup_effect`,
//! post-commitment reservation re-admission, and single-holder launch intent (P18, #163,
//! A15/A16/A17/A32).
use crate::controllers::pull::{ClaimCandidate, LocalCapacity, WaitReason};
use crate::store::Store;
use crate::store::assignments::{
    AssignmentPhase, ClaimReceipt, CommitStartReceipt, DEFAULT_CLAIM_TTL_MS, RemoteAttempt,
    RemoteAttemptPhase, RemoteReservation, StopAckReceipt,
};
use uuid::Uuid;

/// Threshold beyond which a remote observation is marked `unknown_stale` (75 s, A08/A25).
pub const STALE_OBSERVATION_MS: i64 = 75_000;

/// Separates stale remote observation age from authoritative state (A08): `UnknownStale` never
/// modifies or replaces a committed assignment or authoritative result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationFreshness {
    Fresh { age_ms: i64 },
    UnknownStale { age_ms: i64 },
}

impl ObservationFreshness {
    pub fn classify(age_ms: i64) -> Self {
        if age_ms >= STALE_OBSERVATION_MS {
            Self::UnknownStale { age_ms }
        } else {
            Self::Fresh { age_ms }
        }
    }

    pub const fn is_stale(self) -> bool {
        matches!(self, Self::UnknownStale { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimTransportError {
    /// Network cut or timeout: the origin may or may not have persisted the effect.
    NetworkCut,
    /// Origin rejected the operation with an authoritative error code (`conflict`, `forbidden`,
    /// `deadline_expired`, etc.).
    Rejected(String),
}

/// Origin RPC adapter for the destination's claim / commit_start / lookup_effect calls.
pub trait OriginClaimClient {
    fn claim(
        &mut self,
        request_id: Uuid,
        assignment_uid: Uuid,
        expected_version: u64,
        attempt_uid: Uuid,
    ) -> Result<ClaimReceipt, ClaimTransportError>;

    fn commit_start(
        &mut self,
        request_id: Uuid,
        assignment_uid: Uuid,
        expected_version: u64,
        attempt_uid: Uuid,
        fence: u64,
    ) -> Result<CommitStartReceipt, ClaimTransportError>;

    fn lookup_commit_effect(
        &mut self,
        request_id: Uuid,
    ) -> Result<Option<CommitStartReceipt>, ClaimTransportError>;

    /// Re-read the authoritative `Assignment` `(phase, resource_version)` on A so B respects
    /// `cancel_pending` or prior closure before spawning (P18a, A16/A32).
    fn assignment_status(
        &mut self,
        assignment_uid: Uuid,
    ) -> Result<(AssignmentPhase, u64), ClaimTransportError>;

    /// Confirm stop of a `cancel_pending` attempt back to origin A (P18a, A16).
    fn ack_stop(
        &mut self,
        request_id: Uuid,
        assignment_uid: Uuid,
        expected_version: u64,
        attempt_uid: Uuid,
        fence: u64,
    ) -> Result<StopAckReceipt, ClaimTransportError>;
}

/// Outcome of one destination-side claim/commit/spawn reconciliation step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// Committed on A, local reservation consumed, spawn intent recorded, and one holder started.
    Started {
        attempt_uid: Uuid,
        fence: u64,
        holder_uid: String,
    },
    /// This assignment already has a live holder bound on B; zero duplicate spawns performed.
    AlreadyRunning {
        attempt_uid: Uuid,
        fence: u64,
        holder_uid: String,
    },
    /// Local quota or host capacity is insufficient before claiming.
    CapacityWait(WaitReason),
    /// Network cut occurred during `commit_start`; B persisted `commit_request_id` and must
    /// reconcile via `lookup_effect` on reconnect before spawning anything.
    CommitUncertain {
        attempt_uid: Uuid,
        fence: u64,
        commit_request_id: Uuid,
    },
    /// Origin A committed the start, but B's local reservation expired before spawn and local
    /// capacity/quota is not yet available to re-admit B. No holder has been started yet.
    WaitingReAdmission {
        attempt_uid: Uuid,
        fence: u64,
        reason: WaitReason,
    },
    /// Spawn intent was persisted previously without a confirmed holder; requires explicit
    /// reconciliation instead of spawning a second holder.
    Ambiguous { attempt_uid: Uuid, fence: u64 },
    /// Origin requested cancellation (`cancel_pending`); B stopped (or abstained from spawning),
    /// released its local reservation, and acknowledged the stop back to A.
    CancelledAndAcked { attempt_uid: Uuid, fence: u64 },
    /// Origin refused the claim or commit (conflict, forbidden, deadline expired).
    Rejected(String),
}

/// Destination-side claim and start-commitment controller.
pub struct ClaimController {
    local_machine: String,
    reservation_ttl_ms: i64,
}

impl ClaimController {
    pub fn new(local_machine: impl Into<String>) -> Self {
        Self {
            local_machine: local_machine.into(),
            reservation_ttl_ms: DEFAULT_CLAIM_TTL_MS,
        }
    }

    pub fn local_machine(&self) -> &str {
        &self.local_machine
    }

    /// Evaluate local quota (`peer_quota(origin)`) and local host capacity for `memory_bytes`.
    fn check_admission(
        store: &Store,
        origin: &str,
        memory_bytes: u64,
        capacity: LocalCapacity,
    ) -> Result<Option<WaitReason>, String> {
        let Some(quota) = store.peer_quota(origin).map_err(|e| e.to_string())? else {
            return Ok(Some(WaitReason::ZeroQuota));
        };
        if capacity.active_sessions_for_origin >= quota.max_sessions {
            return Ok(Some(WaitReason::QuotaSessions {
                active: capacity.active_sessions_for_origin,
                max: quota.max_sessions,
            }));
        }
        let quota_bytes = quota.memory_mib.saturating_mul(1024 * 1024);
        let remaining = quota_bytes.saturating_sub(capacity.used_bytes_for_origin);
        if memory_bytes > remaining {
            return Ok(Some(WaitReason::QuotaMemory {
                requested_bytes: memory_bytes,
                quota_remaining_bytes: remaining,
            }));
        }
        match capacity.available_bytes {
            None => Ok(Some(WaitReason::CapacityUnknown)),
            Some(available_bytes) if available_bytes < memory_bytes => {
                Ok(Some(WaitReason::CapacityMemory {
                    requested_bytes: memory_bytes,
                    available_bytes,
                }))
            }
            Some(_) => Ok(None),
        }
    }

    /// Execute or recover the full `reserve -> claim -> commit_start -> (re-admit if expired) ->
    /// record spawn_intended -> consume reservation -> spawn once` sequence on destination B.
    pub fn reconcile_claim<C, S>(
        &self,
        store: &Store,
        candidate: &ClaimCandidate,
        capacity: LocalCapacity,
        now_ms: i64,
        client: &mut C,
        mut spawn_holder: S,
    ) -> Result<ClaimOutcome, String>
    where
        C: OriginClaimClient,
        S: FnMut(Uuid, u64) -> Result<String, String>,
    {
        if let Some(existing) = store
            .remote_attempt_for_assignment(&candidate.origin, candidate.assignment_uid)
            .map_err(|e| e.to_string())?
        {
            match existing.phase {
                RemoteAttemptPhase::Running => {
                    let holder_uid = existing.holder_uid.unwrap_or_default();
                    return Ok(ClaimOutcome::AlreadyRunning {
                        attempt_uid: existing.attempt_uid,
                        fence: existing.fence,
                        holder_uid,
                    });
                }
                RemoteAttemptPhase::SpawnIntended | RemoteAttemptPhase::Ambiguous => {
                    return Ok(ClaimOutcome::Ambiguous {
                        attempt_uid: existing.attempt_uid,
                        fence: existing.fence,
                    });
                }
                RemoteAttemptPhase::Committed => {
                    if let Some(cancelled) = self.respect_origin_cancel(store, &existing, client)? {
                        return Ok(cancelled);
                    }
                    return self.ensure_admitted_and_spawn(
                        store,
                        &existing,
                        candidate.memory_bytes,
                        candidate.cpu_millis,
                        capacity,
                        now_ms,
                        &mut spawn_holder,
                    );
                }
                RemoteAttemptPhase::Claiming => {
                    // Recover uncertain `commit_start` via `lookup_effect` (A16/A32).
                    match client.lookup_commit_effect(existing.commit_request_id) {
                        Ok(Some(receipt))
                            if receipt.attempt_uid == existing.attempt_uid
                                && receipt.fence == existing.fence =>
                        {
                            store
                                .set_remote_attempt_phase(
                                    existing.attempt_uid,
                                    RemoteAttemptPhase::Committed,
                                )
                                .map_err(|e| e.to_string())?;
                            let mut committed = existing;
                            committed.phase = RemoteAttemptPhase::Committed;
                            if let Some(cancelled) =
                                self.respect_origin_cancel(store, &committed, client)?
                            {
                                return Ok(cancelled);
                            }
                            return self.ensure_admitted_and_spawn(
                                store,
                                &committed,
                                candidate.memory_bytes,
                                candidate.cpu_millis,
                                capacity,
                                now_ms,
                                &mut spawn_holder,
                            );
                        }
                        Ok(Some(_)) => {
                            return Ok(ClaimOutcome::Rejected("receipt_mismatch".into()));
                        }
                        Ok(None) => {
                            // Origin did not commit before the cut; fail cleanly or re-claim on a
                            // later cycle after releasing the local reservation.
                            store
                                .set_remote_reservation_phase(existing.attempt_uid, "released")
                                .map_err(|e| e.to_string())?;
                            store
                                .set_remote_attempt_phase(
                                    existing.attempt_uid,
                                    RemoteAttemptPhase::FailedBeforeStart,
                                )
                                .map_err(|e| e.to_string())?;
                            return Ok(ClaimOutcome::Rejected("commit_not_found".into()));
                        }
                        Err(ClaimTransportError::NetworkCut) => {
                            return Ok(ClaimOutcome::CommitUncertain {
                                attempt_uid: existing.attempt_uid,
                                fence: existing.fence,
                                commit_request_id: existing.commit_request_id,
                            });
                        }
                        Err(ClaimTransportError::Rejected(code)) => {
                            return Ok(ClaimOutcome::Rejected(code));
                        }
                    }
                }
                RemoteAttemptPhase::FailedBeforeStart | RemoteAttemptPhase::Finished => {
                    // Previous attempt ended cleanly; allow a fresh claim below if still offered.
                }
            }
        }

        // Step 1: Local admission & 30 s reservation BEFORE claiming on A (A15).
        if let Some(wait) =
            Self::check_admission(store, &candidate.origin, candidate.memory_bytes, capacity)?
        {
            return Ok(ClaimOutcome::CapacityWait(wait));
        }

        let attempt_uid = Uuid::now_v7();
        let claim_req_id = Uuid::now_v7();
        let commit_req_id = Uuid::now_v7();
        let reservation = RemoteReservation {
            attempt_uid,
            assignment_uid: candidate.assignment_uid,
            origin: candidate.origin.clone(),
            bytes: candidate.memory_bytes,
            cpu_millis: candidate.cpu_millis,
            expires_at_ms: now_ms.saturating_add(self.reservation_ttl_ms),
            phase: "held".into(),
        };
        store
            .hold_remote_reservation(&reservation)
            .map_err(|e| e.to_string())?;

        // Step 2: Send `claim` to origin A.
        let claimed = match client.claim(
            claim_req_id,
            candidate.assignment_uid,
            candidate.expected_version,
            attempt_uid,
        ) {
            Ok(receipt) => receipt,
            Err(ClaimTransportError::NetworkCut) => {
                let _ = store.set_remote_reservation_phase(attempt_uid, "released");
                return Ok(ClaimOutcome::Rejected("network_cut_on_claim".into()));
            }
            Err(ClaimTransportError::Rejected(code)) => {
                let _ = store.set_remote_reservation_phase(attempt_uid, "released");
                return Ok(ClaimOutcome::Rejected(code));
            }
        };

        // Persist the claimed attempt + `commit_request_id` BEFORE sending `commit_start` so a
        // cut-before-reply can always be resolved via `lookup_effect`.
        let attempt = RemoteAttempt {
            attempt_uid,
            origin: candidate.origin.clone(),
            assignment_uid: candidate.assignment_uid,
            fence: claimed.fence,
            commit_request_id: commit_req_id,
            holder_uid: None,
            phase: RemoteAttemptPhase::Claiming,
        };
        store
            .record_remote_attempt(&attempt)
            .map_err(|e| e.to_string())?;

        // Step 3: Send `commit_start` to origin A.
        match client.commit_start(
            commit_req_id,
            candidate.assignment_uid,
            claimed.resource_version,
            attempt_uid,
            claimed.fence,
        ) {
            Ok(receipt) if receipt.attempt_uid == attempt_uid && receipt.fence == claimed.fence => {
                store
                    .set_remote_attempt_phase(attempt_uid, RemoteAttemptPhase::Committed)
                    .map_err(|e| e.to_string())?;
                let mut committed = attempt;
                committed.phase = RemoteAttemptPhase::Committed;
                self.ensure_admitted_and_spawn(
                    store,
                    &committed,
                    candidate.memory_bytes,
                    candidate.cpu_millis,
                    capacity,
                    now_ms,
                    &mut spawn_holder,
                )
            }
            Ok(_) => Ok(ClaimOutcome::Rejected("commit_receipt_mismatch".into())),
            Err(ClaimTransportError::NetworkCut) => {
                // Reply lost after sending commit_start: DO NOT spawn and DO NOT release commitment!
                Ok(ClaimOutcome::CommitUncertain {
                    attempt_uid,
                    fence: claimed.fence,
                    commit_request_id: commit_req_id,
                })
            }
            Err(ClaimTransportError::Rejected(code)) => {
                let _ = store.set_remote_reservation_phase(attempt_uid, "released");
                let _ = store
                    .set_remote_attempt_phase(attempt_uid, RemoteAttemptPhase::FailedBeforeStart);
                Ok(ClaimOutcome::Rejected(code))
            }
        }
    }

    /// Stop an already-running holder when origin A enters `cancel_pending`, release local
    /// reservation, mark the attempt `Finished`, and send `ack_stop` to origin A.
    pub fn handle_cancel_pending<C, K>(
        &self,
        store: &Store,
        origin: &str,
        assignment_uid: Uuid,
        client: &mut C,
        mut stop_holder: K,
    ) -> Result<ClaimOutcome, String>
    where
        C: OriginClaimClient,
        K: FnMut(&str) -> Result<(), String>,
    {
        let attempt = store
            .remote_attempt_for_assignment(origin, assignment_uid)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "no local attempt for assignment".to_string())?;
        let (phase, version) = match client.assignment_status(assignment_uid) {
            Ok(st) => st,
            Err(ClaimTransportError::NetworkCut) => {
                return Ok(ClaimOutcome::CommitUncertain {
                    attempt_uid: attempt.attempt_uid,
                    fence: attempt.fence,
                    commit_request_id: attempt.commit_request_id,
                });
            }
            Err(ClaimTransportError::Rejected(code)) => return Ok(ClaimOutcome::Rejected(code)),
        };
        if phase != AssignmentPhase::CancelPending {
            return Ok(ClaimOutcome::Rejected("not_cancel_pending".into()));
        }
        if let Some(holder) = attempt.holder_uid.as_deref()
            && attempt.phase == RemoteAttemptPhase::Running
        {
            stop_holder(holder)?;
        }
        store
            .set_remote_reservation_phase(attempt.attempt_uid, "released")
            .map_err(|e| e.to_string())?;
        store
            .set_remote_attempt_phase(attempt.attempt_uid, RemoteAttemptPhase::Finished)
            .map_err(|e| e.to_string())?;
        match client.ack_stop(
            Uuid::now_v7(),
            assignment_uid,
            version,
            attempt.attempt_uid,
            attempt.fence,
        ) {
            Ok(_) => Ok(ClaimOutcome::CancelledAndAcked {
                attempt_uid: attempt.attempt_uid,
                fence: attempt.fence,
            }),
            Err(ClaimTransportError::NetworkCut) => Ok(ClaimOutcome::CommitUncertain {
                attempt_uid: attempt.attempt_uid,
                fence: attempt.fence,
                commit_request_id: attempt.commit_request_id,
            }),
            Err(ClaimTransportError::Rejected(code)) => Ok(ClaimOutcome::Rejected(code)),
        }
    }

    fn respect_origin_cancel<C>(
        &self,
        store: &Store,
        attempt: &RemoteAttempt,
        client: &mut C,
    ) -> Result<Option<ClaimOutcome>, String>
    where
        C: OriginClaimClient,
    {
        let (phase, version) = match client.assignment_status(attempt.assignment_uid) {
            Ok(st) => st,
            Err(ClaimTransportError::NetworkCut) => {
                return Ok(Some(ClaimOutcome::CommitUncertain {
                    attempt_uid: attempt.attempt_uid,
                    fence: attempt.fence,
                    commit_request_id: attempt.commit_request_id,
                }));
            }
            Err(ClaimTransportError::Rejected(code)) => {
                return Ok(Some(ClaimOutcome::Rejected(code)));
            }
        };
        match phase {
            AssignmentPhase::CancelPending => {
                store
                    .set_remote_reservation_phase(attempt.attempt_uid, "released")
                    .map_err(|e| e.to_string())?;
                store
                    .set_remote_attempt_phase(attempt.attempt_uid, RemoteAttemptPhase::Finished)
                    .map_err(|e| e.to_string())?;
                match client.ack_stop(
                    Uuid::now_v7(),
                    attempt.assignment_uid,
                    version,
                    attempt.attempt_uid,
                    attempt.fence,
                ) {
                    Ok(_) => Ok(Some(ClaimOutcome::CancelledAndAcked {
                        attempt_uid: attempt.attempt_uid,
                        fence: attempt.fence,
                    })),
                    Err(ClaimTransportError::NetworkCut) => {
                        Ok(Some(ClaimOutcome::CommitUncertain {
                            attempt_uid: attempt.attempt_uid,
                            fence: attempt.fence,
                            commit_request_id: attempt.commit_request_id,
                        }))
                    }
                    Err(ClaimTransportError::Rejected(code)) => {
                        Ok(Some(ClaimOutcome::Rejected(code)))
                    }
                }
            }
            AssignmentPhase::Closed | AssignmentPhase::Expired => {
                store
                    .set_remote_reservation_phase(attempt.attempt_uid, "released")
                    .map_err(|e| e.to_string())?;
                store
                    .set_remote_attempt_phase(
                        attempt.attempt_uid,
                        RemoteAttemptPhase::FailedBeforeStart,
                    )
                    .map_err(|e| e.to_string())?;
                Ok(Some(ClaimOutcome::Rejected(
                    "cancelled_before_start".into(),
                )))
            }
            _ => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_admitted_and_spawn<S>(
        &self,
        store: &Store,
        attempt: &RemoteAttempt,
        memory_bytes: u64,
        cpu_millis: u32,
        capacity: LocalCapacity,
        now_ms: i64,
        spawn_holder: &mut S,
    ) -> Result<ClaimOutcome, String>
    where
        S: FnMut(Uuid, u64) -> Result<String, String>,
    {
        // Re-validate local reservation; if it expired after A committed, re-admit on B BEFORE
        // spawning (A16, acceptance #2).
        let valid_reservation = store
            .remote_reservation(attempt.attempt_uid)
            .map_err(|e| e.to_string())?
            .is_some_and(|r| r.phase == "held" && now_ms <= r.expires_at_ms);

        if !valid_reservation {
            let _ = store.set_remote_reservation_phase(attempt.attempt_uid, "released");
            if let Some(reason) =
                Self::check_admission(store, &attempt.origin, memory_bytes, capacity)?
            {
                return Ok(ClaimOutcome::WaitingReAdmission {
                    attempt_uid: attempt.attempt_uid,
                    fence: attempt.fence,
                    reason,
                });
            }
            store
                .hold_remote_reservation(&RemoteReservation {
                    attempt_uid: attempt.attempt_uid,
                    assignment_uid: attempt.assignment_uid,
                    origin: attempt.origin.clone(),
                    bytes: memory_bytes,
                    cpu_millis,
                    expires_at_ms: now_ms.saturating_add(self.reservation_ttl_ms),
                    phase: "held".into(),
                })
                .map_err(|e| e.to_string())?;
        }

        // Persist spawn intent BEFORE invoking holder, then convert reservation to consumed (A15).
        store
            .set_remote_attempt_phase(attempt.attempt_uid, RemoteAttemptPhase::SpawnIntended)
            .map_err(|e| e.to_string())?;
        store
            .set_remote_reservation_phase(attempt.attempt_uid, "consumed")
            .map_err(|e| e.to_string())?;

        let holder_uid = match spawn_holder(attempt.attempt_uid, attempt.fence) {
            Ok(id) => id,
            Err(err) => {
                let _ = store
                    .set_remote_attempt_phase(attempt.attempt_uid, RemoteAttemptPhase::Ambiguous);
                return Err(err);
            }
        };
        store
            .bind_remote_attempt_holder(attempt.attempt_uid, &holder_uid)
            .map_err(|e| e.to_string())?;
        Ok(ClaimOutcome::Started {
            attempt_uid: attempt.attempt_uid,
            fence: attempt.fence,
            holder_uid,
        })
    }
}

#[cfg(test)]
#[path = "claim_tests.rs"]
mod tests;
