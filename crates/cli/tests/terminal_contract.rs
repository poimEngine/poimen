//! Cross-component terminal POC integrity and concurrency contract tests (#36).

#[test]
fn terminal_poc_integrity_and_concurrency_contract() {
    let status = std::process::Command::new("python3")
        .args([
            "-B",
            "../../tests/integration/terminal_contract/run.py",
            env!("CARGO_BIN_EXE_poimen"),
        ])
        .status()
        .expect("run terminal contract integration suite");
    assert!(status.success(), "terminal_contract suite failed");
}
