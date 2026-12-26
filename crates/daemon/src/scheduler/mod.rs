//! UTC schedule controller: clock-driven wakeups, restart recovery (5-minute missed window),
//! unique `(schedule_uid, generation, scheduled_at_ms)` occurrence reservation before `Run`
//! creation, and no-overlap enforcement (A10, A24 · P24 / #169).

pub mod cron;

use crate::store::Store;
use crate::store::schedules::{OccurrenceStatus, ReserveOutcome, ScheduleError, ScheduleRecord};
use cron::CronExpr;
use std::sync::{Condvar, Mutex};
use std::time::Duration;
use uuid::Uuid;

/// Maximum lateness allowed when recovering the latest missed occurrence on restart or delayed
/// tick (A24 / #169: 5 minutes).
pub const MAX_MISSED_WINDOW_MS: i64 = 5 * 60 * 1000;

/// Maximum historical missed occurrences recorded per schedule in one catch-up sweep so even
/// multi-month outages remain strictly O(1) bounded.
const MAX_MISSED_AUDIT_PER_TICK: usize = 64;

/// Effect callback invoked ONLY AFTER the unique occurrence key `(schedule_uid, generation,
/// scheduled_at_ms)` has been durably persisted in SQLite.
pub trait OccurrenceLauncher {
    fn launch(
        &mut self,
        schedule: &ScheduleRecord,
        scheduled_at_ms: i64,
        run_uid: Uuid,
    ) -> Result<(), String>;
}

/// Summary of one launched occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedOccurrence {
    pub schedule_uid: Uuid,
    pub generation: u64,
    pub scheduled_at_ms: i64,
    pub run_uid: Uuid,
}

/// Auditable result of a scheduler tick or restart recovery pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SchedulerReport {
    pub launched: Vec<LaunchedOccurrence>,
    pub skipped_missed: Vec<(Uuid, i64)>,
    pub skipped_overlap: Vec<(Uuid, i64)>,
    pub skipped_disabled: Vec<(Uuid, i64)>,
    pub deduplicated: Vec<(Uuid, i64, Option<Uuid>)>,
    pub failed: Vec<(Uuid, i64, String)>,
}

/// Event-driven wakeup signal for the scheduler loop (clock + authorized schedule changes).
/// Avoids busy polling and never calls AI models while waiting (A24).
#[derive(Debug, Default)]
pub struct SchedulerWakeup {
    changed: Mutex<bool>,
    cv: Condvar,
}

impl SchedulerWakeup {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wake the scheduler immediately after an authorized schedule create/update/enable/disable.
    pub fn notify_authorized_change(&self) {
        let mut guard = self.changed.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.cv.notify_all();
    }

    /// Sleep until either an authorized change arrives or `timeout` elapses (typically
    /// `earliest_wakeup_ms - now_ms`). Returns `true` if woken by an authorized change.
    pub fn wait_until(&self, timeout: Duration) -> bool {
        let guard = self.changed.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            let mut g = guard;
            *g = false;
            return true;
        }
        let (mut guard, _) = self
            .cv
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        let woken = *guard;
        *guard = false;
        woken
    }
}

/// Stateless UTC scheduler controller operating over durable [`Store`] state (A10).
pub struct Scheduler;

impl Scheduler {
    /// Recover due schedules after daemon restart (A24):
    /// - Marks all missed occurrences older than 5 minutes (`MAX_MISSED_WINDOW_MS`) and all
    ///   earlier superseded missed occurrences as `skipped_missed`.
    /// - Recovers ONLY the latest missed occurrence if its age is `<= 5 minutes`, the schedule is
    ///   still enabled, and no prior run is active (no overlap).
    /// - Advances every enabled schedule's `next_fire_ms` strictly past `now_ms`.
    pub fn recover_on_start<L: OccurrenceLauncher>(
        store: &Store,
        now_ms: i64,
        launcher: &mut L,
    ) -> Result<SchedulerReport, ScheduleError> {
        Self::tick(store, now_ms, launcher)
    }

    /// Clock wakeup pass: evaluate all enabled schedules with `next_fire_ms <= now_ms`.
    pub fn tick<L: OccurrenceLauncher>(
        store: &Store,
        now_ms: i64,
        launcher: &mut L,
    ) -> Result<SchedulerReport, ScheduleError> {
        let mut report = SchedulerReport::default();
        for sched in store.list_schedules(None)? {
            if !sched.enabled {
                continue;
            }
            let Some(next_fire) = sched.next_fire_ms else {
                continue;
            };
            if next_fire > now_ms {
                continue;
            }
            Self::process_due_schedule(store, &sched, next_fire, now_ms, launcher, &mut report)?;
        }
        Ok(report)
    }

