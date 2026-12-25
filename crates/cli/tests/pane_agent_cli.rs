use serde_json::Value;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

fn unique_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "pcli-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ))
}

/// Run `poimen`, again while a loaded machine leaves the daemon no time to measure memory: that
/// refusal did nothing and says to come back later.
fn poimen(runtime: &Path, args: &[&str]) -> Output {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = Command::new(BIN)
            .arg("--runtime-dir")
            .arg(runtime)
            .args(args)
            .output()
            .expect("run poimen");
        let refused = String::from_utf8_lossy(&out.stderr).contains("resource_capacity");
        if !refused || Instant::now() >= deadline {
            return out;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn start_daemon(runtime: &Path) -> Child {
    let child = Command::new(BIN)
        .arg("--runtime-dir")
        .arg(runtime)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn poimen daemon");

    let sock = runtime.join("daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(5);
    while UnixStream::connect(&sock).is_err() {
        assert!(
            Instant::now() < deadline,
            "daemon did not listen on {}",
            sock.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
    child
}

fn parse_stdout_json(out: &Output) -> Value {
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&text).unwrap_or_else(|e| {
        panic!(
            "invalid stdout JSON ({e}): stdout={text:?} stderr={:?}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn parse_stderr_json(out: &Output) -> Value {
    let text = String::from_utf8_lossy(&out.stderr);
    serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("invalid stderr JSON ({e}): stderr={text:?}"))
}

#[test]
fn workspace_tab_and_pane_json_cli_end_to_end() {
    let root = unique_dir();
    let runtime = root.join("run");
    fs::create_dir_all(&root).unwrap();
    let mut daemon = start_daemon(&runtime);

    // 1. Start initial pane s1 (w1:p1).
    let s1 = poimen(&runtime, &["start", "--", "/bin/sh"]);
    assert!(s1.status.success());

    // 2. Split sibling pane with --no-focus -> gets w1:p2 in the same workspace & tab.
    let split = poimen(
        &runtime,
        &[
            "pane",
            "split",
            "--pane",
            "w1:p1",
            "--no-focus",
            "--",
            "/bin/sh",
        ],
    );
    assert_eq!(
        split.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&split.stderr)
    );
    let split_json = parse_stdout_json(&split);
    assert_eq!(split_json["ok"], true);
    assert_eq!(split_json["pane"], "w1:p2");
    assert_eq!(split_json["workspace"], "w1");
    assert_eq!(split_json["tab"], "w1:t1");
    assert_eq!(split_json["focus_moved"], false);

    // 3. workspace / tab / pane list return valid JSON.
    let ws = parse_stdout_json(&poimen(&runtime, &["workspace", "list"]));
    assert_eq!(ws["workspaces"][0]["id"], "w1");
    assert_eq!(ws["workspaces"][0]["pane_count"], 2);

    let tabs = parse_stdout_json(&poimen(&runtime, &["tab", "list", "--workspace", "w1"]));
    assert_eq!(tabs["tabs"][0]["id"], "w1:t1");

    let panes = parse_stdout_json(&poimen(&runtime, &["pane", "list"]));
    assert_eq!(panes["panes"].as_array().unwrap().len(), 2);

    // 4. Run a command in w1:p2, wait for regex match, and read visible/recent output as JSON.
    let run_out = poimen(
        &runtime,
        &["pane", "run", "w1:p2", "printf 'JSON_%s_42\\n' MATCH"],
    );
    assert_eq!(run_out.status.code(), Some(0));

    let wait_out = poimen(
        &runtime,
        &[
            "pane",
            "wait-output",
            "w1:p2",
            "--regex",
            "JSON_MATCH_[0-9]+",
            "--timeout-ms",
            "5000",
        ],
    );
    assert_eq!(
        wait_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&wait_out.stderr)
    );
    let wait_json = parse_stdout_json(&wait_out);
    assert_eq!(wait_json["matched"], true);
    assert_eq!(wait_json["match"], "JSON_MATCH_42");

    let read_vis = parse_stdout_json(&poimen(
        &runtime,
        &["pane", "read", "w1:p2", "--mode", "visible"],
    ));
    assert!(
        read_vis["text"].as_str().unwrap().contains("JSON_MATCH_42"),
        "visible read: {read_vis}"
    );

    // 5. Bad key name is rejected with exit code 2 BEFORE anything is sent.
    let bad_keys = poimen(
        &runtime,
        &[
            "pane",
            "send-keys",
            "w1:p2",
            "literal:SHOULD_NOT_SEND",
            "BogusKey",
        ],
    );
    assert_eq!(bad_keys.status.code(), Some(2));
    let bad_err = parse_stderr_json(&bad_keys);
    assert_eq!(bad_err["error"]["code"], "usage_error");
    let after_bad = parse_stdout_json(&poimen(
        &runtime,
        &["pane", "read", "w1:p2", "--mode", "recent"],
    ));
    assert!(
        !after_bad["text"]
            .as_str()
            .unwrap()
            .contains("SHOULD_NOT_SEND"),
        "bad key must reject before sending anything"
    );

    // 6. Unknown pane returns exit code 1 with JSON error on stderr.
    let missing = poimen(&runtime, &["pane", "read", "w99:p99"]);
    assert_eq!(missing.status.code(), Some(1));
    let missing_err = parse_stderr_json(&missing);
    assert_eq!(missing_err["error"]["code"], "unknown_pane");

    let mut sdk = poimen_sdk::PoimenClient::connect(&runtime.join("daemon.sock")).unwrap();
    assert!(sdk.supports(poimen_protocol::RESOLVE_PANE));
    let pane = "w1:p2".parse().unwrap();
    assert_eq!(sdk.resolve_pane(pane).unwrap().id.to_string(), "s2");
    let resolved = parse_stdout_json(&poimen(&runtime, &["pane", "resolve", "w1:p2"]));
    assert_eq!(resolved["session"], "s2");
    assert_eq!(resolved["topology"]["pane"], "w1:p2");
    assert!(poimen(&runtime, &["stop", "s1"]).status.success());
    assert_eq!(
        parse_stderr_json(&poimen(&runtime, &["pane", "resolve", "w1:p1"]))["error"]["code"],
        "unknown_pane"
    );
    assert_eq!(sdk.resolve_pane(pane).unwrap().id.to_string(), "s2");
    let _ = poimen(&runtime, &["stop", "s2"]);
    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn agent_cli_unique_names_prompt_blocked_stalled_and_durable_bus() {
    let root = unique_dir();
    let runtime = root.join("run");
    fs::create_dir_all(&root).unwrap();
    let mut daemon = start_daemon(&runtime);

    // 1. Start named agent `worker` and verify duplicate name in same workspace is rejected.
    let start1 = poimen(
        &runtime,
        &[
            "agent",
            "start",
            "--name",
            "worker",
            "--provider",
            "fake",
            "--",
            "/bin/sh",
        ],
    );
    assert_eq!(
        start1.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&start1.stderr)
    );
    let s1_json = parse_stdout_json(&start1);
    assert_eq!(s1_json["agent"]["name"], "worker");
    assert_eq!(s1_json["agent"]["pane"], "w1:p1");

    let dup = poimen(
        &runtime,
        &[
            "agent",
            "start",
            "--name",
            "worker",
            "--workspace",
            "w1",
            "--",
            "/bin/sh",
        ],
    );
    assert_eq!(dup.status.code(), Some(1));
    assert_eq!(
        parse_stderr_json(&dup)["error"]["code"],
        "duplicate_agent_name"
    );

    // 2. Prompt `worker` atomically and wait for marker output.
    // Note: bracketed paste escape sequences are passed to `/bin/sh`, so wrap a clean line using `read`
    // or test with a small line-reading responder script!
    let responder = poimen(
        &runtime,
        &[
            "agent",
            "start",
            "--name",
            "echo-agent",
            "--workspace",
            "w1",
            "--",
            "sh",
            "-c",
            "while IFS= read -r line; do printf 'TURN_DONE:%s\\n' \"$line\"; done",
        ],
    );
    assert_eq!(
        responder.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&responder.stderr)
    );
    let prompt_ok = poimen(
        &runtime,
        &[
            "agent",
            "prompt",
            "echo-agent",
            "build_all",
            "--wait",
            "--until",
            "TURN_DONE:",
            "--timeout-ms",
            "5000",
        ],
    );
    assert_eq!(
        prompt_ok.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&prompt_ok.stderr)
    );
    let prompt_json = parse_stdout_json(&prompt_ok);
    assert_eq!(prompt_json["ok"], true);
    assert_eq!(prompt_json["agent"], "echo-agent");

    // 3. Blocked agent waiting for approval rejects prompts with `agent_blocked`.
    let blocked = poimen(
        &runtime,
        &[
            "agent",
            "start",
            "--name",
            "blocker",
            "--workspace",
            "w1",
            "--",
            "sh",
            "-c",
            "printf 'Do you want to proceed? [y/N]\\n'; sleep 60",
        ],
    );
    assert_eq!(
        blocked.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    let wait_blk = poimen(
        &runtime,
        &[
            "agent",
            "wait",
            "blocker",
            "--until",
            "Do you want to proceed",
            "--timeout-ms",
            "5000",
        ],
    );
    assert_eq!(wait_blk.status.code(), Some(0));
    let blk_prompt = poimen(&runtime, &["agent", "prompt", "blocker", "hello"]);
    assert_eq!(blk_prompt.status.code(), Some(1));
    assert_eq!(
        parse_stderr_json(&blk_prompt)["error"]["code"],
        "agent_blocked"
    );

    // 4. Stalled agent (no echo, no output) fails with `agent_prompt_stalled`.
    let stalled = poimen(
        &runtime,
        &[
            "agent",
            "start",
            "--name",
            "stalled",
            "--workspace",
            "w1",
            "--",
            "sh",
            "-c",
            "stty -echo; printf 'READY_SILENT\\n'; sleep 60",
        ],
    );
    assert_eq!(
        stalled.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&stalled.stderr)
    );
    assert_eq!(
        poimen(
            &runtime,
            &[
                "agent",
                "wait",
                "stalled",
                "--until",
                "READY_SILENT",
                "--timeout-ms",
                "5000"
            ]
        )
        .status
        .code(),
        Some(0)
    );
    let stalled_prompt = poimen(
        &runtime,
        &["agent", "prompt", "stalled", "ping", "--stall-ms", "200"],
    );
    assert_eq!(stalled_prompt.status.code(), Some(1));
    assert_eq!(
        parse_stderr_json(&stalled_prompt)["error"]["code"],
        "agent_prompt_stalled"
    );

    // 5. Durable inter-agent bus commands via CLI (send, inbox, ack, register-wait, resolve-wait, waits).
    let sent = parse_stdout_json(&poimen(
        &runtime,
        &[
            "agent",
            "send",
            "--from",
            "w1:p1",
            "--to",
            "w1:p2",
            "--kind",
            "brief",
            "run integration tests",
        ],
    ));
    assert_eq!(sent["message"]["id"], "m1");

    let inbox = parse_stdout_json(&poimen(
        &runtime,
        &["agent", "inbox", "--pane", "w1:p2", "--unread"],
    ));
    assert_eq!(inbox["messages"].as_array().unwrap().len(), 1);
    assert_eq!(inbox["messages"][0]["payload"], "run integration tests");

    assert_eq!(
        poimen(&runtime, &["agent", "ack", "m1", "--pane", "w1:p2"])
            .status
            .code(),
        Some(0)
    );
    let inbox_after = parse_stdout_json(&poimen(
        &runtime,
        &["agent", "inbox", "--pane", "w1:p2", "--unread"],
    ));
    assert!(inbox_after["messages"].as_array().unwrap().is_empty());

    let reg_wait = parse_stdout_json(&poimen(
        &runtime,
        &[
            "agent",
            "register-wait",
            "--waiter",
            "w1:p1",
            "--await",
            "w1:p2",
            "--reason",
            "awaiting test results",
        ],
    ));
    assert_eq!(reg_wait["wait"]["id"], "wait1");
    assert_eq!(reg_wait["wait"]["status"], "pending");

    let res_wait = parse_stdout_json(&poimen(
        &runtime,
        &["agent", "resolve-wait", "wait1", "--summary", "tests green"],
    ));
    assert_eq!(res_wait["wait"]["status"], "resolved");

    let waits = parse_stdout_json(&poimen(
        &runtime,
        &["agent", "waits", "--workspace", "w1", "--waiter", "w1:p1"],
    ));
    assert_eq!(waits["waits"].as_array().unwrap().len(), 1);

    for sid in ["s1", "s2", "s3", "s4"] {
        let _ = poimen(&runtime, &["stop", sid]);
    }
    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = fs::remove_dir_all(&root);
}
