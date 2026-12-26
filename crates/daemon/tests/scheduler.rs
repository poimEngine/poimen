//! Acceptance tests for UTC schedule persistence, unique-key deduplication, 5-minute restart
//! catch-up, no-overlap guard, generation bumps, and event-driven wakeups (P24 / #169 · A10/A24).

use poimen_daemon::scheduler::{
    MAX_MISSED_WINDOW_MS, OccurrenceLauncher, Scheduler, SchedulerWakeup,
};
use poimen_daemon::{CreateSchedule, OccurrenceStatus, ReserveOutcome, ScheduleRecord, Store};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

struct TempRuntime(PathBuf);
impl TempRuntime {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "poimen-sched-test-{label}-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        Self(dir)
    }
}
impl Drop for TempRuntime {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// UTC helper (exact proleptic Gregorian days since 1970-01-01).
fn utc_ms(year: i32, month: u8, day: u8, hour: u8, min: u8, sec: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    let secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec);
    secs * 1000
}

#[derive(Default)]
struct RecordingLauncher {
    launches: Vec<(Uuid, u64, i64, Uuid)>,
}

impl OccurrenceLauncher for RecordingLauncher {
    fn launch(
        &mut self,
        schedule: &ScheduleRecord,
        scheduled_at_ms: i64,
        run_uid: Uuid,
    ) -> Result<(), String> {
        self.launches
            .push((schedule.uid, schedule.generation, scheduled_at_ms, run_uid));
        Ok(())
    }
}

#[test]
fn same_instant_produces_one_run_and_disabling_keeps_in_flight_work() {
    let rt = TempRuntime::new("dedup-disable");
    let store = Store::open(&rt.0).unwrap();
    let sched_uid = Uuid::now_v7();
    let t0 = utc_ms(2026, 12, 27, 10, 0, 0);

    let created = store
        .create_schedule(
            CreateSchedule {
                uid: sched_uid,
                workspace: "w1".into(),
                name: "nightly-check".into(),
                cron_expr: "*/5 * * * *".into(),
                enabled: true,
                template_json: r#"{"role":"tester","task":"check"}"#.into(),
            },
            t0,
        )
        .unwrap();
    assert_eq!(created.generation, 1);
    let t_fire = utc_ms(2026, 12, 27, 10, 5, 0);
    assert_eq!(created.next_fire_ms, Some(t_fire));
    assert_eq!(Scheduler::next_wakeup_ms(&store).unwrap(), Some(t_fire));

    // Fire at exact UTC instant 10:05:00Z -> creates 1 Run.
    let mut launcher = RecordingLauncher::default();
    let r1 = Scheduler::tick(&store, t_fire, &mut launcher).unwrap();
    assert_eq!(r1.launched.len(), 1);
    assert_eq!(launcher.launches.len(), 1);
    let run_uid = r1.launched[0].run_uid;

    // Attempting to reserve the exact same (schedule_uid, generation, scheduled_at_ms) again
    // MUST return AlreadyRecorded with the exact same run_uid and never create a second Run.
    let dup = store
        .reserve_occurrence(sched_uid, 1, t_fire, Uuid::now_v7(), t_fire + 1000)
        .unwrap();
    match dup {
        ReserveOutcome::AlreadyRecorded { existing } => {
            assert_eq!(existing.run_uid, Some(run_uid));
            assert_eq!(existing.status, OccurrenceStatus::Running);
        }
        other => panic!("expected AlreadyRecorded for duplicate instant, got {other:?}"),
    }

    // Even if a stale clock tick tries to re-run 10:05:00Z, zero new Runs are launched.
    store
        .advance_schedule_next_fire(sched_uid, Some(t_fire), t_fire)
        .unwrap();
    let r_dup = Scheduler::tick(&store, t_fire, &mut launcher).unwrap();
    assert!(r_dup.launched.is_empty());
    assert_eq!(r_dup.deduplicated.len(), 1);
    assert_eq!(r_dup.deduplicated[0].2, Some(run_uid));
    assert_eq!(launcher.launches.len(), 1);

    // Disable the schedule while run_uid is STILL running:
    // 1. In-flight work stays Running (never cancelled automatically).
    // 2. Future ticks do NOT launch any new runs.
    let disabled = store
        .set_schedule_enabled(sched_uid, false, utc_ms(2026, 12, 27, 10, 6, 0))
        .unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.next_fire_ms, None);
    assert_eq!(Scheduler::next_wakeup_ms(&store).unwrap(), None);

    let active = store.active_occurrence(sched_uid).unwrap().unwrap();
    assert_eq!(active.run_uid, Some(run_uid));
    assert_eq!(active.status, OccurrenceStatus::Running);

    let r_off = Scheduler::tick(&store, utc_ms(2026, 12, 27, 10, 15, 0), &mut launcher).unwrap();
    assert!(r_off.launched.is_empty());
    assert_eq!(launcher.launches.len(), 1);

    // Re-enabling schedules strictly in the future (10:20:00Z), never replaying disabled period.
    let reenabled = store
        .set_schedule_enabled(sched_uid, true, utc_ms(2026, 12, 27, 10, 16, 0))
        .unwrap();
    assert_eq!(
        reenabled.next_fire_ms,
        Some(utc_ms(2026, 12, 27, 10, 20, 0))
    );
}

