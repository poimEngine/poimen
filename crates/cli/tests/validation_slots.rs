#[cfg(target_os = "linux")]
#[test]
fn shared_validation_slots_across_launchers() {
    let status = std::process::Command::new("python3")
        .args([
            "-B",
            "../../tests/integration/validation_slots.py",
            env!("CARGO_BIN_EXE_poimen"),
        ])
        .status()
        .expect("run isolated foreground launchers");
    assert!(status.success());
}
