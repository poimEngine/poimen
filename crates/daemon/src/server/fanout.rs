//! The fan-out controller (#628): it provisions each attempt, follows its
//! thread and runs the checks, once a second. Everything it needs is in the
//! store, so a restart picks up where it stopped. See
//! `docs/architecture/fanout.md`.
use super::control::Client;
use super::conversation::wall_ms;
use super::{Shared, checks, lock};
use crate::store::fanouts::{AttemptChange, AttemptRow, FanoutRow};
use poimen_protocol::v2::fanout::{AttemptState, ChecksState, FanoutState, short_id};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Held while attempts are driven, and by cancel, so nothing is sent to an
/// attempt after its fan-out was cancelled.
// ponytail: one lock for every fan-out; per fan-out if passes ever get slow.
pub(super) static DRIVE: Mutex<()> = Mutex::new(());

/// Fan-outs a pick is committing and publishing, or a discard is reading or
/// removing. Lock order: `DRIVE`, then this, then the store; a claim never
/// holds this while it waits for `DRIVE`.
static PICKING: Mutex<BTreeSet<Uuid>> = Mutex::new(BTreeSet::new());

/// One pick or discard of the fan-out at a time, for as long as this value lives.
pub(in crate::server) struct Picking(Uuid);

impl Picking {
    /// `None` when the same fan-out is already claimed.
    pub(in crate::server) fn claim(fanout: Uuid) -> Option<Self> {
        let claimed = lock(&PICKING).insert(fanout);
        // Lazily: a guard built and dropped here would free another's claim.
        claimed.then(|| Self(fanout))
    }
}

impl Drop for Picking {
    fn drop(&mut self) {
        lock(&PICKING).remove(&self.0);
    }
}

/// The publication a confirmed pick started, by fan-out: the attempt and the
/// request. Kept until the pick is recorded; it outlives the request, which a
/// slow push can outlast. Lock order: after `PICKING`.
// ponytail: in memory, like the publication jobs; a restart forgets both.
static PUBLISHING: Mutex<BTreeMap<Uuid, (u8, Uuid)>> = Mutex::new(BTreeMap::new());

/// A pick of `attempt` started publishing `request`.
pub(in crate::server) fn publishing(fanout: Uuid, attempt: u8, request: Uuid) {
    lock(&PUBLISHING).insert(fanout, (attempt, request));
}

/// The pick was recorded: its publication no longer holds the fan-out.
pub(in crate::server) fn published(fanout: Uuid) {
    lock(&PUBLISHING).remove(&fanout);
}

/// The attempt whose publication still runs, or created a pull request the
/// fan-out does not record yet. Only a repeat of that pick may go on.
pub(in crate::server) fn publishing_attempt(shared: &Shared, fanout: Uuid) -> Option<u8> {
    let mut all = lock(&PUBLISHING);
    let (attempt, request) = *all.get(&fanout)?;
    let live = shared
        .git
        .publications
        .state(request)
        .is_some_and(|(done, p)| {
            !done || p.phase == poimen_protocol::v2::pulls::PullPublicationPhase::Published
        });
    if !live {
        all.remove(&fanout);
    }
    live.then_some(attempt)
}

/// The ids of one attempt's thread and of its first message, the same after
/// a restart. A message cannot reuse its thread's id, and both must be UUIDv7:
/// the fan-out's time, then a hash of the fan-out, the index and the part.
fn attempt_request_id(fanout: Uuid, index: u8) -> (Uuid, Uuid) {
    let ms = fanout.get_timestamp().map_or(0, |t| {
        let (secs, nanos) = t.to_unix();
        secs * 1000 + u64::from(nanos) / 1_000_000
    });
    let id = |part: &[u8]| {
        let digest = Sha256::digest([fanout.as_bytes().as_slice(), &[index], part].concat());
        let mut random = [0u8; 10];
        random.copy_from_slice(&digest[..10]);
        uuid::Builder::from_unix_timestamp_millis(ms, &random).into_uuid()
    };
    (id(b"thread"), id(b"message"))
}

