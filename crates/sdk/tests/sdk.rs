use poimen_sdk::{
    AdmissionDecision, AdmissionRequest, CleanupCapability, CleanupReport, CommunityGovernor,
    HostMemorySnapshot, ResourceGovernor, ResourceRole, SessionId, SessionResourceSnapshot,
};
use std::path::PathBuf;
use std::process::Command;

#[test]
fn community_governor_enforces_max_concurrent_and_never_evicts() {
    let gov = CommunityGovernor { max_concurrent: 2 };
    assert_eq!(gov.name(), "community");

    let host = HostMemorySnapshot {
        total_bytes: 8 * 1024 * 1024 * 1024,
        available_bytes: 4 * 1024 * 1024 * 1024,
        budget_bytes: 512 * 1024 * 1024,
    };
    let snap = |n| SessionResourceSnapshot {
        session: SessionId::new(n),
        role: ResourceRole::Worker,
        has_unsaved_work: false,
        rss_bytes: 64 * 1024 * 1024,
        cgroup_memory_bytes: None,
        scrollback_bytes: 1024 * 1024,
        descendant_count: 1,
        idle_secs: 0,
    };
    let req = AdmissionRequest {
        role: ResourceRole::Worker,
        estimated_bytes: 64 * 1024 * 1024,
    };

    assert_eq!(gov.admit(&req, &host, &[snap(1)]), AdmissionDecision::Allow);
    assert!(matches!(
        gov.admit(&req, &host, &[snap(1), snap(2)]),
        AdmissionDecision::Queue { .. }
    ));
    assert!(gov.plan_reclaim(&host, &[snap(1), snap(2)]).is_empty());

    gov.record_cleanup(&CleanupReport {
        session: SessionId::new(1),
        capability: CleanupCapability::ProcessGroupLimited {
            reason: "no delegated cgroup v2".into(),
        },
        reaped_pids: vec![100],
        surviving_pids: Vec::new(),
        reclaimed_bytes: 0,
        note: None,
    });
}

#[test]
fn external_rust_consumer_builds_and_passes_against_public_sdk_only() {
    let fixture_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/external-sdk");
    let target_dir =
        std::env::temp_dir().join(format!("poimen-ext-sdk-target-{}", std::process::id()));
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let output = Command::new(cargo)
        .arg("test")
        .arg("--offline")
        .arg("--manifest-path")
        .arg(fixture_dir.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", &target_dir)
        .output()
        .expect("run cargo test on external SDK consumer");
    let _ = std::fs::remove_dir_all(&target_dir);
    assert!(
        output.status.success(),
        "external SDK consumer failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
