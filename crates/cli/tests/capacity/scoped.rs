//! One authenticated slot shared by explicit context delegation and the durable queue.
//! Run with the offline ACP fixture, Git, Python 3 and two local loopback daemons.
//! `cargo build --locked -p poimen-netd --bin poimen-net`
//! `cargo test --locked -p poimen-cli --test capacity -- scoped::`
use super::*;
use serde_json::json;
use std::io::Write;

fn run_input(host: &Host, args: &[&str], input: &[u8]) -> Output {
    let mut child = host
        .cmd()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn chat(origin: &Host) -> (String, String) {
    let work = origin.dir.join("work");
    fs::create_dir(&work).unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", &origin.dir)
                .current_dir(&work)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=test@example.invalid"
                ])
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    };
    git(&["init", "-q"]);
    fs::write(work.join("input"), "base").unwrap();
    git(&["add", "input"]);
    git(&["commit", "-qm", "base"]);
    fs::write(work.join("input"), "pinned").unwrap();
    fs::write(work.join("other"), "excluded").unwrap();

    origin.ok(&["workspace", "new"]);
    let made: Value = serde_json::from_str(&origin.ok(&[
        "thread",
        "create",
        "w1",
        "--cwd",
        work.to_str().unwrap(),
    ]))
    .unwrap();
    let id = made["thread"]["thread"].as_str().unwrap().to_owned();
    let turn = Uuid::now_v7().to_string();
    origin.ok(&[
        "thread",
        "send",
        &id,
        "--vendor",
        "complete",
        "--request-id",
        &turn,
        "--",
        "selected",
    ]);
    until(|| {
        let state: Value = serde_json::from_str(&origin.ok(&["thread", "show", &id])).unwrap();
        state["thread"]["phase"] == "idle"
    });
    (id, turn)
}

