#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn holder_pressure_and_subscription_lifecycle() {
    let status = Command::new("python3")
        .args([
            "-B",
            "tests/holder_pressure.py",
            env!("CARGO_BIN_EXE_poimen"),
        ])
        .status()
        .expect("run the isolated PTY pressure tests");
    assert!(status.success());
}
