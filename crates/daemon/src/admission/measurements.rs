//! One caller samples at a time. No registry, store or admission guard crosses
//! holder IPC. A failed refresh never falls back to the previous observation.
use super::{Candidate, host};
use crate::holder_client::probe_with_timeout;
use poimen_domain::session::{SessionId, State};
use poimen_sdk::{AdmissionDecision, AdmissionRequest, ResourceGovernor, SessionResourceSnapshot};
use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, Instant};

pub(crate) const MAX_AGE: Duration = Duration::from_millis(100);
const MARGIN: u64 = 64 << 20;
pub(super) type Failure = &'static str;

/// A missing process is a reason to ask the holder about this session, never
/// evidence that the reservation can be discarded.
#[derive(Debug)]
pub(crate) struct MeasureError {
    pub reason: Failure,
    pub refresh: Option<SessionId>,
}

impl MeasureError {
    fn identity(id: SessionId, reason: Failure) -> Self {
        Self {
            reason,
            refresh: Some(id),
        }
    }
}

impl From<Failure> for MeasureError {
    fn from(reason: Failure) -> Self {
        Self {
            reason,
            refresh: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Cache(BTreeMap<SessionId, Entry>);

pub(super) struct Entry {
    target: Candidate,
    child_birth: String,
    observation: Option<(Instant, SessionResourceSnapshot)>,
}

pub(crate) struct Batch {
    host: host::Reading,
    pub sessions: Vec<SessionResourceSnapshot>,
    pub oldest: Instant,
    pub reused: usize,
}

impl Batch {
    // Test both the role's budget and the host/cgroup floor using the same
    // accounting as admission. The margin triggers a refresh, never a denial.
    fn near_limit(&self, req: &AdmissionRequest) -> bool {
        let mut probe = req.clone();
        probe.estimated_bytes = probe.estimated_bytes.saturating_add(MARGIN);
        self.host
            .snapshot()
            .is_none_or(|host| probe.capacity_error(&host, &self.sessions).is_some())
    }

    pub(crate) fn snapshot(&self) -> Option<poimen_sdk::HostMemorySnapshot> {
        self.host.snapshot()
    }

    pub(crate) fn degraded(&self) -> bool {
        self.host.snapshot().is_none()
    }

    /// Processes of the daemon that are not sessions. One that just ended costs nothing.
    pub(crate) fn charge(&mut self, pids: &std::collections::BTreeSet<u32>) {
        let used: u64 = pids.iter().filter_map(|&pid| host::rss(pid)).sum();
        self.host.budget = self.host.budget.map(|b| b.saturating_sub(used));
    }

    #[cfg(test)]
    pub(crate) fn decide(
        &self,
        req: &AdmissionRequest,
        governor: &dyn ResourceGovernor,
    ) -> (Option<&'static str>, AdmissionDecision) {
        self.decide_with_exempt(req, governor, &std::collections::BTreeSet::new())
    }

    /// Evaluate memory floor across every live session, while excluding idle sessions
    /// of terminal event pattern runs from `max_concurrent` slot counting (still charging
    /// their committed memory against the host budget passed to the governor).
    pub(crate) fn decide_with_exempt(
        &self,
        req: &AdmissionRequest,
        governor: &dyn ResourceGovernor,
        exempt_concurrency: &std::collections::BTreeSet<SessionId>,
    ) -> (Option<&'static str>, AdmissionDecision) {
        if let Some(host) = self.host.snapshot() {
            let floor = req.capacity_error(&host, &self.sessions);
            if exempt_concurrency.is_empty()
                || !self
                    .sessions
                    .iter()
                    .any(|s| exempt_concurrency.contains(&s.session))
            {
                return (floor, governor.admit(req, &host, &self.sessions));
            }
            let mut active = Vec::with_capacity(self.sessions.len());
            let mut exempt_bytes = 0u64;
            for s in &self.sessions {
                if exempt_concurrency.contains(&s.session) {
                    exempt_bytes = exempt_bytes
                        .saturating_add(s.committed_bytes().unwrap_or(s.reservation_bytes));
                } else {
                    active.push(s.clone());
                }
            }
            let mut adjusted = host;
            adjusted.budget_bytes = adjusted.budget_bytes.saturating_sub(exempt_bytes);
            return (floor, governor.admit(req, &adjusted, &active));
        }
        // Never start a second session from incomplete telemetry. This also
        // covers reservations whose children have not appeared yet.
        let error = if self.sessions.is_empty() {
            req.first_capacity_error(self.host.budget, self.host.available)
        } else {
            Some("memory unknown")
        };
        match error {
            Some(reason) => (
                Some(reason),
                AdmissionDecision::Queue {
                    reason: format!("queued: resource_capacity ({reason})"),
                },
            ),
            None => (
                None,
                governor.admit_unmeasured(req, self.host.budget, self.host.available),
            ),
        }
    }
}

impl Entry {
    pub(super) fn new(target: &Candidate) -> Result<Self, MeasureError> {
        target.holder.as_ref().ok_or("missing holder")?;
        Ok(Self {
            child_birth: poimen_local::process_birth(target.child.ok_or("missing child")?)
                .map_err(|_| MeasureError::identity(target.id, "child identity changed"))?,
            target: target.clone(),
            observation: None,
        })
    }

    pub(super) fn verify(&self) -> Result<(), MeasureError> {
        let holder = self.target.holder.as_ref().ok_or("missing holder")?;
        holder
            .verify(holder.pid)
            .map_err(|_| MeasureError::identity(self.target.id, "holder identity changed"))?;
        let child = self.target.child.ok_or("missing child")?;
        if poimen_local::process_birth(child).ok().as_ref() != Some(&self.child_birth) {
            return Err(MeasureError::identity(
                self.target.id,
                "child identity changed",
            ));
        }
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        fresh: bool,
        deadline: Instant,
    ) -> Result<Reading, MeasureError> {
        if let Err(reason) = self.verify() {
            self.observation = None;
            return Err(reason);
        }
        if !fresh
            && let Some((at, obs)) = &self.observation
            && at.elapsed() < MAX_AGE
        {
            return Ok((*at, obs.clone(), true));
        }
        self.observation = None;
        let t = &self.target;
        let at = Instant::now();
        let timeout = MAX_AGE.min(deadline.saturating_duration_since(at));
        if timeout.is_zero() {
            return Err("deadline".into());
        }
        let (meta, status) =
            probe_with_timeout(&t.dir, t.id, timeout).map_err(|_| "holder unavailable")?;
        if Some(meta.holder_pid) != t.holder.as_ref().map(|p| p.pid)
            || Some(status.child_pid) != t.child
        {
            return Err("holder identity changed".into());
        }
        if status.exit.is_some() {
            return Err(MeasureError::identity(t.id, "child exited"));
        }
        if status
            .history
            .as_ref()
            .is_some_and(|h| h.last_error.is_some())
        {
            return Err("history recovery pending".into());
        }
        let mut obs =
            SessionResourceSnapshot::from_holder_status(t.id, t.reservation.role, true, 0, &status);
        obs.effective_memory_bytes().ok_or("memory unknown")?;
        obs.reservation_bytes = t.reservation.estimated_bytes;
        self.observation = Some((at, obs.clone()));
        Ok((at, obs, false))
    }
}

pub(super) type Reading = (Instant, SessionResourceSnapshot, bool);

fn readings(
    entries: &mut [&mut Entry],
    fresh: bool,
    deadline: Instant,
) -> Result<Vec<Reading>, MeasureError> {
    let chunks = in_chunks(entries, |chunk| {
        chunk
            .iter_mut()
            .map(|entry| entry.observe(fresh, deadline))
            .collect::<Result<Vec<_>, _>>()
    })?;
    Ok(chunks
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect())
}

/// Give each worker a share of `items` and return what each made of it, in order.
pub(super) fn in_chunks<T: Send, R: Send>(
    items: &mut [T],
    read: impl Fn(&mut [T]) -> R + Sync,
) -> Result<Vec<R>, Failure> {
    // Limit both thread count and concurrent /proc scans, even when the
    // directory contains hundreds of sessions. Preserve registry order.
    const WORKERS: usize = 4;
    if items.len() < 2 {
        return Ok(vec![read(items)]);
    }
    let read = &read;
    std::thread::scope(|scope| {
        let mut jobs = Vec::new();
        let size = items.len().div_ceil(WORKERS);
        for chunk in items.chunks_mut(size) {
            jobs.push(
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || read(chunk))
                    .map_err(|_| "sampler unavailable")?,
            );
        }
        jobs.into_iter()
            .map(|job| job.join().map_err(|_| "sampler unavailable"))
            .collect()
    })
}

impl Cache {
    pub(crate) fn measure(
        &mut self,
        req: &AdmissionRequest,
        candidates: &[Candidate],
        deadline: Instant,
    ) -> Result<Batch, MeasureError> {
        self.0
            .retain(|id, _| candidates.binary_search_by_key(id, |c| c.id).is_ok());
        let first = self.collect(candidates, false, deadline)?;
        if first.reused != 0 && (first.near_limit(req) || first.oldest.elapsed() >= MAX_AGE) {
            return self.collect(candidates, true, deadline);
        }
        Ok(first)
    }

    fn collect(
        &mut self,
        candidates: &[Candidate],
        fresh: bool,
        deadline: Instant,
    ) -> Result<Batch, MeasureError> {
        let mut oldest = Instant::now();
        let mut reused = 0;
        let mut pending = 0u64;
        let mut sessions = Vec::with_capacity(candidates.len());
        let mut infrastructure = vec![std::process::id()];
        for target in candidates {
            let reserved = target.reservation.estimated_bytes;
            if target.state == State::Starting && target.child.is_none() {
                if target.holder.is_some() || self.0.contains_key(&target.id) {
                    return Err("unconfirmed start".into());
                }
                // A launch with no confirmed child still owns its full reservation.
                pending = pending.saturating_add(reserved);
                sessions.push(SessionResourceSnapshot {
                    session: target.id,
                    role: target.reservation.role,
                    has_unsaved_work: true,
                    rss_bytes: None,
                    reservation_bytes: reserved,
                    cgroup_memory_bytes: None,
                    scrollback_bytes: None,
                    descendant_count: 0,
                    idle_secs: 0,
                });
                continue;
            }
            let holder = target.holder.as_ref().ok_or("missing holder")?;
            target.child.ok_or("missing child")?;
            let entry = match self.0.entry(target.id) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(Entry::new(target)?)
                }
                std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
            };
            // Session ids never migrate between process generations. A changed
            // identity needs reconciliation, not a second chance at this sample.
            if entry.target.holder != target.holder
                || entry.target.child != target.child
                || entry.target.attempt != target.attempt
            {
                return Err("holder identity changed".into());
            }
            if &entry.target != target {
                entry.target = target.clone();
                entry.observation = None;
            }
            infrastructure.push(holder.pid);
        }
        let mut entries: Vec<_> = self.0.values_mut().collect();
        for (at, observed, hit) in readings(&mut entries, fresh, deadline)? {
            let reserved = observed.reservation_bytes;
            oldest = oldest.min(at);
            reused += usize::from(hit);
            let used = observed.effective_memory_bytes().ok_or("memory unknown")?;
            pending = pending.saturating_add(reserved.saturating_sub(used));
            sessions.push(observed);
        }
        sessions.sort_unstable_by_key(|s| s.session);
        // Host headroom already reflects resident pages. Charge only the
        // outstanding fraction, and charge daemon/holder RSS once to the budget.
        let mut host = host::read()?;
        host.available = host.available.map(|free| free.saturating_sub(pending));
        for pid in infrastructure {
            if let Some(rss) = host::rss(pid) {
                host.budget = host.budget.map(|budget| budget.saturating_sub(rss));
            } else {
                host.incomplete = true;
            }
        }
        // The first holder or child may have disappeared while another replied.
        for entry in self.0.values() {
            entry.verify()?;
        }
        Ok(Batch {
            host,
            sessions,
            oldest,
            reused,
        })
    }
}

