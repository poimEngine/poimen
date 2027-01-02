//! Work that outlives the request that asked for it. The caller names it with
//! its own UUIDv7 and asks later how it ended.
use super::*;
use std::sync::Arc;

const MAX_RUNNING_JOBS: usize = 4;
const KEPT_JOBS: usize = 64;

struct Job<S> {
    principal: String,
    workspace: String,
    /// What it works on, when only one job at a time may do so.
    target: Option<Vec<u8>>,
    stop: Arc<AtomicBool>,
    done: bool,
    state: S,
}

pub(crate) struct Jobs<S> {
    map: Mutex<BTreeMap<Uuid, Job<S>>>,
    ended: Condvar,
}
impl<S> Default for Jobs<S> {
    fn default() -> Self {
        Self {
            map: Mutex::default(),
            ended: Condvar::new(),
        }
    }
}

impl<S: Clone> Jobs<S> {
    /// Reserve a place before anything durable is written. The flag stops it.
    pub(crate) fn admit(
        &self,
        principal: &str,
        workspace: &str,
        request: Uuid,
        target: Option<Vec<u8>>,
        state: S,
    ) -> Outcome<Arc<AtomicBool>> {
        let mut jobs = lock(&self.map);
        // The same ID can arrive at once for two worktrees.
        if jobs.contains_key(&request) {
            return Err("idempotency_conflict");
        }
        if target.is_some() && jobs.values().any(|j| !j.done && j.target == target) {
            return Err("already_running");
        }
        if jobs.values().filter(|j| !j.done).count() >= MAX_RUNNING_JOBS {
            return Err("resource_capacity");
        }
        while jobs.len() >= KEPT_JOBS {
            let old = jobs.iter().find(|(_, j)| j.done).map(|(id, _)| *id);
            jobs.remove(&old.ok_or("resource_capacity")?);
        }
        let stop = Arc::<AtomicBool>::default();
        let job = Job {
            principal: principal.into(),
            workspace: workspace.into(),
            target,
            stop: Arc::clone(&stop),
            done: false,
            state,
        };
        jobs.insert(request, job);
        Ok(stop)
    }

    pub(crate) fn forget(&self, request: Uuid) {
        lock(&self.map).remove(&request);
    }

    /// Whether it ended, and its last state, while this daemon keeps it.
    pub(crate) fn state(&self, request: Uuid) -> Option<(bool, S)> {
        let jobs = lock(&self.map);
        jobs.get(&request).map(|j| (j.done, j.state.clone()))
    }

    pub(super) fn finish(&self, request: Uuid, state: S) {
        if let Some(job) = lock(&self.map).get_mut(&request) {
            job.state = state;
            job.done = true;
        }
        self.ended.notify_all();
    }

    /// The job as this daemon knows it, after waiting for its end.
    pub(crate) fn follow(
        &self,
        principal: &str,
        workspace: &str,
        request: Uuid,
        until: Instant,
        gone: &dyn Fn() -> bool,
    ) -> Option<S> {
        let mut jobs = lock(&self.map);
        loop {
            let job = jobs
                .get(&request)
                .filter(|j| j.principal == principal && j.workspace == workspace)?;
            let left = until.saturating_duration_since(Instant::now());
            if job.done || left.is_zero() || gone() {
                return Some(job.state.clone());
            }
            (jobs, _) = self
                .ended
                .wait_timeout(jobs, left.min(Duration::from_millis(100)))
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(crate) fn cancel(&self, principal: &str, workspace: &str, request: Uuid) {
        if let Some(job) = lock(&self.map)
            .get(&request)
            .filter(|j| j.principal == principal && j.workspace == workspace)
        {
            job.stop.store(true, Ordering::SeqCst);
        }
    }
}
