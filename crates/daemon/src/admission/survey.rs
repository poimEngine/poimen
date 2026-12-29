//! What `poimen resources` shows: the figures admission works with, without taking part in it. It
//! holds no admission lock, leaves the admission cache alone and reserves nothing. Admission stops
//! at the first thing it cannot measure; here each session says what is wrong with it.
use super::measurements::{Entry, Failure, Reading, in_chunks};
use super::{Candidate, host};
use poimen_domain::session::State;
use poimen_protocol::{MachineMemory, SessionMemory, StateInfo};
use std::collections::BTreeSet;
use std::time::Instant;

pub(crate) fn survey(
    targets: &[Candidate],
    plugins: &BTreeSet<u32>,
    deadline: Instant,
) -> (MachineMemory, Vec<SessionMemory>) {
    let mut found: Vec<(&Candidate, Result<Entry, Failure>, Option<Reading>)> = targets
        .iter()
        .map(|target| (target, Entry::new(target).map_err(|e| e.reason), None))
        .collect();
    // Without workers nothing gets read, and every session says so.
    let _ = in_chunks(&mut found, |chunk| {
        for (_, entry, reading) in chunk {
            let observed = match entry {
                Ok(e) => e.observe(true, deadline),
                Err(_) => continue,
            };
            match observed {
                Ok(seen) => *reading = Some(seen),
                Err(why) => *entry = Err(why.reason),
            }
        }
    });
    // The memory of the machine is read after the sessions, like admission does.
    let machine = host::read();
    let sessions: Vec<_> = found
        .into_iter()
        .map(|(target, entry, reading)| {
            // The process may have been replaced while another one replied.
            let result = entry
                .and_then(|e| e.verify().map_err(|e| e.reason))
                .and_then(|()| reading.ok_or("sampler unavailable"));
            session(target, result)
        })
        .collect();
    let mut overhead = host::rss(std::process::id());
    for holder in targets.iter().filter_map(|t| t.holder.as_ref()) {
        overhead = overhead.zip(host::rss(holder.pid)).map(|(a, b)| a + b);
    }
    // A plugin that just ended costs nothing.
    let plugins: u64 = plugins.iter().filter_map(|&pid| host::rss(pid)).sum();
    let overhead = overhead.map(|bytes| bytes + plugins);
    (total(machine, overhead, &sessions), sessions)
}

/// A launch without a holder yet: nothing to measure, and its whole reservation is pending.
fn only_reserved(target: &Candidate) -> bool {
    target.state == State::Starting && target.child.is_none() && target.holder.is_none()
}

fn session(target: &Candidate, result: Result<Reading, Failure>) -> SessionMemory {
    let reserved = target.reservation.estimated_bytes;
    let mut row = SessionMemory {
        id: target.id,
        state: StateInfo::from(&target.state),
        role: format!("{:?}", target.reservation.role).to_lowercase(),
        used_bytes: None,
        source: None,
        reserved_bytes: reserved,
        pending_bytes: None,
        age_ms: None,
        problem: None,
    };
    match result {
        _ if only_reserved(target) => row.pending_bytes = Some(reserved),
        Ok((at, seen, _)) => {
            row.used_bytes = seen.effective_memory_bytes();
            row.source = Some(match seen.cgroup_memory_bytes {
                Some(_) => "cgroup_v2".into(),
                None => "rss".into(),
            });
            row.pending_bytes = row.used_bytes.map(|used| reserved.saturating_sub(used));
            row.age_ms = Some(at.elapsed().as_millis() as u64);
        }
        Err(why) => row.problem = Some(why.into()),
    }
    row
}

