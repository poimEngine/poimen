//! Single-owner scheduling state. Workers take a ticket, never a queue lock.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) const CAPACITY: usize = 4096;
const WORKERS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Converged,
    /// Stop retrying. An explicit signal or a fresh safety evaluation must
    /// recheck the policy before attempting any work.
    WaitForChange,
    Transient,
}

enum State {
    Ready,
    Running { dirty: bool, ticket: Uuid },
    Delayed(Instant),
}

struct Entry {
    state: State,
    failures: u8,
}

#[derive(Default)]
pub(super) struct Queue {
    entries: BTreeMap<Uuid, Entry>,
    ready: VecDeque<Uuid>,
    delayed: BTreeSet<(Instant, Uuid)>,
    running: usize,
}

#[derive(Debug)]
pub(super) struct Ticket {
    pub uid: Uuid,
    id: Uuid,
}

pub(super) fn jitter(max_ms: u64) -> Duration {
    // The low bytes of a v7 UUID provide independent timer dispersion.
    Duration::from_millis((Uuid::now_v7().as_u128() as u64) % (max_ms + 1))
}

pub(super) fn delay(failures: u8) -> Duration {
    let base = (250u64 << failures.min(7)).min(30_000);
    Duration::from_millis(base) + jitter((base / 4).min(30_000 - base))
}

impl Queue {
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn next_retry(&self) -> Option<Instant> {
        self.delayed.first().map(|(when, _)| *when)
    }

    /// False means the caller must keep a rescan pending. A repeated key
    /// never needs another slot, even when all slots are occupied.
    pub fn signal(&mut self, uid: Uuid, explicit: bool) -> bool {
        if let Some(entry) = self.entries.get_mut(&uid) {
            match &mut entry.state {
                State::Running { dirty, .. } => *dirty = true,
                State::Delayed(when) if explicit => {
                    self.delayed.remove(&(*when, uid));
                    entry.state = State::Ready;
                    entry.failures = 0;
                    self.ready.push_back(uid);
                }
                _ => {}
            }
            return true;
        }
        if self.len() >= CAPACITY {
            return false;
        }
        self.entries.insert(
            uid,
            Entry {
                state: State::Ready,
                failures: 0,
            },
        );
        self.ready.push_back(uid);
        true
    }

    pub fn take(&mut self, now: Instant) -> Option<Ticket> {
        if self.running >= WORKERS {
            return None;
        }
        while let Some(&(when, uid)) = self.delayed.first() {
            if when > now {
                break;
            }
            self.delayed.pop_first();
            self.entries.get_mut(&uid).expect("delayed entry").state = State::Ready;
            self.ready.push_back(uid);
        }
        let uid = self.ready.pop_front()?;
        let id = Uuid::now_v7();
        self.entries.get_mut(&uid).expect("ready entry").state = State::Running {
            dirty: false,
            ticket: id,
        };
        self.running += 1;
        Some(Ticket { uid, id })
    }

    pub fn finish(&mut self, job: Ticket, outcome: Outcome, now: Instant) -> bool {
        let uid = job.uid;
        let Some(entry) = self.entries.get_mut(&uid) else {
            return false;
        };
        let State::Running { dirty, ticket } = entry.state else {
            return false;
        };
        if ticket != job.id {
            return false;
        }
        self.running -= 1;
        if dirty {
            entry.state = State::Ready;
            entry.failures = 0;
            self.ready.push_back(uid);
        } else if outcome == Outcome::Transient {
            let when = now + delay(entry.failures);
            entry.failures = entry.failures.saturating_add(1);
            entry.state = State::Delayed(when);
            self.delayed.insert((when, uid));
        } else {
            self.entries.remove(&uid);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exclusive_workers_and_dirty_key() {
        let mut q = Queue::default();
        let now = Instant::now();
        let uid = Uuid::now_v7();
        for _ in 0..100 {
            assert!(q.signal(uid, true));
        }
        assert_eq!(q.len(), 1);
        let running = q.take(now).unwrap();
        for _ in 0..100 {
            assert!(q.signal(uid, true));
        }
        assert!(q.take(now).is_none());
        for _ in 0..4 {
            q.signal(Uuid::now_v7(), true);
        }
        let mut other = vec![];
        for _ in 0..3 {
            other.push(q.take(now).unwrap());
        }
        assert!(q.take(now).is_none());
        assert!(q.finish(running, Outcome::Converged, now));
        let next = q.take(now).unwrap();
        assert_ne!(next.uid, uid);
        assert!(q.take(now).is_none());
        q.finish(next, Outcome::Converged, now);
        let again = q.take(now).unwrap();
        assert_eq!(again.uid, uid);
        q.finish(again, Outcome::Converged, now);
        for ticket in other {
            q.finish(ticket, Outcome::Converged, now);
        }
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn retries_are_bounded_and_policy_does_not_spin() {
        let mut q = Queue::default();
        let mut now = Instant::now();
        let uid = Uuid::now_v7();
        q.signal(uid, true);
        for attempt in 0..12 {
            let job = q.take(now).unwrap();
            q.finish(job, Outcome::Transient, now);
            let due = q.next_retry().unwrap();
            let base = (250u64 << attempt.min(7)).min(30_000);
            assert!(
                (base..=(base + base / 4).min(30_000)).contains(&((due - now).as_millis() as u64))
            );
            q.signal(uid, false);
            assert!(q.take(due - Duration::from_millis(1)).is_none());
            now = due;
        }
        let job = q.take(now).unwrap();
        q.finish(job, Outcome::WaitForChange, now);
        assert!(q.next_retry().is_none());
        assert!(q.take(now + Duration::from_secs(3600)).is_none());
        q.signal(uid, true);
        let job = q.take(now).unwrap();
        q.finish(job, Outcome::Transient, now);
        q.signal(uid, true);
        assert!(q.next_retry().is_none());
        assert!(q.take(now).is_some());
    }
}
