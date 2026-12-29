use super::*;
use crate::store::assignments::{RemoteAttempt, RemoteAttemptPhase, RemoteReservation};
use poimen_config::PressurePolicy;
use poimen_domain::placement::memory_pressure;
use poimen_protocol::delegation::LaunchId;
use std::fs;

fn job() -> Job {
    new_job(
        WorkspaceId::new(1),
        Uuid::now_v7(),
        TaskSpec {
            name: "test".into(),
            policy: "workers".into(),
            requirements: Requirements {
                role: "tester".into(),
                provider: "claude".into(),
                cpu_millis: None,
                disk_bytes: None,
                gpu: false,
            },
            memory_mib: 2048,
            duration_secs: 30,
            priority: 0,
            prompt: "check".into(),
        },
    )
    .unwrap()
}

fn candidate(id: &str, free: u64) -> Candidate {
    Candidate {
        machine: id.into(),
        margin_bytes: None,
        exclusion: None,
        report: Some(CapacityReport {
            version: VERSION,
            usable_bytes: Some(free << 30),
            slots: 1,
            active_sessions: 0,
            age_ms: Some(30_000),
            provider: Some(true),
            cpu: None,
            disk: None,
            gpu: None,
        }),
    }
}

fn dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("capacity-{}", Uuid::now_v7()));
    fs::create_dir(&dir).unwrap();
    dir
}

#[test]
fn pressure_diverts_at_eighty_and_recovers_at_seventy() {
    assert_eq!(memory_pressure(100, 21, 80, 70, false), Some(false));
    assert_eq!(memory_pressure(100, 20, 80, 70, false), Some(true));
    assert_eq!(memory_pressure(100, 21, 80, 70, true), Some(true));
    assert_eq!(memory_pressure(100, 30, 80, 70, true), Some(false));
    assert_eq!(memory_pressure(0, 0, 80, 70, false), None);
    let mut j = job();
    let d = &mut j.task.decision;
    d.pressure = Some(true);
    d.candidates = vec![candidate("local", 4), candidate("B", 1), candidate("C", 3)];
    placement::rank(d, &j.spec);
    assert_eq!(d.selected.as_deref(), Some("C"));
    assert_eq!(d.candidates[1].margin_bytes, Some(-(1 << 30)));
    assert_eq!(
        d.candidates[1].exclusion.as_deref(),
        Some("insufficient_margin")
    );
    d.candidates[2].report.as_mut().unwrap().age_ms = Some(30001);
    placement::rank(d, &j.spec);
    assert_eq!(d.candidates[2].exclusion.as_deref(), Some("stale_sample"));
    assert!(d.selected.is_none());
    d.pressure = Some(false);
    d.candidates = vec![candidate("local", 1), candidate("C", 3), candidate("B", 3)];
    placement::rank(d, &j.spec);
    assert_eq!(d.selected.as_deref(), Some("B"));
    j.spec.requirements.gpu = true;
    placement::rank(d, &j.spec);
    assert!(d.selected.is_none());
}