pub(crate) fn start(shared: Weak<Shared>) -> io::Result<()> {
    // A check that was running when the daemon stopped runs again, or, in a
    // fan-out that ended meanwhile, shows as not run.
    if let Some(shared) = shared.upgrade() {
        let store = lock(&shared.store);
        for row in store.fanouts(None)? {
            for a in row
                .attempts
                .iter()
                .filter(|a| a.checks == ChecksState::Running)
            {
                store.update_attempt(row.fanout, a.index, no_checks())?;
            }
        }
    }
    thread::Builder::new()
        .name("poimen-fanout".into())
        .spawn(move || {
            let mut checking: Option<JoinHandle<()>> = None;
            loop {
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                {
                    let _drive = lock(&DRIVE);
                    // ponytail: reads every fan-out each second to see a done one
                    // continued in `:chat`; a store query for done ones if many pile up.
                    let all = lock(&shared.store).fanouts(None).unwrap_or_default();
                    for row in all.iter().filter(|r| r.state == FanoutState::Done) {
                        reopen(&shared, row);
                    }
                    let active = lock(&shared.store).active_fanouts().unwrap_or_default();
                    for row in active.iter().filter(|r| r.state == FanoutState::Running) {
                        drive(&shared, row);
                    }
                }
                // One check at a time across all fan-outs.
                if checking.as_ref().is_none_or(|c| c.is_finished())
                    && let Some((fanout, index, cwd, command)) = next_check(&shared)
                {
                    let s = shared.clone();
                    checking = thread::Builder::new()
                        .name("poimen-fanout-checks".into())
                        .spawn(move || run_checks(&s, fanout, index, &cwd, command))
                        .ok();
                }
                drop(shared);
                thread::sleep(Duration::from_secs(1));
            }
        })
        .map(|_| ())
}

/// A done fan-out goes back to running when one of its ended attempts works
/// again, because someone continued it in `:chat`. It then ends normally.
/// The store moves only a fan-out that is still done, so one picked,
/// cancelled or discarded meanwhile stays as it is.
fn reopen(shared: &Shared, row: &FanoutRow) {
    let again: Vec<_> = row
        .attempts
        .iter()
        .filter(|a| {
            let ended = matches!(
                a.state,
                AttemptState::Finished | AttemptState::Stopped | AttemptState::Failed
            );
            ended
                && a.reason != "worktree_missing"
                && a.thread.is_some_and(|t| continued(shared, a, t))
        })
        .collect();
    // A pick under way keeps it done: it is publishing what it compared, even
    // after its request ended. A discard keeps it done too: it is removing
    // what it listed.
    let picking = lock(&PICKING);
    if again.is_empty()
        || picking.contains(&row.fanout)
        || publishing_attempt(shared, row.fanout).is_some()
        || lock(&shared.store).reopen_fanout(row.fanout).ok() != Some(true)
    {
        return;
    }
    drop(picking);
    for a in again {
        let _ = lock(&shared.store).reopen_attempt(row.fanout, a.index);
    }
    shared.control.signal();
}

fn no_checks() -> AttemptChange {
    AttemptChange::Checks {
        state: ChecksState::None,
        exit: None,
        duration_ms: None,
    }
}

fn set(shared: &Shared, fanout: Uuid, index: u8, state: AttemptState, reason: &str) {
    let change = AttemptChange::State {
        state,
        reason: reason.into(),
        at_ms: wall_ms(),
    };
    let _ = lock(&shared.store).update_attempt(fanout, index, change);
    shared.control.signal();
}

/// One pass over a running fan-out.
fn drive(shared: &Arc<Shared>, row: &FanoutRow) {
    let operator = Client::new(shared);
    for attempt in &row.attempts {
        match attempt.state {
            AttemptState::Starting => provision(shared, &operator, row, attempt),
            AttemptState::Running | AttemptState::Finished | AttemptState::Stopped => {
                follow(shared, &operator, row, attempt)
            }
            // Only a failure of its own thread can come back.
            AttemptState::Failed if attempt.reason != "worktree_missing" => {
                follow(shared, &operator, row, attempt)
            }
            _ => {}
        }
    }
    let Ok(Some(now)) = lock(&shared.store).fanout(row.fanout) else {
        return;
    };
    let busy = now.attempts.iter().any(|a| {
        matches!(a.state, AttemptState::Starting | AttemptState::Running) || pending_checks(&now, a)
    });
    if !busy {
        let _ = lock(&shared.store).set_fanout(row.fanout, FanoutState::Done, None, None);
        shared.control.signal();
    }
}

