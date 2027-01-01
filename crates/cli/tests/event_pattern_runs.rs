//! End-to-end tests for Flow v2 event-driven pattern runs (#554).

use poimen_daemon::{Config as DaemonConfig, current_uid, serve_until_with_governor, socket_path};
use poimen_sdk::CommunityGovernor;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

struct LiveDaemon {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LiveDaemon {
    fn start(runtime: PathBuf, max_concurrent: usize) -> Self {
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
            let _ = serve_until_with_governor(
                cfg,
                stop_bg,
                Box::new(CommunityGovernor { max_concurrent }),
            );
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
}

impl Drop for LiveDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn make_private_dir(path: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

fn wait_json(path: &Path) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(val) = serde_json::from_str::<Value>(raw.trim())
        {
            return val;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let raw = fs::read_to_string(path).unwrap_or_default();
    panic!(
        "timed out waiting for valid JSON at {}; raw: {raw:?}",
        path.display()
    );
}

#[test]
fn event_pattern_run_lifecycle_personas_starters_blocking_and_terminal_concurrency() {
    let root = std::env::temp_dir().join(format!("evr-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let runtime = root.join("run");
    let home = root.join("home");
    let config_home = root.join("config");
    let workdir = root.join("project");
    make_private_dir(&runtime);
    make_private_dir(&home);
    make_private_dir(&config_home);
    make_private_dir(&workdir);
    make_private_dir(&workdir.join(".poimen/patterns"));

    // Set project session.max_concurrent = 3 (matching daemon governor = 3).
    fs::write(
        workdir.join(".poimen/config.toml"),
        "schema_version = 1\n\n[session]\nmax_concurrent = 3\n",
    )
    .unwrap();

    // Custom Flow v2 pattern: 1 starter coordinator + 2 replicated workers = 3 agents.
    // Topic `tasks` starts with partitions = 1 and must auto-expand to 2 for the 2-replica group.
    fs::write(
        workdir.join(".poimen/patterns/mini-team.toml"),
        r#"
version = 2
kind = "orchestrator-worker"
coordinator = "lead"
summary = "Small test team"
when_to_use = "Testing event pattern runs"
example = "Split work across two workers"

[[topics]]
name = "tasks"
partitions = 1
max_messages = 10

[[topics]]
name = "results"
partitions = 1
max_messages = 10

[[nodes]]
id = "lead"
role = "brain"
start = true
persona = "CUSTOM_LEAD_PERSONA: coordinate and verify results"
publishes = ["tasks"]
consumes = ["results"]

[[nodes]]
id = "worker"
role = "coder"
replicas = 2
consumer_group = "workers"
persona = "CUSTOM_WORKER_PERSONA: implement assigned slice"
consumes = ["tasks"]
publishes = ["results"]
"#,
    )
    .unwrap();

    // Pattern with 4 agents to trigger quota confirmation warning (4 > max_concurrent=3).
    fs::write(
        workdir.join(".poimen/patterns/big-team.toml"),
        r#"
version = 2
kind = "orchestrator-worker"
coordinator = "lead"

[[topics]]
name = "tasks"
partitions = 1
max_messages = 10

[[topics]]
name = "results"
partitions = 1
max_messages = 10

[[nodes]]
id = "lead"
role = "brain"
start = true
publishes = ["tasks"]
consumes = ["results"]

[[nodes]]
id = "worker"
role = "coder"
replicas = 3
consumer_group = "workers"
consumes = ["tasks"]
publishes = ["results"]
"#,
    )
    .unwrap();

    let _daemon = LiveDaemon::start(runtime.clone(), 3);
    let poimen = |args: &[&str]| {
        let out = Command::new(BIN)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_RUNTIME_DIR", &runtime)
            .arg("--runtime-dir")
            .arg(&runtime)
            .args(args)
            .output()
            .expect("run poimen");
        let code = out.status.code().unwrap_or(-1);
        let text = if code == 0 {
            String::from_utf8_lossy(&out.stdout).to_string()
        } else {
            String::from_utf8_lossy(&out.stderr).to_string()
        };
        let val: Value = serde_json::from_str(&text).unwrap_or_else(|e| {
            panic!("invalid JSON for {args:?} (code {code}): {e}\nraw: {text}")
        });
        (code, val)
    };

    let (c, ws) = poimen(&["workspace", "new"]);
    assert_eq!(c, 0, "{ws}");
    let ws_id = ws["workspace"].as_str().unwrap().to_owned();

    // 0. `pattern plan` on an event-driven Flow v2 returns `compiled` and lists only starters in `ready`.
    let mini_path = workdir.join(".poimen/patterns/mini-team.toml");
    let (c, planned) = poimen(&[
        "pattern",
        "plan",
        mini_path.to_str().unwrap(),
        "--revision",
        "rev-v2",
        "--",
        "Build login flow",
    ]);
    assert_eq!(c, 0, "{planned}");
    assert_eq!(planned["preview"], true);
    assert_eq!(planned["ready"], serde_json::json!(["lead"]));
    assert_eq!(planned["compiled"]["frozen"]["flow"]["version"], 2);

    // 1. Launching without --confirm is rejected and explicitly flags quota when exceeding max_concurrent.
    let (c, err) = poimen(&[
        "pattern",
        "run",
        "big-team",
        "goal exceeding quota",
        "--workspace",
        &ws_id,
        "--cwd",
        workdir.to_str().unwrap(),
        "--no-worktree",
        "--command",
        "/bin/sh",
    ]);
    assert_ne!(c, 0, "expected confirmation rejection: {err}");
    let err_msg = err["error"]["message"].as_str().unwrap_or("");
    assert!(
        err_msg.contains("--confirm") && err_msg.contains("quota"),
        "expected quota confirmation message, got: {err}"
    );

    // 2. Launch mini-team (1 starter + 2 worker replicas = 3 agents) with --confirm.
    let (c, started) = poimen(&[
        "pattern",
        "run",
        "mini-team",
        "Build login flow",
        "--workspace",
        &ws_id,
        "--cwd",
        workdir.to_str().unwrap(),
        "--no-worktree",
        "--command",
        "/bin/sh",
        "--confirm",
    ]);
    assert_eq!(c, 0, "{started}");
    let run_uid = started["run_uid"].as_str().unwrap().to_owned();
    assert_eq!(started["state"], "running");

    // Each observation uses a new connection, as after closing and reopening the TUI.
    let observe = |after| {
        use poimen_protocol::{RequestBody, ResponseBody, coordination::EventRunAction};
        let mut client = poimen_sdk::PoimenClient::connect(&socket_path(&runtime)).unwrap();
        match client
            .call(RequestBody::EventRun {
                action: EventRunAction::Observe {
                    workspace: ws_id.parse().unwrap(),
                    run_uid: run_uid.clone(),
                    after,
                },
            })
            .unwrap()
        {
            ResponseBody::EventRun { data } => data,
            other => panic!("unexpected observation: {other:?}"),
        }
    };
    let snapshot = observe(0);
    assert_eq!(snapshot["agents"].as_array().unwrap().len(), 3);
    assert!(
        snapshot["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["attempt"].is_string())
    );
    let cursor = snapshot["cursor"].as_u64().unwrap();
    assert_eq!(observe(cursor)["agents"], serde_json::json!([]));
    // Verify topic `tasks` auto-expanded to 2 partitions to match the 2-replica `workers` group.
    let topics = started["topics"].as_array().unwrap();
    let tasks_topic = topics.iter().find(|t| t["topic"] == "tasks").unwrap();
    assert_eq!(tasks_topic["partition_count"], 2, "{tasks_topic}");

    let agents = started["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 3, "{agents:?}");
    let lead = agents.iter().find(|a| a["node_id"] == "lead").unwrap();
    let worker1 = agents
        .iter()
        .find(|a| a["node_id"] == "worker" && a["replica_index"] == 0)
        .unwrap();
    let worker2 = agents
        .iter()
        .find(|a| a["node_id"] == "worker" && a["replica_index"] == 1)
        .unwrap();
    assert_eq!(lead["start"], true);
    assert_eq!(worker1["start"], false);
    assert_eq!(worker1["consumer_group"], "workers");
    assert_eq!(worker2["consumer_group"], "workers");

    let lead_pane = lead["pane"].as_str().unwrap();
    let worker_pane = worker1["pane"].as_str().unwrap();

    // 3. Inspect TASK.json and delivery.json inside starter vs non-starter panes.
    let lead_task_out = root.join("lead_task.json");
    let worker_task_out = root.join("worker_task.json");
    let worker_delivery_out = root.join("worker_delivery.json");
    let lead_ctx_out = root.join("lead_ctx.json");
    let worker_ctx_out = root.join("worker_ctx.json");

    let (c, _) = poimen(&[
        "pane",
        "run",
        lead_pane,
        &format!(
            "cat \"$POIMEN_SKILLS_DIR/TASK.json\" > {} && {BIN} --runtime-dir {} agent coord task-context > {}",
            lead_task_out.display(),
            runtime.display(),
            lead_ctx_out.display(),
        ),
    ]);
    assert_eq!(c, 0);

    let (c, _) = poimen(&[
        "pane",
        "run",
        worker_pane,
        &format!(
            "cat \"$POIMEN_SKILLS_DIR/TASK.json\" > {} && cat \"$POIMEN_SKILLS_DIR/delivery.json\" > {} && {BIN} --runtime-dir {} agent coord task-context > {}",
            worker_task_out.display(),
            worker_delivery_out.display(),
            runtime.display(),
            worker_ctx_out.display(),
        ),
    ]);
    assert_eq!(c, 0);

    let lead_task = wait_json(&lead_task_out);
    let worker_task = wait_json(&worker_task_out);
    let worker_delivery = wait_json(&worker_delivery_out);
    let lead_ctx = wait_json(&lead_ctx_out);
    let worker_ctx = wait_json(&worker_ctx_out);

    // Starter gets the goal as `objective`; non-starter gets `null` and waits for messages.
    assert_eq!(lead_task["objective"], "Build login flow");
    assert!(
        worker_task["objective"].is_null(),
        "non-starter must not receive objective: {worker_task}"
    );
    // Pattern persona replaces role prompt, while role skills (`poimen-events`) are delivered.
    assert!(
        lead_task["role_prompt"]
            .as_str()
            .unwrap()
            .contains("CUSTOM_LEAD_PERSONA"),
        "{lead_task}"
    );
    assert!(
        worker_task["role_prompt"]
            .as_str()
            .unwrap()
            .contains("CUSTOM_WORKER_PERSONA"),
        "{worker_task}"
    );
    let skill_names: Vec<&str> = worker_delivery["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(
        skill_names.contains(&"poimen-events"),
        "expected poimen-events skill: {skill_names:?}"
    );

    // `task_context` returns goal, topology (nodes & topics), and persona.
    assert_eq!(lead_ctx["data"]["goal"], "Build login flow");
    assert_eq!(
        lead_ctx["data"]["persona"],
        "CUSTOM_LEAD_PERSONA: coordinate and verify results"
    );
    assert_eq!(lead_ctx["data"]["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(lead_ctx["data"]["topics"].as_array().unwrap().len(), 2);
    assert_eq!(
        worker_ctx["data"]["persona"],
        "CUSTOM_WORKER_PERSONA: implement assigned slice"
    );

    // 4. Worker reports blocked -> run transitions to `stalled` with reason; non-coordinator `report-done` denied.
    let block_out = root.join("block.json");
    let bad_done_out = root.join("bad_done.json");
    let (c, _) = poimen(&[
        "pane",
        "run",
        worker_pane,
        &format!(
            "({BIN} --runtime-dir {} agent coord report-done --summary nope 2> {} || true) && \
             {BIN} --runtime-dir {} agent coord report-blocked --reason 'missing schema' --details 'need v2 field' > {}",
            runtime.display(),
            bad_done_out.display(),
            runtime.display(),
            block_out.display(),
        ),
    ]);
    assert_eq!(c, 0);

    let bad_done = wait_json(&bad_done_out);
    assert_eq!(bad_done["error"]["code"], "permission_denied", "{bad_done}");
    let block_res = wait_json(&block_out);
    assert_eq!(block_res["data"]["state"], "stalled", "{block_res}");

    let (c, st) = poimen(&["pattern", "status", &run_uid, "--workspace", &ws_id]);
    assert_eq!(c, 0, "{st}");
    assert_eq!(st["state"], "stalled");
    assert!(
        st["reason"].as_str().unwrap().contains("missing schema"),
        "{st}"
    );

    let delta = observe(cursor);
    assert_eq!(delta["agents"].as_array().unwrap().len(), 1);
    assert!(
        delta["agents"][0]["blocked_reason"]
            .as_str()
            .unwrap()
            .contains("missing schema")
    );
    let mut live = poimen_tui::ops_studio::OpsStudio::open(
        poimen_tui::ops_studio::OpsTab::Runs,
        ws_id.parse().unwrap(),
        &config_home,
        &workdir,
        &Default::default(),
    );
    live.runs = vec![started.clone()];
    live.apply_live_page(0, snapshot.clone()).unwrap();
    live.apply_live_page(cursor, delta).unwrap();
    let recovered = observe(0);
    let sort = |map: &Value| {
        let mut agents = map["agents"].as_array().unwrap().clone();
        agents.sort_by_key(|a| a["agent_name"].to_string());
        agents
    };
    assert_eq!(sort(&live.selected_run_detail), sort(&recovered));
    // 5. Pause -> Resume clears stalled state back to running.
    let (c, paused) = poimen(&["pattern", "pause", &run_uid, "--workspace", &ws_id]);
    assert_eq!(c, 0, "{paused}");
    assert_eq!(paused["state"], "paused");

    let (c, resumed) = poimen(&["pattern", "resume", &run_uid, "--workspace", &ws_id]);
    assert_eq!(c, 0, "{resumed}");
    assert_eq!(resumed["state"], "running");

    // 6. Coordinator calls report-done -> run transitions to `done`.
    let done_out = root.join("done.json");
    let (c, _) = poimen(&[
        "pane",
        "run",
        lead_pane,
        &format!(
            "{BIN} --runtime-dir {} agent coord report-done --summary 'all verified' > {}",
            runtime.display(),
            done_out.display(),
        ),
    ]);
    assert_eq!(c, 0);
    let done_res = wait_json(&done_out);
    assert_eq!(done_res["data"]["state"], "done", "{done_res}");

    // 7. Terminal idle agents (3 still-alive shells from the `done` run) MUST NOT block a new
    //    session even though `max_concurrent = 3`!
    let (c, extra) = poimen(&[
        "agent",
        "start",
        "--workspace",
        &ws_id,
        "--name",
        "after-done",
        "--cwd",
        workdir.to_str().unwrap(),
        "--",
        "/bin/sh",
    ]);
    assert_eq!(
        c, 0,
        "idle agents from terminal run should not consume max_concurrent: {extra}"
    );

    // 8. `pattern runs` lists the completed run; `pattern stop` on a finished run is idempotent.
    let (c, runs) = poimen(&["pattern", "runs", "--workspace", &ws_id]);
    assert_eq!(c, 0, "{runs}");
    assert!(
        runs["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["run_uid"] == run_uid && r["state"] == "done"),
        "{runs}"
    );

    let (c, stopped) = poimen(&["pattern", "stop", &run_uid, "--workspace", &ws_id]);
    assert_eq!(c, 0, "{stopped}");

    let final_map = observe(0);
    let attempts = |m: &Value| {
        sort(m)
            .into_iter()
            .map(|a| (a["session"].clone(), a["attempt"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(attempts(&final_map), attempts(&snapshot));

    // Start another isolated shell run and send the very request emitted by
    // the graph's x/y confirmation. Observe the holders until all three exit.
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use poimen_protocol::{RequestBody, ResponseBody, StateInfo};
    let mut client = poimen_sdk::PoimenClient::connect(&socket_path(&runtime)).unwrap();
    for session in client.list_sessions().unwrap() {
        if matches!(session.state, StateInfo::Running | StateInfo::Starting) {
            client
                .call(RequestBody::Stop {
                    session: session.id,
                })
                .unwrap();
        }
    }
    let (code, second) = poimen(&[
        "pattern",
        "run",
        "mini-team",
        "Cancel from canvas",
        "--workspace",
        &ws_id,
        "--cwd",
        workdir.to_str().unwrap(),
        "--no-worktree",
        "--command",
        "/bin/sh",
        "--confirm",
    ]);
    assert_eq!(code, 0, "{second}");
    live.set_runs(vec![second.clone()], second.clone());
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    live.handle_key(key('x'));
    let poimen_tui::ops_studio::OpsEffect::DaemonRequest(req) = live.handle_key(key('y')) else {
        panic!("graph did not confirm stop")
    };
    let ResponseBody::EventRun { data } = client.call(*req).unwrap() else {
        panic!("missing stop receipt")
    };
    assert_eq!(data["state"], "stopped");
    let deadline = Instant::now() + Duration::from_secs(8);
    let sessions = second["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["session"].as_str().unwrap())
        .collect::<Vec<_>>();
    loop {
        if client.list_sessions().unwrap().iter().all(|s| {
            !sessions.contains(&s.id.to_string().as_str())
                || matches!(
                    s.state,
                    StateInfo::Failed | StateInfo::Exited { .. } | StateInfo::Terminated { .. }
                )
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "run still owns a live holder");
        thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn native_canvas_tracks_approval_evidence_and_reconnect() {
    let status = std::process::Command::new("python3")
        .args(["-B", "../../tests/flows/native_threads.py", BIN, "observe"])
        .status()
        .expect("run the offline native canvas scenario");
    assert!(status.success());
}
