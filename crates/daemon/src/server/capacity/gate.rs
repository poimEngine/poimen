//! Ordering advice transfers the right to sample, never the right to launch.
use crate::store::attempts::Ticket;
use poimen_sdk::{
    AdmissionQueue, AdmissionRequest, CapacityRequest, HostMemorySnapshot, SessionResourceSnapshot,
};
use std::collections::{BTreeMap, VecDeque};
use uuid::Uuid;

#[derive(PartialEq)]
pub(super) enum Identity {
    Client(String),
    Pattern(Uuid),
}

struct Waiter {
    entry: CapacityRequest,
    expires: u64,
    retry: Option<(Identity, String)>,
}

// The short SQLite ticket still expires after 750 ms. Only keep age across
// explicit retries with the same identity, arguments, role and memory demand.
const RETRY_WINDOW_MS: u64 = 120_000;

#[derive(Default)]
pub(crate) struct Gate {
    pub(super) cache: crate::admission::Cache,
    active: BTreeMap<Uuid, Waiter>,
    previous: VecDeque<Waiter>,
    preferred: Option<Uuid>,
}

impl Gate {
    pub(super) fn join(
        &mut self,
        uid: Uuid,
        ticket: Ticket,
        retry: Option<(Identity, String)>,
        request: &AdmissionRequest,
        now: u64,
    ) {
        // An identical live ticket has already consumed its retry history.
        // SQLite can reuse a position after expiry, so check the deadline too.
        if self.active.get(&uid).is_some_and(|w| {
            w.expires == ticket.deadline_ms
                && w.expires > now
                && w.entry.ticket == ticket.position
                && w.retry == retry
                && w.entry.request == *request
        }) {
            return;
        }
        self.previous.retain(|w| w.expires > now);
        let mut queued_at_ms = now;
        if retry.is_some()
            && let Some(i) = self.previous.iter().position(|w| w.retry == retry)
            && let Some(prior) = self.previous.remove(i)
            && prior.entry.request == *request
        {
            queued_at_ms = prior.entry.queued_at_ms;
        }
        self.active.insert(
            uid,
            Waiter {
                entry: CapacityRequest {
                    ticket: ticket.position,
                    queued_at_ms,
                    request: request.clone(),
                    authorized: true,
                },
                expires: ticket.deadline_ms,
                retry,
            },
        );
    }

    pub(super) fn leave(&mut self, uid: Uuid, timeout: Option<u64>) -> Option<String> {
        if self.preferred == Some(uid) {
            self.preferred = None;
        }
        let mut waiter = self.active.remove(&uid)?;
        let now = timeout?;
        let detail = format!(
            "demand_bytes={} age_ms={}",
            waiter.entry.request.estimated_bytes,
            now.saturating_sub(waiter.entry.queued_at_ms)
        );
        if waiter.retry.is_some() {
            if self.previous.len() == crate::queue::CAPACITY {
                self.previous.pop_front();
            }
            waiter.expires = now.saturating_add(RETRY_WINDOW_MS);
            self.previous.push_back(waiter);
        }
        Some(detail)
    }

    pub(super) fn may_sample(&self, uid: Uuid, first: bool) -> bool {
        self.preferred.map_or(first, |chosen| chosen == uid)
    }

    /// Recompute after each sample, including when a different caller was
    /// preferred last time. Ignore expired and unknown selections.
    pub(super) fn select(
        &mut self,
        policy: &dyn AdmissionQueue,
        host: &HostMemorySnapshot,
        sessions: &[SessionResourceSnapshot],
        sampled_at: u64,
        now: u64,
    ) -> Option<Uuid> {
        let live = self.active.iter().filter(|(_, w)| w.expires > now);
        let candidates: Vec<_> = live.clone().map(|(_, w)| w.entry.clone()).collect();
        let choice = policy.select_waiting(&candidates, host, sessions, sampled_at, now);
        self.preferred = live
            .into_iter()
            .find(|(_, w)| Some(w.entry.ticket) == choice)
            // Even an external policy cannot monopolize sampling with work
            // that violates the host floor. Recheck again before reserving.
            .filter(|(_, w)| w.entry.request.capacity_error(host, sessions).is_none())
            .map(|(&uid, _)| uid);
        self.preferred
    }

