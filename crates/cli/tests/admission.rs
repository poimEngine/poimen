#[cfg(target_os = "linux")]
#[test]
fn memory_admission_under_contention() {
    let status = std::process::Command::new("python3")
        .args([
            "-B",
            "../../tests/integration/admission.py",
            env!("CARGO_BIN_EXE_poimen"),
        ])
        .status()
        .expect("run admission checks in isolated daemons");
    assert!(status.success());
}
