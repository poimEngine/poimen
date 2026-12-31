//! Exercise local native discovery, review, launch and portable export through the CLI.
#[test]
fn reviewed_canvas_bindings() {
    let status = std::process::Command::new("python3")
        .args([
            "-B",
            "tests/canvas_bindings.py",
            env!("CARGO_BIN_EXE_poimen"),
        ])
        .status()
        .expect("run the offline binding fixture");
    assert!(status.success());
}
