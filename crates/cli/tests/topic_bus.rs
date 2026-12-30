//! End-to-end tests for the partitioned topic bus CLI, authenticated agent MCP/coord tools,
//! run_uid isolation, max_messages cap, round-robin persistence across daemon restarts,
//! and idle subscriber wake-up in terminal (F3 / #551).

use poimen_daemon::{Config as DaemonConfig, current_uid, serve_until, socket_path};
use serde_json::Value;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

struct LiveDaemon {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LiveDaemon {
    fn start(runtime: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let cfg = DaemonConfig {
            runtime_dir: runtime.clone(),
            holder_program: BIN.into(),
            holder_args: vec!["holder".into()],
            owner_uid: current_uid().unwrap(),
        };
        let sock = socket_path(&runtime);
        let handle = thread::spawn(move || {
            let _ = serve_until(cfg, stop_bg);
        });
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if UnixStream::connect(&sock).is_ok() {
                return Self {
                    stop,
                    handle: Some(handle),
                };
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("daemon did not start at {}", sock.display());
    }

    fn stop_now(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for LiveDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn poimen_json(runtime: &Path, args: &[&str]) -> (i32, Value) {
    let out = Command::new(BIN)
        .arg("--runtime-dir")
        .arg(runtime)
        .args(args)
        .env_remove("POIMEN_ENV")
        .env_remove("POIMEN_WORKSPACE_ID")
        .env_remove("POIMEN_TAB_ID")
        .env_remove("POIMEN_PANE_ID")
        .env_remove("POIMEN_AGENT_NAME")
        .output()
        .expect("run poimen");
    let code = out.status.code().unwrap_or(-1);
    let text = if code == 0 {
        String::from_utf8_lossy(&out.stdout).to_string()
    } else {
        String::from_utf8_lossy(&out.stderr).to_string()
    };
    let val: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("invalid JSON for {args:?} (code {code}): {e}\nraw: {text}"));
    (code, val)
}

#[test]
fn topic_cli_run_isolation_max_messages_and_persistent_round_robin() {
    let root = std::env::temp_dir().join(format!("poimen-topic-cli-{}", Uuid::now_v7()));
    let runtime = root.join("run");
    fs::create_dir_all(&runtime).unwrap();

    let daemon = LiveDaemon::start(runtime.clone());
    let (c, ws) = poimen_json(&runtime, &["workspace", "new"]);
    assert_eq!(c, 0, "{ws}");
    let ws_id = ws["workspace"].as_str().unwrap().to_owned();

    // Create workspace topic (3 partitions) and two run-scoped topics with the same name.
    let (c, created) = poimen_json(
        &runtime,
        &[
            "topic",
            "create",
            "orders",
            "--workspace",
            &ws_id,
            "--partitions",
            "3",
        ],
    );
    assert_eq!(c, 0, "{created}");
    assert_eq!(created["topic"]["partition_count"], 3);

    let run_a = Uuid::now_v7().to_string();
    let run_b = Uuid::now_v7().to_string();
    let (c, _) = poimen_json(
        &runtime,
        &[
            "topic",
            "create",
            "board",
            "--workspace",
            &ws_id,
            "--partitions",
            "1",
            "--max-messages",
            "2",
            "--run",
            &run_a,
        ],
    );
    assert_eq!(c, 0);
    let (c, _) = poimen_json(
        &runtime,
        &[
            "topic",
            "create",
            "board",
            "--workspace",
            &ws_id,
            "--partitions",
            "1",
            "--max-messages",
            "2",
            "--run",
            &run_b,
        ],
    );
    assert_eq!(c, 0);

    // List filtered by run_a returns only run_a's topic.
    let (c, list_a) = poimen_json(
        &runtime,
        &["topic", "list", "--workspace", &ws_id, "--run", &run_a],
    );
    assert_eq!(c, 0, "{list_a}");
    assert_eq!(list_a["topics"].as_array().unwrap().len(), 1);
    assert_eq!(list_a["topics"][0]["topic"], "board");
    assert_eq!(list_a["topics"][0]["run_uid"], run_a);

    // Publish 2 messages to run_a, hit max_messages on 3rd.
    for msg in ["draft: round 1", "critique: round 1"] {
        let (c, res) = poimen_json(
            &runtime,
            &[
                "topic",
                "publish",
                "board",
                "--workspace",
                &ws_id,
                "--run",
                &run_a,
                msg,
            ],
        );
        assert_eq!(c, 0, "{res}");
    }
    let (c, err_cap) = poimen_json(
        &runtime,
        &[
            "topic",
            "publish",
            "board",
            "--workspace",
            &ws_id,
            "--run",
            &run_a,
            "draft: round 2",
        ],
    );
    assert_eq!(c, 1);
    assert!(
        err_cap["error"]["message"]
            .as_str()
            .unwrap()
            .contains("reached its limit of 2 messages"),
        "{err_cap}"
    );

    // run_b is unaffected and still accepts publishes.
    let (c, res_b) = poimen_json(
        &runtime,
        &[
            "topic",
            "publish",
            "board",
            "--workspace",
            &ws_id,
            "--run",
            &run_b,
            "isolated-b",
        ],
    );
    assert_eq!(c, 0, "{res_b}");
    let (c, tail_b) = poimen_json(
        &runtime,
        &[
            "topic",
            "tail",
            "board",
            "--workspace",
            &ws_id,
            "--run",
            &run_b,
        ],
    );
    assert_eq!(c, 0, "{tail_b}");
    assert_eq!(tail_b["messages"].as_array().unwrap().len(), 1);
    assert_eq!(tail_b["messages"][0]["payload"], "isolated-b");

    // Subscribe + groups + replay (read-only).
    let (c, sub) = poimen_json(
        &runtime,
        &[
            "topic",
            "subscribe",
            "orders",
            "--workspace",
            &ws_id,
            "--consumer",
            "worker-1",
            "--group",
            "pool",
        ],
    );
    assert_eq!(c, 0, "{sub}");
    assert_eq!(sub["subscription"]["group"], "pool");

    // Publish 2 unkeyed messages to 3-partition `orders` -> partitions 0, 1.
    let (c, p0) = poimen_json(
        &runtime,
        &["topic", "publish", "orders", "--workspace", &ws_id, "job-0"],
    );
    assert_eq!(c, 0, "{p0}");
    let (c, p1) = poimen_json(
        &runtime,
        &["topic", "publish", "orders", "--workspace", &ws_id, "job-1"],
    );
    assert_eq!(c, 0, "{p1}");
    assert_eq!(
        (
            p0["message"]["partition"].as_u64(),
            p1["message"]["partition"].as_u64()
        ),
        (Some(0), Some(1))
    );

    // Restart the daemon cleanly; next unkeyed publish MUST route to partition 2!
    daemon.stop_now();
    let _restarted = LiveDaemon::start(runtime.clone());
    let (c, p2) = poimen_json(
        &runtime,
        &["topic", "publish", "orders", "--workspace", &ws_id, "job-2"],
    );
    assert_eq!(c, 0, "{p2}");
    assert_eq!(p2["message"]["partition"], 2);

    // Replay is read-only and groups still shows full lag of 3.
    let (c, rep) = poimen_json(
        &runtime,
        &[
            "topic",
            "replay",
            "orders",
            "--workspace",
            &ws_id,
            "--from",
            "1",
        ],
    );
    assert_eq!(c, 0, "{rep}");
    assert_eq!(rep["messages"].as_array().unwrap().len(), 3);

    let (c, grps) = poimen_json(
        &runtime,
        &["topic", "groups", "orders", "--workspace", &ws_id],
    );
    assert_eq!(c, 0, "{grps}");
    assert_eq!(grps["groups"][0]["group"], "pool");
    assert_eq!(grps["groups"][0]["total_lag"], 3);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn agent_coord_topic_bus_and_non_mcp_terminal_wake_notice() {
    let root = std::env::temp_dir().join(format!("poimen-topic-wake-{}", Uuid::now_v7()));
    let runtime = root.join("run");
    fs::create_dir_all(&runtime).unwrap();

    let _daemon = LiveDaemon::start(runtime.clone());
    let (c, ws) = poimen_json(&runtime, &["workspace", "new"]);
    assert_eq!(c, 0, "{ws}");
    let ws_id = ws["workspace"].as_str().unwrap().to_owned();

    // Start a live shell agent `listener` (non-MCP provider = None/custom) that stays idle.
    let (c, started) = poimen_json(
        &runtime,
        &[
            "agent",
            "start",
            "--workspace",
            &ws_id,
            "--name",
            "listener",
            "--",
            "/bin/sh",
        ],
    );
    assert_eq!(c, 0, "{started}");
    let listener_pane = started["agent"]["pane"].as_str().unwrap().to_owned();

    // Create a topic and subscribe `listener` to it.
    let (c, _) = poimen_json(
        &runtime,
        &[
            "topic",
            "create",
            "alerts",
            "--workspace",
            &ws_id,
            "--partitions",
            "1",
        ],
    );
    assert_eq!(c, 0);
    let (c, _) = poimen_json(
        &runtime,
        &[
            "topic",
            "subscribe",
            "alerts",
            "--workspace",
            &ws_id,
            "--consumer",
            "listener",
            "--group",
            "watchers",
        ],
    );
    assert_eq!(c, 0);

    // Give the shell a moment to settle into its prompt.
    thread::sleep(Duration::from_millis(120));

    // Publishing wakes `listener` and delivers the sanitized message directly to its terminal!
    let (c, pub_res) = poimen_json(
        &runtime,
        &[
            "topic",
            "publish",
            "alerts",
            "--workspace",
            &ws_id,
            "--from",
            "lead",
            "deploy-ready-42",
        ],
    );
    assert_eq!(c, 0, "{pub_res}");
    assert_eq!(pub_res["woken"], serde_json::json!(["listener"]));

    // Verify the non-MCP subscriber's terminal received the excerpt.
    let end = Instant::now() + Duration::from_secs(5);
    let mut saw_notice = false;
    while Instant::now() < end {
        let (rc, read) = poimen_json(
            &runtime,
            &[
                "pane",
                "read",
                &listener_pane,
                "--mode",
                "recent",
                "--lines",
                "40",
            ],
        );
        if rc == 0
            && read["text"]
                .as_str()
                .is_some_and(|t| t.contains("alerts") && t.contains("deploy-ready-42"))
        {
            saw_notice = true;
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert!(
        saw_notice,
        "listener terminal did not receive topic wake notice"
    );

    // Verify authenticated agent `poimen agent coord topic-poll` + `topic-ack` inside the pane!
    let (c, _) = poimen_json(&runtime, &["pane", "send-keys", &listener_pane, "C-c"]);
    assert_eq!(c, 0);
    thread::sleep(Duration::from_millis(50));
    let poll_out = root.join("poll.json");
    let ack_out = root.join("ack.json");
    let cmd = format!(
        "{BIN} --runtime-dir {} agent coord topic-poll --topic alerts > {} && {BIN} --runtime-dir {} agent coord topic-ack --topic alerts --partition 0 --offset 1 --lease-generation 1 > {}",
        runtime.display(),
        poll_out.display(),
        runtime.display(),
        ack_out.display(),
    );
    let (c, res) = poimen_json(&runtime, &["pane", "run", &listener_pane, &cmd]);
    assert_eq!(c, 0, "{res}");

    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        if ack_out.is_file() && fs::metadata(&ack_out).unwrap().len() > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    let poll_val: Value =
        serde_json::from_str(&fs::read_to_string(&poll_out).expect("poll.json")).unwrap();
    assert_eq!(poll_val["ok"], true, "{poll_val}");
    assert_eq!(
        poll_val["data"]["messages"][0]["payload"],
        "deploy-ready-42"
    );
    assert_eq!(poll_val["data"]["messages"][0]["lease_generation"], 1);

    let ack_val: Value =
        serde_json::from_str(&fs::read_to_string(&ack_out).expect("ack.json")).unwrap();
    assert_eq!(ack_val["ok"], true, "{ack_val}");
    assert_eq!(ack_val["data"]["lease"]["committed_offset"], 1);

    // Lag should now be 0!
    let (c, grps) = poimen_json(
        &runtime,
        &["topic", "groups", "alerts", "--workspace", &ws_id],
    );
    assert_eq!(c, 0, "{grps}");
    assert_eq!(grps["groups"][0]["total_lag"], 0);

    let _ = fs::remove_dir_all(&root);
}