#[test]
fn restart_skips_occurrences_older_than_five_minutes_and_prevents_overlap() {
    let rt = TempRuntime::new("restart-overlap");
    let sched_5m = Uuid::now_v7();
    let sched_hourly = Uuid::now_v7();

    {
        let store = Store::open(&rt.0).unwrap();
        let t_init = utc_ms(2026, 12, 27, 9, 59, 0);
        store
            .create_schedule(
                CreateSchedule {
                    uid: sched_5m,
                    workspace: "w1".into(),
                    name: "every-5m".into(),
                    cron_expr: "*/5 * * * *".into(),
                    enabled: true,
                    template_json: r#"{"role":"tester"}"#.into(),
                },
                t_init,
            )
            .unwrap();
        store
            .create_schedule(
                CreateSchedule {
                    uid: sched_hourly,
                    workspace: "w1".into(),
                    name: "hourly".into(),
                    cron_expr: "0 * * * *".into(),
                    enabled: true,
                    template_json: r#"{"role":"auditor"}"#.into(),
                },
                t_init,
            )
            .unwrap();
    } // Store dropped -> simulates daemon restart.

    let store = Store::open(&rt.0).unwrap();
    let mut launcher = RecordingLauncher::default();

    // Daemon restarts at 10:18:00Z:
    // - `every-5m` missed 10:00 (18m), 10:05 (13m), 10:10 (8m), 10:15 (3m <= 5m):
    //   only 10:15 may run; 10:00, 10:05, 10:10 must be marked skipped_missed.
    // - `hourly` missed 10:00 (18m > 5m): must be marked skipped_missed and NOT launched!
    let t_restart = utc_ms(2026, 12, 27, 10, 18, 0);
    let rec = Scheduler::recover_on_start(&store, t_restart, &mut launcher).unwrap();
    assert_eq!(rec.launched.len(), 1);
    assert_eq!(rec.launched[0].schedule_uid, sched_5m);
    assert_eq!(
        rec.launched[0].scheduled_at_ms,
        utc_ms(2026, 12, 27, 10, 15, 0)
    );
    assert_eq!(rec.skipped_missed.len(), 4);

    let occ_hourly = store.list_occurrences(sched_hourly).unwrap();
    assert_eq!(occ_hourly.len(), 1);
    assert_eq!(occ_hourly[0].status, OccurrenceStatus::SkippedMissed);
    assert_eq!(
        store
            .get_schedule(sched_hourly)
            .unwrap()
            .unwrap()
            .next_fire_ms,
        Some(utc_ms(2026, 12, 27, 11, 0, 0))
    );

    let occ_5m = store.list_occurrences(sched_5m).unwrap();
    assert_eq!(occ_5m.len(), 4);
    assert_eq!(occ_5m[0].status, OccurrenceStatus::SkippedMissed); // 10:00
    assert_eq!(occ_5m[1].status, OccurrenceStatus::SkippedMissed); // 10:05
    assert_eq!(occ_5m[2].status, OccurrenceStatus::SkippedMissed); // 10:10
    assert_eq!(occ_5m[3].status, OccurrenceStatus::Running); // 10:15

    // Overlap prevention: while 10:15 on `sched_5m` is still running, 10:20 must NOT overlap.
    let overlap_rep =
        Scheduler::tick(&store, utc_ms(2026, 12, 27, 10, 20, 0), &mut launcher).unwrap();
    assert!(
        overlap_rep
            .launched
            .iter()
            .all(|l| l.schedule_uid != sched_5m)
    );
    assert!(
        overlap_rep
            .skipped_overlap
            .contains(&(sched_5m, utc_ms(2026, 12, 27, 10, 20, 0)))
    );

    // Finish the 10:15 occurrence -> next fire at 10:25 launches cleanly!
    store
        .finish_occurrence(
            sched_5m,
            1,
            utc_ms(2026, 12, 27, 10, 15, 0),
            OccurrenceStatus::Succeeded,
            None,
            utc_ms(2026, 12, 27, 10, 22, 0),
        )
        .unwrap();
    let next_rep = Scheduler::tick(&store, utc_ms(2026, 12, 27, 10, 25, 0), &mut launcher).unwrap();
    assert!(next_rep.launched.iter().any(|l| {
        l.schedule_uid == sched_5m && l.scheduled_at_ms == utc_ms(2026, 12, 27, 10, 25, 0)
    }));

    // Exact 5-minute + 1 ms boundary check on a fresh schedule: 5m+1ms must be skipped_missed.
    let sched_edge = Uuid::now_v7();
    let t_edge_due = utc_ms(2026, 12, 27, 12, 0, 0);
    store
        .create_schedule(
            CreateSchedule {
                uid: sched_edge,
                workspace: "w1".into(),
                name: "edge-5m".into(),
                cron_expr: "0 12 * * *".into(),
                enabled: true,
                template_json: r#"{"role":"docs"}"#.into(),
            },
            utc_ms(2026, 12, 27, 11, 59, 0),
        )
        .unwrap();
    let edge_rep =
        Scheduler::recover_on_start(&store, t_edge_due + MAX_MISSED_WINDOW_MS + 1, &mut launcher)
            .unwrap();
    assert!(
        edge_rep
            .launched
            .iter()
            .all(|l| l.schedule_uid != sched_edge),
        "occurrence 5m+1ms old must be skipped_missed"
    );
    assert_eq!(
        store
            .get_occurrence(sched_edge, 1, t_edge_due)
            .unwrap()
            .unwrap()
            .status,
        OccurrenceStatus::SkippedMissed
    );
}