#[test]
fn scoped_placement_and_retry_share_one_slot_without_duplicate_starts() {
    let mut b = Host::new();
    b.configure(true, &[]);
    let worker = b.ok(&["mesh", "id"]);
    // Count actual processes and check which objective the holder delivers to each one.
    fs::write(b.dir.join("bin/claude"), r#"#!/usr/bin/env python3
import json, os, time
from pathlib import Path
home = Path.home()
objective = json.loads((Path(os.environ['POIMEN_SKILLS_DIR']) / 'TASK.json').read_text())['objective']
with (home / 'starts').open('a') as log:
    print(os.getpid(), file=log)
if objective == 'test':
    gate = 'done'
else:
    root = Path(objective.split(' in ')[1].split('. Input')[0])
    assert (root / 'objective').read_text() == 'check'
    assert (root / 'files/input').read_text() == 'pinned'
    assert (root / 'messages/3').read_text() == 'selected'
    assert not (root / 'files/other').exists()
    (home / 'verified').touch()
    gate = 'release-context'
for _ in range(1200):
    if (home / gate).exists() or (home / 'done').exists():
        break
    time.sleep(.1)
print('fixture-private-result')
"#).unwrap();
    b.start("1024");
    b.ok(&["mesh", "create", "combined"]);
    let mut a = Host::new();
    a.configure(true, &[&worker]);
    let acp = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/fake-agent/acp"
    );
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(a.dir.join("config/poimen/config.toml"))
            .unwrap(),
        "\n[vendors.complete]\ncommand = {acp:?}\nargs = [\"complete\"]\nacp_mode = \"ask\""
    )
    .unwrap();
    a.start("1024");
    let origin = a.ok(&["mesh", "id"]);
    let invite = b.ok(&["mesh", "invite", &origin]);
    assert!(
        run_input(&a, &["mesh", "join", "-"], invite.as_bytes())
            .status
            .success()
    );
    b.ok(&["mesh", "quota", &origin, "512", "1"]);
    let (chat, turn) = chat(&a);
    let mut decision = Value::Null;
    until(|| {
        let preview: Value = serde_json::from_str(&a.ok(&[
            "mesh",
            "capacity",
            "preview",
            "w1",
            "--policy",
            "workers",
            "--provider",
            "claude",
            "--role",
            "tester",
            "--name",
            "protected",
            "--memory-mib",
            "256",
            "--task",
            "check",
            "--json",
        ]))
        .unwrap();
        decision = preview["decision"].clone();
        decision["selected"].is_string()
    });
    assert_eq!(decision["selected"], worker);

    // Capacity selects the machine. The operator still has to authorize this exact attempt.
    let selection = json!({"turn": turn, "machine":decision["selected"], "provider":"claude",
        "role":"tester", "objective":"check", "ttl_ms":120000, "messages":[3], "files":["input"]});
    let preview = run_input(
        &a,
        &["thread", "context", "preview", &chat],
        selection.to_string().as_bytes(),
    );
    assert!(preview.status.success());
    let preview: Value = serde_json::from_slice(&preview.stdout).unwrap();
    let plan = &preview["context"];
    let attempt = plan["scope"]["attempt"].as_str().unwrap();
    let status = |host: &Host| -> Value {
        serde_json::from_str(&host.ok(&["thread", "context", "status", &chat, attempt])).unwrap()
    };
    let approve =
        |confirmation: &str| a.run(&["thread", "context", "approve", &chat, attempt, confirmation]);
    // Only report the structured code. Never print the confirmation or protected payload.
    let error_code = |output: &Output| {
        serde_json::from_slice::<Value>(&output.stderr).unwrap_or_default()["error"]["code"].clone()
    };
    let rejected = approve(&"0".repeat(64));
    assert!(!rejected.status.success());
    assert_eq!(error_code(&rejected), "conflict");
    assert_eq!(status(&a)["context"]["transferred_bytes"], 0);
    assert!(!b.dir.join("run/context").join(attempt).exists());
    assert_eq!(b.starts(), 0);
    fs::write(a.dir.join("work/input"), "advanced").unwrap();
    let confirmation = plan["confirm"].as_str().unwrap();
    let approved = approve(confirmation);
    assert!(
        approved.status.success(),
        "context approval failed ({}), code {}",
        approved.status,
        error_code(&approved)
    );
    until(|| b.dir.join("verified").exists());
    assert_eq!(status(&a)["context"]["transferred_bytes"], 19);
    assert!(
        !a.run(&["thread", "context", "fetch", &chat, attempt, "files/other"])
            .status
            .success()
    );

    assert_eq!(status(&a)["context"]["transferred_bytes"], 19);
    let replay = approve(confirmation);
    assert!(!replay.status.success());
    assert_eq!(error_code(&replay), "conflict");

    // A separate plain job can wait and retry. Never reassign the pinned context.
    let id = Uuid::now_v7().to_string();
    thread::scope(|s| {
        s.spawn(|| a.submit(&id));
        s.spawn(|| a.submit(&id));
    });
    until(|| {
        let row = a.show(&id);
        row["state"] == "waiting"
            && row["decision"]["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["machine"] == worker && c["exclusion"] == "slots_full")
    });
    assert_eq!(a.count("capacity_tasks", "1"), 1);
    assert_eq!(b.count("remote_reservations", "phase='consumed'"), 1);
    assert_eq!(b.starts(), 1);

    fs::write(b.dir.join("release-context"), "").unwrap();
    until(|| status(&a)["context"]["result"].is_string());
    a.wait(&id, "running");
    until(|| b.starts() == 2);
    let launched = a.show(&id);
    assert_eq!(launched["decision"]["selected"], worker);
    assert_ne!(launched["launch"]["attempt_uid"], attempt);
    assert!(launched["launch"]["assignment_uid"].is_string());
    a.crash();
    a.start("1024");
    assert_eq!(a.submit(&id)["launch"], launched["launch"]);
    b.release();
    a.wait(&id, "finished");
    assert_eq!(a.submit(&id)["state"], "finished");
    assert_eq!(a.count("capacity_tasks", "1"), 1);
    assert_eq!(b.starts(), 2);
    assert_eq!(b.count("remote_attempts", "phase='finished'"), 2);
    assert_eq!(b.count("remote_reservations", "phase!='released'"), 0);
    let history = a.ok(&["thread", "read", &chat]);
    assert_eq!(history.matches("Remote result").count(), 1);
    assert!(!history.contains("fixture-private-result"));
}