/// What is left is only told when everything that comes out of it is known.
fn total(
    machine: Result<host::Reading, Failure>,
    overhead: Option<u64>,
    sessions: &[SessionMemory],
) -> MachineMemory {
    let (read, invalid) = match machine {
        Ok(read) => (read, None),
        Err(why) => (
            host::Reading {
                incomplete: true,
                ..Default::default()
            },
            Some(why),
        ),
    };
    let known = read.snapshot();
    // The larger of use and reservation is the use plus what is pending.
    let sum = |of: fn(&SessionMemory) -> Option<u64>| {
        sessions
            .iter()
            .try_fold(0u64, |sum, s| Some(sum.saturating_add(of(s)?)))
    };
    let pending = sum(|s| s.pending_bytes);
    let committed = sum(|s| Some(s.used_bytes.unwrap_or(0) + s.pending_bytes?));
    let problem = invalid
        .or(known.is_none().then_some("memory unknown"))
        .or(overhead.is_none().then_some("holder memory unknown"))
        .or(pending.is_none().then_some("session memory unknown"));
    MachineMemory {
        limited_by: match (read.limited, read.incomplete) {
            (true, _) => Some("cgroup_v2".into()),
            (false, false) => Some("machine".into()),
            (false, true) => None,
        },
        total_bytes: read.total,
        available_bytes: known.map(|m| m.available_bytes),
        budget_bytes: read.budget,
        overhead_bytes: overhead,
        budget_left_bytes: known
            .zip(overhead)
            .zip(committed)
            .map(|((m, o), c)| m.budget_bytes.saturating_sub(o).saturating_sub(c)),
        available_left_bytes: known
            .zip(pending)
            .map(|(m, p)| m.available_bytes.saturating_sub(p)),
        problem: problem.map(Into::into),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::estimate;
    use poimen_domain::session::SessionId;
    use poimen_sdk::{ResourceRole, SessionResourceSnapshot};

    const MIB: u64 = 1 << 20;

    fn target(state: State) -> Candidate {
        Candidate {
            id: SessionId::new(1),
            reservation: estimate(ResourceRole::Active),
            dir: "/nonexistent/poimen-test".into(),
            holder: None,
            child: None,
            attempt: None,
            state,
        }
    }

    fn using(mib: u64) -> SessionMemory {
        let t = target(State::Running);
        let seen = SessionResourceSnapshot {
            session: t.id,
            role: t.reservation.role,
            has_unsaved_work: true,
            rss_bytes: Some(mib * MIB),
            reservation_bytes: t.reservation.estimated_bytes,
            cgroup_memory_bytes: None,
            scrollback_bytes: None,
            descendant_count: 0,
            idle_secs: 0,
        };
        session(&t, Ok((Instant::now(), seen, false)))
    }

    fn machine() -> Result<host::Reading, Failure> {
        Ok(host::Reading {
            total: Some(2000 * MIB),
            available: Some(1000 * MIB),
            budget: Some(1400 * MIB),
            ..Default::default()
        })
    }

    #[test]
    fn a_reservation_is_counted_once_as_it_turns_into_use() {
        // Reserved 128: under it, the rest is pending; over it, the use counts.
        for (used, left, free) in [(28, 1172, 900), (128, 1172, 1000), (200, 1100, 1000)] {
            let m = total(machine(), Some(100 * MIB), &[using(used)]);
            assert_eq!(m.budget_left_bytes, Some(left * MIB), "using {used}");
            assert_eq!(m.available_left_bytes, Some(free * MIB), "using {used}");
            assert_eq!(m.problem, None);
        }
        let starting = session(&target(State::Starting), Err("missing holder"));
        assert_eq!((starting.used_bytes, &starting.problem), (None, &None));
        let m = total(machine(), Some(100 * MIB), &[starting]);
        assert_eq!(m.budget_left_bytes, Some(1172 * MIB));
    }

    #[test]
    fn nothing_is_left_to_offer_when_something_is_unknown() {
        let lost = session(&target(State::Running), Err("holder unavailable"));
        assert_eq!((lost.used_bytes, lost.pending_bytes), (None, None));
        let m = total(machine(), Some(0), &[using(28), lost]);
        assert_eq!((m.budget_left_bytes, m.available_left_bytes), (None, None));
        assert_eq!(m.problem.as_deref(), Some("session memory unknown"));

        // A known ceiling stays, but free memory next to an unreadable limit is no figure.
        let mut partial = machine().unwrap();
        partial.incomplete = true;
        let m = total(Ok(partial), Some(0), &[]);
        assert_eq!((m.total_bytes, m.available_bytes), (Some(2000 * MIB), None));
        assert_eq!((m.budget_left_bytes, m.available_left_bytes), (None, None));
        assert_eq!(m.limited_by, None);

        let m = total(Err("invalid memory budget"), Some(0), &[]);
        assert_eq!((m.budget_bytes, m.budget_left_bytes), (None, None));
        assert_eq!(m.problem.as_deref(), Some("invalid memory budget"));
        assert_eq!(total(machine(), None, &[]).budget_left_bytes, None);
    }

    #[test]
    fn a_replaced_process_is_not_measured_as_the_session() {
        let pid = std::process::id();
        let mut t = target(State::Running);
        t.child = Some(pid);
        t.holder = Some(crate::store::attempts::Process {
            pid,
            birth: "earlier holder".into(),
        });
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let (machine, rows) = survey(&[t], &BTreeSet::new(), deadline);
        assert_eq!(rows[0].problem.as_deref(), Some("holder identity changed"));
        assert_eq!(
            (rows[0].used_bytes, machine.budget_left_bytes),
            (None, None)
        );
    }
}