#[test]
fn generation_bump_authorized_wakeup_and_journal_rebuild() {
    let rt = TempRuntime::new("gen-journal");
    let mut store = Store::open(&rt.0).unwrap();
    let uid = Uuid::now_v7();
    let t0 = utc_ms(2026, 12, 27, 10, 0, 0);

    store
        .create_schedule(
            CreateSchedule {
                uid,
                workspace: "w1".into(),
                name: "evolving".into(),
                cron_expr: "*/5 * * * *".into(),
                enabled: true,
                template_json: r#"{"v":1}"#.into(),
            },
            t0,
        )
        .unwrap();

    let mut launcher = RecordingLauncher::default();
    let t1 = utc_ms(2026, 12, 27, 10, 5, 0);
    Scheduler::tick(&store, t1, &mut launcher).unwrap();

    // Authorized update bumps generation to 2 for future occurrences without touching running gen 1.
    let updated = store
        .update_schedule(uid, "*/10 * * * *", r#"{"v":2}"#, t1 + 1000)
        .unwrap();
    assert_eq!(updated.generation, 2);
    assert_eq!(updated.next_fire_ms, Some(utc_ms(2026, 12, 27, 10, 10, 0)));
    assert_eq!(store.active_occurrence(uid).unwrap().unwrap().generation, 1);

    // Finish gen 1 and fire gen 2 via `on_authorized_change`.
    store
        .finish_occurrence(uid, 1, t1, OccurrenceStatus::Succeeded, None, t1 + 5000)
        .unwrap();
    let (rep, next_wake) = Scheduler::on_authorized_change(
        &store,
        uid,
        utc_ms(2026, 12, 27, 10, 10, 0),
        &mut launcher,
    )
    .unwrap();
    assert_eq!(rep.launched.len(), 1);
    assert_eq!(rep.launched[0].generation, 2);
    assert_eq!(next_wake, Some(utc_ms(2026, 12, 27, 10, 20, 0)));

    // Event-driven wakeup wakes promptly on authorized change (no busy polling).
    let wakeup = Arc::new(SchedulerWakeup::new());
    let w2 = wakeup.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        w2.notify_authorized_change();
    });
    let start = Instant::now();
    assert!(wakeup.wait_until(Duration::from_secs(5)));
    assert!(start.elapsed() < Duration::from_secs(2));
    handle.join().unwrap();

    // Durable journal rebuild preserves schedules and occurrences identically.
    let before_sched = store.get_schedule(uid).unwrap().unwrap();
    let before_occ = store.list_occurrences(uid).unwrap();
    store.rebuild_projection().unwrap();
    assert_eq!(store.get_schedule(uid).unwrap().unwrap(), before_sched);
    assert_eq!(store.list_occurrences(uid).unwrap(), before_occ);
}