    /// Re-evaluate one schedule immediately after an authorized change (create/update/enable).
    /// Returns the new earliest global wakeup instant across all enabled schedules.
    pub fn on_authorized_change<L: OccurrenceLauncher>(
        store: &Store,
        schedule_uid: Uuid,
        now_ms: i64,
        launcher: &mut L,
    ) -> Result<(SchedulerReport, Option<i64>), ScheduleError> {
        let mut report = SchedulerReport::default();
        if let Some(sched) = store.get_schedule(schedule_uid)?
            && sched.enabled
            && let Some(next_fire) = sched.next_fire_ms
            && next_fire <= now_ms
        {
            Self::process_due_schedule(store, &sched, next_fire, now_ms, launcher, &mut report)?;
        }
        let next_wake = store.earliest_schedule_wakeup_ms()?;
        Ok((report, next_wake))
    }

    /// Earliest UTC timestamp (epoch ms) at which the daemon must next wake the scheduler.
    pub fn next_wakeup_ms(store: &Store) -> Result<Option<i64>, ScheduleError> {
        store.earliest_schedule_wakeup_ms()
    }

    fn process_due_schedule<L: OccurrenceLauncher>(
        store: &Store,
        sched: &ScheduleRecord,
        next_fire_ms: i64,
        now_ms: i64,
        launcher: &mut L,
        report: &mut SchedulerReport,
    ) -> Result<(), ScheduleError> {
        let expr = CronExpr::parse(&sched.cron_expr)?;

        // Collect bounded due instants from `next_fire_ms` up to `now_ms`.
        let mut due = expr.occurrences_in_range(next_fire_ms, now_ms, MAX_MISSED_AUDIT_PER_TICK);
        // If a multi-hour/multi-day outage exceeded the audit cap, also inspect the recent 5-minute
        // recovery window so we never miss the latest recoverable instant.
        let window_start = now_ms
            .saturating_sub(MAX_MISSED_WINDOW_MS)
            .max(next_fire_ms);
        if due.len() >= MAX_MISSED_AUDIT_PER_TICK {
            let recent = expr.occurrences_in_range(window_start, now_ms, MAX_MISSED_AUDIT_PER_TICK);
            for ts in recent {
                if !due.contains(&ts) {
                    due.push(ts);
                }
            }
            due.sort_unstable();
        }

        if let Some((&latest_ts, earlier)) = due.split_last() {
            // Every missed occurrence before `latest_ts` is marked skipped_missed (A24).
            for &old_ts in earlier {
                store.record_skipped_occurrence(
                    sched.uid,
                    sched.generation,
                    old_ts,
                    OccurrenceStatus::SkippedMissed,
                    "superseded missed occurrence",
                    now_ms,
                )?;
                report.skipped_missed.push((sched.uid, old_ts));
            }

            // Check the 5-minute recovery window on the single latest due instant.
            let lateness_ms = now_ms.saturating_sub(latest_ts);
            if lateness_ms > MAX_MISSED_WINDOW_MS {
                store.record_skipped_occurrence(
                    sched.uid,
                    sched.generation,
                    latest_ts,
                    OccurrenceStatus::SkippedMissed,
                    "missed by more than 5 minutes",
                    now_ms,
                )?;
                report.skipped_missed.push((sched.uid, latest_ts));
            } else {
                // Persist unique (schedule_uid, generation, latest_ts) BEFORE creating Run.
                let proposed_run_uid = Uuid::now_v7();
                match store.reserve_occurrence(
                    sched.uid,
                    sched.generation,
                    latest_ts,
                    proposed_run_uid,
                    now_ms,
                )? {
                    ReserveOutcome::Reserved { run_uid } => {
                        match launcher.launch(sched, latest_ts, run_uid) {
                            Ok(()) => {
                                store.mark_occurrence_running(
                                    sched.uid,
                                    sched.generation,
                                    latest_ts,
                                    now_ms,
                                )?;
                                report.launched.push(LaunchedOccurrence {
                                    schedule_uid: sched.uid,
                                    generation: sched.generation,
                                    scheduled_at_ms: latest_ts,
                                    run_uid,
                                });
                            }
                            Err(msg) => {
                                store.finish_occurrence(
                                    sched.uid,
                                    sched.generation,
                                    latest_ts,
                                    OccurrenceStatus::Failed,
                                    Some(&msg),
                                    now_ms,
                                )?;
                                report.failed.push((sched.uid, latest_ts, msg));
                            }
                        }
                    }
                    ReserveOutcome::AlreadyRecorded { existing } => {
                        report
                            .deduplicated
                            .push((sched.uid, latest_ts, existing.run_uid));
                    }
                    ReserveOutcome::Overlap { .. } => {
                        report.skipped_overlap.push((sched.uid, latest_ts));
                    }
                    ReserveOutcome::Disabled => {
                        report.skipped_disabled.push((sched.uid, latest_ts));
                    }
                }
            }
        }

        // Advance next_fire_ms strictly into the future so the same instant is never re-queued.
        let next_future = expr.next_after(now_ms);
        store.advance_schedule_next_fire(sched.uid, next_future, now_ms)?;
        Ok(())
    }
}
