use serde_json::Value;
use std::{fs, path::Path, process::Command};

#[test]
fn preview_reads_both_formats_without_a_runtime_and_never_opens_a_terminal() {
    let home = std::env::temp_dir().join(format!("preview-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&home).unwrap();
    let run = |path: &Path| {
        Command::new(env!("CARGO_BIN_EXE_poimen"))
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&home)
            .args(["pattern", "plan"])
            .arg(path)
            .args(["--revision", "abc", "--", "task", "--runtime-dir", "keep"])
            .output()
            .unwrap()
    };
    let mut revisions = Vec::new();
    for file in ["review.json", "review.toml"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/flows")
            .join(file);
        let output = run(&path);
        assert!(output.status.success(), "{output:?}");
        let v: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(v["preview"], true);
        assert_eq!(v["ready"], serde_json::json!(["plan"]));
        assert_eq!(v["compiled"]["plan"]["goal"], "task --runtime-dir keep");
        assert_eq!(v["compiled"]["plan"]["input_revision"], "abc");
        assert_eq!(
            v["compiled"]["plan"]["dependencies"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        revisions.push(
            v["compiled"]["frozen"]["revision"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    assert_eq!(revisions[0], revisions[1]);
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/flows/relationships-v3.toml");
    let output = run(&path);
    assert!(output.status.success(), "{output:?}");
    let v: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(v["ready"], serde_json::json!(["lead"]));
    assert_eq!(v["compiled"]["activation"].as_object().unwrap().len(), 4);
    assert!(v["compiled"]["activation"].get("handover").is_none());
    assert_eq!(v["compiled"]["reports"]["coder"]["owner"], "lead");
    for (subcommand, flags) in [
        (
            "start",
            vec!["--workspace", "w1", "--revision", "abc", "--", "task"],
        ),
        ("run", vec!["--", "task"]),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_poimen"))
            .env_clear()
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &home)
            .current_dir(&home)
            .args(["pattern", subcommand])
            .arg(&path)
            .args(flags)
            .output()
            .unwrap();
        assert!(!result.status.success());
        let message = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        let reason = if subcommand == "run" {
            "enable flow.demand_driven"
        } else {
            "unsupported flow version 3"
        };
        assert!(message.contains(reason), "{message}");
    }
    let bad = home.join("bad.json");
    fs::write(
        &bad,
        r#"{"version":1,"coordinator":"absent","nodes":[],"edges":[]}"#,
    )
    .unwrap();
    assert!(!run(&bad).status.success());
    assert!(!home.join(".local/state/poimen/state.db").exists());
    assert!(!home.join("keep").exists());
    fs::remove_dir_all(home).unwrap();
}