    pub(super) fn resume_fifo(&mut self) {
        self.preferred = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::estimate;
    use poimen_sdk::{CommunityGovernor, ResourceGovernor, ResourceRole};

    struct Pick(u64);
    impl AdmissionQueue for Pick {
        fn select_waiting(
            &self,
            queue: &[CapacityRequest],
            _: &HostMemorySnapshot,
            _: &[SessionResourceSnapshot],
            sampled: u64,
            now: u64,
        ) -> Option<u64> {
            assert_eq!(sampled, 1);
            assert!(queue.iter().all(|w| w.authorized && w.queued_at_ms <= now));
            Some(self.0)
        }
    }

    fn ticket(position: u64, deadline_ms: u64) -> Ticket {
        Ticket {
            position,
            first: position == 1,
            deadline_ms,
        }
    }

    #[test]
    fn only_a_live_selection_transfers_sampling_and_cancellation_restores_fifo() {
        let community: &dyn ResourceGovernor = &CommunityGovernor::default();
        assert!(community.admission_queue().is_none());
        let host = HostMemorySnapshot {
            total_bytes: 1024 << 20,
            budget_bytes: 1024 << 20,
            available_bytes: 768 << 20,
        };
        let mut gate = Gate::default();
        let (first, next) = (Uuid::now_v7(), Uuid::now_v7());
        gate.join(
            first,
            ticket(1, 50),
            None,
            &estimate(ResourceRole::Worker),
            1,
        );
        gate.join(next, ticket(2, 60), None, &estimate(ResourceRole::Lead), 2);
        assert!(gate.may_sample(first, true));
        assert!(!gate.may_sample(next, false));
        assert_eq!(gate.select(&Pick(9), &host, &[], 1, 3), None);
        assert_eq!(gate.select(&Pick(2), &host, &[], 1, 4), Some(next));
        assert!(!gate.may_sample(first, true));
        assert!(gate.may_sample(next, false));
        gate.leave(next, None);
        assert!(gate.may_sample(first, true));
        assert_eq!(gate.select(&Pick(2), &host, &[], 1, 5), None);
        assert_eq!(gate.select(&Pick(1), &host, &[], 1, 50), None);
    }

    #[test]
    fn rejoining_the_same_live_ticket_preserves_retry_age_and_deadline() {
        let mut gate = Gate::default();
        let uid = Uuid::now_v7();
        let key = || Some((Identity::Pattern(uid), "digest".into()));
        let request = estimate(ResourceRole::Worker);
        gate.join(uid, ticket(1, 750), key(), &request, 0);
        gate.leave(uid, Some(750));
        gate.join(uid, ticket(2, 60_750), key(), &request, 60_000);
        gate.join(uid, ticket(2, 60_750), key(), &request, 60_100);
        assert_eq!(gate.active[&uid].entry.queued_at_ms, 0);
        assert_eq!(gate.active[&uid].expires, 60_750);
        gate.join(uid, ticket(2, 61_500), key(), &request, 60_750);
        assert_eq!(gate.active[&uid].entry.queued_at_ms, 60_750);
    }

    #[test]
    fn a_selector_cannot_transfer_sampling_to_a_request_below_the_host_floor() {
        let mut gate = Gate::default();
        let (first, next) = (Uuid::now_v7(), Uuid::now_v7());
        let host = HostMemorySnapshot {
            total_bytes: 1024 << 20,
            budget_bytes: 1024 << 20,
            available_bytes: 340 << 20,
        };
        gate.join(first, ticket(1, 50), None, &estimate(ResourceRole::Idle), 1);
        gate.join(
            next,
            ticket(2, 60),
            None,
            &estimate(ResourceRole::Worker),
            2,
        );
        assert_eq!(gate.select(&Pick(2), &host, &[], 1, 3), None);
        assert!(gate.may_sample(first, true));
        assert_eq!(gate.select(&Pick(1), &host, &[], 1, 4), Some(first));
    }

    #[test]
    fn only_matching_capacity_retries_keep_age_and_never_a_reservation() {
        let mut gate = Gate::default();
        let worker = estimate(ResourceRole::Worker);
        let key = |digest: &str| Some((Identity::Client("job".into()), digest.into()));
        let mut attempt = |at, key, req: &AdmissionRequest, timeout| {
            let uid = Uuid::now_v7();
            gate.join(uid, ticket(1, at + 750), key, req, at);
            let detail = gate.leave(uid, timeout);
            assert!(gate.active.is_empty());
            detail
        };
        attempt(0, key("a"), &worker, Some(750));
        let retry = attempt(60_000, key("a"), &worker, Some(60_750));
        assert_eq!(
            retry.as_deref(),
            Some("demand_bytes=134217728 age_ms=60750")
        );
        let fresh = Some("demand_bytes=134217728 age_ms=750".to_string());
        assert_eq!(attempt(70_000, key("b"), &worker, Some(70_750)), fresh);
        let changed = attempt(
            80_000,
            key("b"),
            &estimate(ResourceRole::Idle),
            Some(80_750),
        );
        assert_eq!(changed.as_deref(), Some("demand_bytes=67108864 age_ms=750"));
        attempt(90_000, key("c"), &worker, None);
        assert_eq!(attempt(100_000, key("c"), &worker, Some(100_750)), fresh);
        assert_eq!(attempt(230_000, key("c"), &worker, Some(230_750)), fresh);
        attempt(240_000, None, &worker, Some(240_750));
        assert_eq!(attempt(250_000, None, &worker, Some(250_750)), fresh);
    }
}
