use std::process::Command;

#[test]
fn state_migration_with_wal_and_runtime_loss() {
    let status = Command::new("python3")
        .args(["-B", "tests/durable_state.py", env!("CARGO_BIN_EXE_poimen")])
        .status()
        .expect("run the isolated SQLite migration tests");
    assert!(status.success());
}
