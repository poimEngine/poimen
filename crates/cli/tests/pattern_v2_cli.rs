//! End-to-end CLI tests for Flow v2 pattern management (`poimen pattern new|duplicate|validate|delete|list|show|plan`)
//! and single `project > user > built-in` resolution (#552).

use serde_json::Value;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::Command;
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

fn run_poimen(home: &Path, cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(BIN)
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("PATH", "/usr/bin:/bin")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run poimen");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn pattern_new_duplicate_validate_delete_and_unified_precedence() {
    let root = std::env::temp_dir().join(format!("poimen-pat-v2-cli-{}", Uuid::now_v7()));
    let home = root.join("home");
    let proj = root.join("proj");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home.join(".config/poimen"))
        .unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&proj)
        .unwrap();

    // 1. Explicit scope is mandatory for `new`, `duplicate`, and `delete`.
    let (code, _, _) = run_poimen(&home, &proj, &["pattern", "new", "team-a"]);
    assert_eq!(
        code, 2,
        "new without --project/--user must be a usage error"
    );

    // 2. Create a v2 orchestrator-worker pattern in --user scope and validate it.
    let (code, out, err) = run_poimen(
        &home,
        &proj,
        &[
            "pattern",
            "new",
            "team-a",
            "--kind",
            "orchestrator-worker",
            "--user",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let created: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(created["ok"], true);
    assert_eq!(created["scope"], "user");
    assert_eq!(created["version"], 2);
    assert_eq!(created["kind"], "orchestrator-worker");

    let (code, out, err) = run_poimen(&home, &proj, &["pattern", "validate", "@team-a"]);
    assert_eq!(code, 0, "stderr: {err}");
    let val: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(val["valid"], true);
    assert_eq!(val["error_count"], 0);
    assert_eq!(val["tier"], "user");

    // 3. Duplicate `@team-a` into `--project` with a new name and verify `list` + `show` + `plan`.
    let (code, out, err) = run_poimen(
        &home,
        &proj,
        &["pattern", "duplicate", "@team-a", "team-proj", "--project"],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let dup: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(dup["scope"], "project");
    assert_eq!(dup["source_tier"], "user");

    // Shadow built-in `@tests-first` in user then in project; verify `show`, `list`, and `plan` agree!
    let (code, _, err) = run_poimen(
        &home,
        &proj,
        &[
            "pattern",
            "duplicate",
            "@tests-first",
            "tests-first",
            "--user",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let (code, out, err) = run_poimen(&home, &proj, &["pattern", "show", "@tests-first"]);
    assert_eq!(code, 0, "stderr: {err}");
    let shown_u: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(shown_u["pattern"]["tier"], "user");

    let (code, _, err) = run_poimen(
        &home,
        &proj,
        &[
            "pattern",
            "new",
            "tests-first",
            "--kind",
            "dag",
            "--description",
            "project custom dag",
            "--project",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");

    let (code, out, err) = run_poimen(&home, &proj, &["pattern", "show", "@tests-first"]);
    assert_eq!(code, 0, "stderr: {err}");
    let shown_p: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(shown_p["pattern"]["tier"], "project");
    assert_eq!(
        shown_p["pattern"]["layers"],
        serde_json::json!(["project", "user", "built-in"])
    );

    let (code, out, err) = run_poimen(&home, &proj, &["pattern", "list"]);
    assert_eq!(code, 0, "stderr: {err}");
    let listed: Value = serde_json::from_str(&out).unwrap();
    let tf = listed["flows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "tests-first")
        .unwrap();
    assert_eq!(tf["tier"], "project");

    // `pattern plan @tests-first` uses the exact same project override (2 nodes: plan, work).
    let (code, out, err) = run_poimen(
        &home,
        &proj,
        &[
            "pattern",
            "plan",
            "@tests-first",
            "--revision",
            "rev1",
            "--",
            "ship it",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let planned: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(planned["preview"], true);
    assert_eq!(
        planned["compiled"]["frozen"]["flow"]["description"],
        "project custom dag"
    );

    // 4. Validate a broken Flow v2 file and verify ALL diagnostics come back with severity + path.
    let broken_file = proj.join("broken.toml");
    fs::write(
        &broken_file,
        r#"
version = 2
kind = "orchestrator-worker"
coordinator = "lead"

[[topics]]
name = "jobs"
partitions = 0

[[nodes]]
id = "lead"
role = "unknown-role"
start = false
publishes = ["missing-topic"]

[[nodes]]
id = "worker"
role = "coder"
replicas = 99
consumes = ["jobs"]
"#,
    )
    .unwrap();
    let (code, out, _) = run_poimen(
        &home,
        &proj,
        &["pattern", "validate", broken_file.to_str().unwrap()],
    );
    assert_eq!(code, 1);
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["valid"], false);
    let diags = report["diagnostics"].as_array().unwrap();
    assert!(diags.len() >= 4, "expected multiple diagnostics: {diags:?}");
    let paths: Vec<&str> = diags.iter().filter_map(|d| d["path"].as_str()).collect();
    assert!(paths.contains(&"topics[0].partitions"), "{paths:?}");
    assert!(paths.contains(&"nodes[0].role"), "{paths:?}");
    assert!(paths.contains(&"nodes[0].publishes[0]"), "{paths:?}");
    assert!(paths.contains(&"nodes[1].replicas"), "{paths:?}");

    // 5. Delete from project falls back to user; built-ins cannot be deleted.
    let (code, out, err) = run_poimen(
        &home,
        &proj,
        &["pattern", "delete", "tests-first", "--project"],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let del: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(del["deleted"], "tests-first");
    assert_eq!(del["scope"], "project");

    let (code, out, err) = run_poimen(&home, &proj, &["pattern", "show", "@tests-first"]);
    assert_eq!(code, 0, "stderr: {err}");
    let after: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(after["pattern"]["tier"], "user");

    let (code, _, _) = run_poimen(
        &home,
        &proj,
        &["pattern", "delete", "blackboard", "--project"],
    );
    assert_eq!(code, 1);

    let _ = fs::remove_dir_all(&root);
}
