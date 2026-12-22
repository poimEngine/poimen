//! Exercise the real CLI and stdio client as processes inside multiple PTYs.
#[test]
fn cli_and_mcp_share_authenticated_coordination() {
    let probe = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/integration/coordination.py"
    );
    let result = std::process::Command::new("python3")
        .args(["-B", probe, env!("CARGO_BIN_EXE_poimen")])
        .status()
        .unwrap();
    assert!(result.success());
}