#[test]
fn workspace_restart_priority_aging_and_stale_writer_cannot_undo_cancel() {
    let path = dir();
    let db = Store::open(&path).unwrap();
    let mut old = job();
    old.task.created_ms = 1;
    let mut high = job();
    high.task.created_ms = 2;
    high.task.priority = 9;
    db.submit_capacity(&old).unwrap();
    db.submit_capacity(&high).unwrap();
    assert_eq!(db.submit_capacity(&old).unwrap().task, old.task);
    assert_eq!(db.due_capacity(2).unwrap()[0], high.task.request_id);
    let p = PressurePolicy {
        high_percent: 80,
        recovery_percent: 70,
    };
    assert_eq!(db.pressure("workers", 100, 20, p).unwrap(), Some(true));
    drop(db);
    let db = Store::open(&path).unwrap();
    assert_eq!(db.pressure("workers", 100, 21, p).unwrap(), Some(true));
    let id = old.task.request_id;
    assert_eq!(
        db.due_capacity(600_000).unwrap(),
        vec![id, high.task.request_id]
    );
    assert!(db.capacity_job(id, Some("w2")).unwrap().is_none());
    let mut winner = db.capacity_job(id, Some("w1")).unwrap().unwrap();
    winner.task.state = TaskState::Cancelled;
    db.save_capacity(&mut winner, 0).unwrap();
    old.task.state = TaskState::Reserved;
    assert_eq!(
        db.save_capacity(&mut old, 0).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(
        db.due_capacity(600_000).unwrap(),
        vec![high.task.request_id]
    );
    fs::remove_dir(path).unwrap();
}

#[test]
fn quota_reports_are_caller_scoped_and_debit_held_bytes_until_expiry() {
    let path = dir();
    let db = Store::open(&path).unwrap();
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    let sample = report::Sample {
        targets: vec![],
        free: Some(6 << 30),
        total: Some(10 << 30),
        available: Some(8 << 30),
        started: Instant::now(),
    };
    assert!(sample.report(&db, &a, None).is_err());
    db.set_peer_quota(&a, 1024, 1).unwrap();
    db.set_peer_quota(&b, 8192, 2).unwrap();
    let check = |peer: &str, bytes, slots| {
        let r = sample.report(&db, peer, None).unwrap();
        assert_eq!((r.usable_bytes, r.slots), (Some(bytes), slots));
    };
    check(&a, 1 << 30, 1);
    check(&b, 6 << 30, 2);
    let attempt = RemoteAttempt {
        attempt_uid: Uuid::now_v7(),
        assignment_uid: Uuid::now_v7(),
        origin: a.clone(),
        fence: 1,
        commit_request_id: Uuid::now_v7(),
        holder_uid: None,
        phase: RemoteAttemptPhase::Claiming,
    };
    let mut res = RemoteReservation {
        attempt_uid: attempt.attempt_uid,
        assignment_uid: attempt.assignment_uid,
        origin: a.clone(),
        bytes: 1 << 30,
        cpu_millis: 0,
        expires_at_ms: now() + 10000,
        phase: "held".into(),
    };
    db.prepare_remote_attempt(&attempt, &res).unwrap();
    check(&a, 0, 0);
    check(&b, 5 << 30, 2);
    res.expires_at_ms = now() - 1;
    db.hold_remote_reservation(&res).unwrap();
    check(&a, 1 << 30, 1);
    check(&b, 6 << 30, 2);
    db.expire_preparations(now()).unwrap();
    assert_eq!(
        db.remote_reservation(attempt.attempt_uid)
            .unwrap()
            .unwrap()
            .phase,
        "released"
    );
    assert_eq!(
        db.remote_attempt_for_assignment(&a, attempt.assignment_uid)
            .unwrap()
            .unwrap()
            .phase,
        RemoteAttemptPhase::FailedBeforeStart
    );
    db.revoke_peer(&a, None).unwrap();
    assert!(sample.report(&db, &a, None).is_err());
    fs::remove_dir(path).unwrap();
}

#[test]
fn concurrent_preparations_for_one_slot_have_one_winner() {
    let path = dir();
    let db = Mutex::new(Store::open(&path).unwrap());
    let peer = "a".repeat(64);
    lock(&db).set_peer_quota(&peer, 512, 1).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let admitted = thread::scope(|scope| {
        let run = || {
            let launch = LaunchId {
                assignment_uid: Uuid::now_v7(),
                attempt_uid: Uuid::now_v7(),
                request_id: Uuid::now_v7(),
                fence: 1,
            };
            let (mut origin, mut dest) = UnixStream::pair().unwrap();
            write_frame(
                &mut origin,
                &poimen_protocol::delegation::StartPermit { committed: launch },
            )
            .unwrap();
            barrier.wait();
            delegation::prepare_start(&db, &mut dest, &peer, launch, 256 << 20).is_none() as u32
        };
        let a = scope.spawn(run);
        let b = scope.spawn(run);
        a.join().unwrap() + b.join().unwrap()
    });
    assert_eq!(admitted, 1);
    assert_eq!(lock(&db).held_capacity(now()).unwrap(), 256 << 20);
    fs::remove_dir(path).unwrap();
}

#[test]
fn no_manual_hint_version_or_policy_can_authorize_a_launch() {
    let mut j = job();
    let text = r#"schema_version=1
[autonomy.workers]
enabled=true
allowed_hosts=["local","bb"]
allowed_providers=["claude"]
max_transfer_bytes=128
"#;
    let config = |toml: &str| {
        poimen_config::resolve(Some((toml, "user")), None)
            .unwrap()
            .config
    };
    assert_eq!(
        placement::policy_block(&config(text), &j, "bb", 0),
        Some("manual_mode")
    );
    let auto = format!("{text}\n[autonomy.workers.pressure]\nhigh_percent=80\nrecovery_percent=70");
    let mut cfg = config(&auto);
    assert_eq!(placement::policy_block(&cfg, &j, "bb", 0), None);
    assert_eq!(
        placement::policy_block(&cfg, &j, "cc", 0),
        Some("host_not_allowed")
    );
    cfg.autonomy.get_mut("workers").unwrap().max_cost_cents = Some(1);
    assert_eq!(
        placement::policy_block(&cfg, &j, "bb", 0),
        Some("cost_unknown")
    );
    cfg.autonomy.get_mut("workers").unwrap().enabled = false;
    assert_eq!(
        placement::policy_block(&cfg, &j, "bb", 0),
        Some("policy_disabled")
    );
    let d = &mut j.task.decision;
    d.candidates = vec![
        candidate("old", 6),
        candidate("unknown", 6),
        candidate("full", 6),
    ];
    d.candidates[0].report.as_mut().unwrap().version = 0;
    d.candidates[1].report.as_mut().unwrap().usable_bytes = None;
    d.candidates[2].report.as_mut().unwrap().slots = 0;
    placement::rank(d, &j.spec);
    assert!(d.selected.is_none());
    assert_eq!(
        d.candidates[0].exclusion.as_deref(),
        Some("unsupported_version")
    );
    assert_eq!(d.candidates[1].exclusion.as_deref(), Some("unknown_memory"));
    assert_eq!(d.candidates[2].exclusion.as_deref(), Some("slots_full"));
    let mut forged = serde_json::to_value(&j.spec).unwrap();
    forged["quota"] = serde_json::json!(10000);
    assert!(serde_json::from_value::<TaskSpec>(forged).is_err());
}

#[test]
fn pane_ownership_is_checked_before_reading_any_queue_entry() {
    let request_id = Uuid::now_v7();
    let me: PaneId = "w1:p1".parse().unwrap();
    let allowed = |ws, action| {
        allowed_for_pane(
            me,
            &RequestBody::CapacityTask {
                workspace: WorkspaceId::new(ws),
                action: Box::new(action),
            },
            |_| None,
            |_| None,
        )
    };
    assert!(allowed(1, TaskAction::Show { request_id }));
    assert!(!allowed(2, TaskAction::Show { request_id }));
    assert!(!allowed(1, TaskAction::Cancel { request_id }));
    assert!(!allowed(
        1,
        TaskAction::Submit {
            request_id,
            spec: job().spec
        }
    ));
}

#[test]
fn full_queue_keeps_existing_identity_and_coalesces_release_signals() {
    let path = dir();
    let db = Store::open(&path).unwrap();
    let first = job();
    db.submit_capacity(&first).unwrap();
    let mut full = first.clone();
    db.save_capacity(&mut full, now() + 15000).unwrap();
    for _ in 1..256 {
        db.submit_capacity(&job()).unwrap();
    }
    assert_eq!(
        db.submit_capacity(&job()).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(db.submit_capacity(&first).unwrap().revision, 1);
    assert_eq!(db.due_capacity(now()).unwrap().len(), 255);
    db.capacity_released().unwrap();
    db.capacity_released().unwrap();
    assert_eq!(db.due_capacity(now()).unwrap().len(), 256);
    fs::remove_dir(path).unwrap();
}
