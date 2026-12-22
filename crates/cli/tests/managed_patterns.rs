#[cfg(target_os = "linux")]
#[test]
fn managed_pattern_recovery_and_durable_results() {
    let status = std::process::Command::new("python3")
        .args([
            "-B",
            "../../tests/integration/managed_patterns.py",
            env!("CARGO_BIN_EXE_poimen"),
        ])
        .status()
        .expect("run managed patterns in isolated daemons");
    assert!(status.success());
}