/// One bounded, optional diagnostic per request. Log only known reason codes,
/// never command lines, labels, environment, request keys or policy text.
pub(crate) struct Report {
    pub start: Instant,
    pub outcome: &'static str,
    pub reason: &'static str,
    pub age: Option<Duration>,
    pub reused: usize,
}

impl Report {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            outcome: "queued",
            reason: "too slow to measure",
            age: None,
            reused: 0,
        }
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        if std::env::var_os("POIMEN_ADMISSION_LOG").as_deref() == Some(std::ffi::OsStr::new("1")) {
            let event = serde_json::json!({
                "event":"admission","outcome":self.outcome,"reason":self.reason,
                "sample_age_ms":self.age.map(|d| d.as_millis() as u64),
                "wait_ms":self.start.elapsed().as_millis() as u64,"reused":self.reused
            });
            let _ = writeln!(std::io::stderr().lock(), "{event}");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::admission::estimate;
    use crate::store::attempts::Process;
    use poimen_sdk::ResourceRole;

    fn sample() -> Entry {
        let pid = std::process::id();
        let birth = poimen_local::process_birth(pid).unwrap();
        let reservation = estimate(ResourceRole::Active);
        let id = SessionId::new(1);
        let observation = SessionResourceSnapshot {
            session: id,
            role: reservation.role,
            has_unsaved_work: true,
            rss_bytes: Some(4096),
            reservation_bytes: reservation.estimated_bytes,
            cgroup_memory_bytes: None,
            scrollback_bytes: None,
            descendant_count: 0,
            idle_secs: 0,
        };
        Entry {
            target: Candidate {
                id,
                reservation,
                dir: "/nonexistent/poimen-test".into(),
                holder: Some(Process {
                    pid,
                    birth: birth.clone(),
                }),
                child: Some(pid),
                attempt: None,
                state: State::Running,
            },
            child_birth: birth,
            observation: Some((Instant::now(), observation)),
        }
    }

    #[test]
    fn only_a_fresh_matching_observation_can_be_reused() {
        let mut entry = sample();
        let deadline = Instant::now() + Duration::from_secs(2);
        let (at, _, hit) = entry.observe(false, deadline).unwrap();
        assert!(hit);
        entry.observation.as_mut().unwrap().0 = at - MAX_AGE;
        assert_eq!(
            entry.observe(false, deadline).unwrap_err().reason,
            "holder unavailable"
        );
        assert!(entry.observation.is_none());

        let mut entry = sample();
        entry.child_birth = "earlier child".into();
        assert_eq!(
            entry.observe(false, deadline).unwrap_err().reason,
            "child identity changed"
        );
        assert!(entry.observation.is_none());
        let mut entry = sample();
        entry.target.holder.as_mut().unwrap().birth = "earlier holder".into();
        assert_eq!(
            entry.observe(false, deadline).unwrap_err().reason,
            "holder identity changed"
        );
    }

    #[test]
    fn missing_usage_or_replaced_holder_cannot_fund_another_start() {
        let mut entry = sample();
        entry.observation.as_mut().unwrap().1.rss_bytes = None;
        let mut target = entry.target.clone();
        let mut cache = Cache(BTreeMap::from([(target.id, entry)]));
        let req = estimate(ResourceRole::Active);
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(matches!(
            cache.measure(&req, &[target.clone()], deadline),
            Err(MeasureError {
                reason: "memory unknown",
                ..
            })
        ));
        target.holder.as_mut().unwrap().pid += 1;
        assert!(matches!(
            cache.measure(&req, &[target], deadline),
            Err(MeasureError {
                reason: "holder identity changed",
                ..
            })
        ));
    }

    #[test]
    fn refresh_margin_covers_both_budget_and_physical_headroom() {
        let req = estimate(ResourceRole::Active);
        let mut batch = Batch {
            host: host::Reading {
                total: Some(2048 << 20),
                available: Some(1024 << 20),
                budget: Some(1024 << 20),
                incomplete: false,
                limited: false,
            },
            sessions: vec![sample().observation.unwrap().1],
            oldest: Instant::now(),
            reused: 1,
        };
        assert!(!batch.near_limit(&req));
        batch.host.budget = Some(320 << 20);
        assert!(
            req.capacity_error(&batch.host.snapshot().unwrap(), &batch.sessions)
                .is_none()
        );
        assert!(batch.near_limit(&req));
        batch.host.budget = Some(1024 << 20);
        batch.host.available = Some(req.estimated_bytes + req.headroom_bytes() + MARGIN - 1);
        assert!(batch.near_limit(&req));
        *batch.host.available.as_mut().unwrap() += 1;
        assert!(!batch.near_limit(&req));
        let mut entry = sample();
        assert!(entry.observe(true, Instant::now() + MAX_AGE).is_err());
        assert!(entry.observation.is_none());
    }

    #[test]
    fn incomplete_telemetry_allows_only_a_first_terminal_within_known_limits() {
        let req = estimate(ResourceRole::Active);
        let governor = poimen_sdk::CommunityGovernor::default();
        let mut batch = Batch {
            host: host::Reading::default(),
            oldest: Instant::now(),
            reused: 0,
            sessions: vec![],
        };
        assert!(batch.degraded());
        assert_eq!(
            batch.decide(&req, &governor),
            (None, AdmissionDecision::Allow)
        );
        assert!(matches!(
            batch
                .decide(&req, &poimen_sdk::CommunityGovernor { max_concurrent: 0 })
                .1,
            AdmissionDecision::Queue { .. }
        ));
        batch.host.budget = Some(0);
        assert_eq!(batch.decide(&req, &governor).0, Some("budget"));
        batch.host.budget = Some(1024 << 20);
        batch.host.available = Some(300 << 20);
        assert_eq!(batch.decide(&req, &governor).0, Some("host headroom"));
        batch.host.available = Some(512 << 20);
        batch.sessions.push(sample().observation.unwrap().1);
        assert_eq!(batch.decide(&req, &governor).0, Some("memory unknown"));
    }

    #[test]
    fn an_unconfirmed_start_is_never_zero_usage() {
        let mut target = sample().target;
        let mut cache = Cache::default();
        let req = estimate(ResourceRole::Active);
        let deadline = Instant::now() + Duration::from_secs(2);
        target.state = State::Starting;
        target.child = None;
        assert!(matches!(
            cache.measure(&req, &[target.clone()], deadline),
            Err(MeasureError {
                reason: "unconfirmed start",
                ..
            })
        ));
        target.holder = None;
        let batch = cache.measure(&req, &[target], deadline).unwrap();
        assert_eq!(
            batch.sessions[0].committed_bytes(),
            Some(req.estimated_bytes)
        );
    }

    #[test]
    fn exempt_terminal_event_sessions_do_not_count_toward_concurrency_but_keep_memory_budget() {
        let req = estimate(ResourceRole::Active);
        let governor = poimen_sdk::CommunityGovernor { max_concurrent: 1 };
        let idle = sample().observation.unwrap().1;
        let idle_id = idle.session;
        let batch = Batch {
            host: host::Reading {
                total: Some(2048 << 20),
                available: Some(1024 << 20),
                budget: Some(1024 << 20),
                incomplete: false,
                limited: false,
            },
            sessions: vec![idle],
            oldest: Instant::now(),
            reused: 0,
        };
        assert!(matches!(
            batch.decide(&req, &governor).1,
            AdmissionDecision::Queue { .. }
        ));
        let exempt = std::collections::BTreeSet::from([idle_id]);
        assert_eq!(
            batch.decide_with_exempt(&req, &governor, &exempt),
            (None, AdmissionDecision::Allow)
        );
    }
}