fn pending_checks(row: &FanoutRow, a: &AttemptRow) -> bool {
    !row.checks.is_empty()
        && a.state == AttemptState::Finished
        && matches!(a.checks, ChecksState::None | ChecksState::Running)
}

/// Worktree, thread, first message: each step is recorded or repeatable, so
/// a restart never makes anything twice.
fn provision(shared: &Shared, operator: &Client, row: &FanoutRow, attempt: &AttemptRow) {
    let (fanout, index) = (row.fanout, attempt.index);
    let (request, message) = attempt_request_id(fanout, index);
    let worktree = match &attempt.worktree {
        Some(path) => PathBuf::from(path),
        None => {
            let name = format!("fanout-{}-{index}", short_id(fanout));
            let made = crate::adapters::create_git_worktree_at(
                Path::new(&row.base_cwd),
                &name,
                &row.base_rev,
            );
            let recorded = made.ok().and_then(|(path, branch)| {
                let worktree = path.to_str()?.to_owned();
                let change = AttemptChange::Provisioned {
                    thread: request,
                    worktree,
                    branch,
                };
                lock(&shared.store)
                    .update_attempt(fanout, index, change)
                    .ok()?;
                Some(path)
            });
            match recorded {
                Some(path) => path,
                None => {
                    return set(
                        shared,
                        fanout,
                        index,
                        AttemptState::Failed,
                        "worktree_failed",
                    );
                }
            }
        }
    };
    if !worktree.is_dir() {
        return set(
            shared,
            fanout,
            index,
            AttemptState::Failed,
            "worktree_missing",
        );
    }
    let title = format!("fanout {}: attempt {index}", short_id(fanout));
    let spec = &attempt.spec;
    let sent = operator
        .attempt_thread(&row.workspace, request, &title, &worktree, spec)
        .and_then(|()| operator.attempt_send(request, message, &spec.vendor, &row.task));
    match sent {
        Ok(()) => set(shared, fanout, index, AttemptState::Running, ""),
        Err(code) => set(shared, fanout, index, AttemptState::Failed, code),
    }
}

/// Map the thread's phase onto the attempt.
fn follow(shared: &Shared, operator: &Client, row: &FanoutRow, attempt: &AttemptRow) {
    let (fanout, index) = (row.fanout, attempt.index);
    let Some(thread) = attempt.thread else { return };
    let missing = attempt
        .worktree
        .as_ref()
        .is_none_or(|w| !Path::new(w).is_dir());
    if missing {
        if attempt.state == AttemptState::Running {
            operator.attempt_interrupt(thread);
            set(
                shared,
                fanout,
                index,
                AttemptState::Failed,
                "worktree_missing",
            );
        }
        return;
    }
    if attempt.state != AttemptState::Running {
        if continued(shared, attempt, thread) {
            let _ = lock(&shared.store).reopen_attempt(fanout, index);
            shared.control.signal();
        }
        return;
    }
    // Read before the phase: a turn that begins in between shows as working.
    let last_turn = lock(&shared.store).last_turn(thread).ok().flatten();
    // A running attempt only ends. A thread gone for good fails it; any other
    // error is read again next pass.
    let (next, reason) = match operator.attempt_thread_info(thread) {
        Ok(info) => match (info.phase.as_str(), info.reason.as_str()) {
            ("idle", "done") => (AttemptState::Finished, info.reason),
            ("idle", "cancelled") => (AttemptState::Stopped, info.reason),
            ("idle", "failed") => (AttemptState::Failed, info.reason),
            _ => return,
        },
        Err("not_found") => (AttemptState::Failed, "not_found".to_owned()),
        Err(_) => return,
    };
    // So `continued` does not take the turn it ended with for a new one.
    let seen = AttemptChange::LastTurn(last_turn);
    let _ = lock(&shared.store).update_attempt(fanout, index, seen);
    set(shared, fanout, index, next, &reason);
}

/// Someone kept an ended attempt going in `:chat`: its thread works now, or
/// has another newest turn than when it ended, however short that turn was.
fn continued(shared: &Shared, attempt: &AttemptRow, thread: Uuid) -> bool {
    let store = lock(&shared.store);
    let working = store.thread(thread).is_ok_and(|r| {
        matches!(
            r.resource.status.phase.as_str(),
            "working" | "cancel_pending"
        )
    });
    working
        || store
            .last_turn(thread)
            .is_ok_and(|t| t != attempt.last_turn)
}

fn next_check(shared: &Shared) -> Option<(Uuid, u8, PathBuf, Vec<String>)> {
    let store = lock(&shared.store);
    let active = store.active_fanouts().ok()?;
    let (row, a) = active
        .iter()
        .filter(|r| r.state == FanoutState::Running)
        .flat_map(|r| r.attempts.iter().map(move |a| (r, a)))
        .find(|(r, a)| pending_checks(r, a) && a.checks == ChecksState::None)?;
    let change = AttemptChange::Checks {
        state: ChecksState::Running,
        exit: None,
        duration_ms: None,
    };
    let cwd = PathBuf::from(a.worktree.clone()?);
    store.update_attempt(row.fanout, a.index, change).ok()?;
    shared.control.signal();
    Some((row.fanout, a.index, cwd, row.checks.clone()))
}

fn run_checks(shared: &Shared, fanout: Uuid, index: u8, cwd: &Path, command: Vec<String>) {
    let started = Instant::now();
    let report = match cwd.is_dir() {
        true => checks::run(
            shared,
            cwd,
            command,
            checks::MAX_TIMEOUT_MS,
            checks::MIN_MAX_OUTPUT_BYTES,
        )
        .ok(),
        false => None,
    };
    let state = match report.as_ref().and_then(|r| r["outcome"].as_str()) {
        Some("passed") => ChecksState::Passed,
        Some("failed") => ChecksState::Failed,
        _ => ChecksState::Error,
    };
    let exit = report
        .as_ref()
        .and_then(|r| r["exit_code"].as_i64())
        .map(|c| c as i32);
    let duration_ms = report
        .as_ref()
        .and_then(|r| r["duration_ms"].as_u64())
        .unwrap_or(started.elapsed().as_millis() as u64);
    let change = AttemptChange::Checks {
        state,
        exit,
        duration_ms: Some(duration_ms),
    };
    // The attempt may have gone back to running meanwhile: keep its reset.
    let store = lock(&shared.store);
    let still = store.fanout(fanout).ok().flatten().is_some_and(|row| {
        row.attempts
            .iter()
            .any(|a| a.index == index && a.checks == ChecksState::Running)
    });
    if still {
        let _ = store.update_attempt(fanout, index, change);
    }
    drop(store);
    shared.control.signal();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fanouts_are_claimed_by_one_pick_at_a_time() {
        let fanout = Uuid::now_v7();
        let first = Picking::claim(fanout).unwrap();
        // A refused claim must not free the one that holds it.
        assert!(Picking::claim(fanout).is_none());
        assert!(Picking::claim(fanout).is_none());
        drop(first);
        assert!(Picking::claim(fanout).is_some());
    }

    #[test]
    fn each_attempt_has_its_own_stable_request_id() {
        let fanout = Uuid::now_v7();
        assert_eq!(attempt_request_id(fanout, 1), attempt_request_id(fanout, 1));
        assert_ne!(attempt_request_id(fanout, 1), attempt_request_id(fanout, 2));
        assert_ne!(
            attempt_request_id(fanout, 1),
            attempt_request_id(Uuid::now_v7(), 1)
        );
        let (thread, message) = attempt_request_id(fanout, 1);
        assert_ne!(thread, message);
        assert_eq!(thread.get_version_num(), 7);
        assert_eq!(message.get_version_num(), 7);
    }
}
