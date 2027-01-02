//! Comprehensive real end-to-end (E2E) tests verifying every Poimen runtime, CLI,
//! inter-agent communication/discovery protocol (`poimen-comms` skill + `POIMEN_SOCKET`
//! auto-discovery + `agent whoami` + bus + waits), multi-role patterns, config/roles/skills/machines,
//! and interactive TUI modal/command workflow against the real `poimen` binary.

use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

mod support;
use support::{MiniVtScreen, wait_screen_contains};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");
static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "poimen-full-e2e-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

fn write_private(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .unwrap();
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    f.write_all(content.as_bytes()).unwrap();
}

fn init_git_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"e2e-demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(repo.join("hello.txt"), "initial line\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "e2e@example.com"][..],
        &["config", "user.name", "Poimen E2E"][..],
        &["add", "Cargo.toml", "hello.txt"][..],
        &["commit", "-m", "initial commit"][..],
    ] {
        let out = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

struct DaemonGuard {
    child: Child,
    runtime: PathBuf,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        kill_daemons_for_runtime(&self.runtime);
    }
}

fn kill_daemons_for_runtime(runtime: &Path) {
    // `pkill` never matches itself.
    let run = runtime.display();
    let _ = Command::new("pkill")
        .args(["-KILL", "-f", "--"])
        .arg(format!("{run}.*daemon|holder.*{run}"))
        .status();
}

fn start_daemon(runtime: &Path, path_env: &str) -> DaemonGuard {
    daemon_with_budget(runtime, path_env, None)
}

fn daemon_with_budget(runtime: &Path, path_env: &str, budget: Option<u32>) -> DaemonGuard {
    daemon_with_settings(runtime, path_env, budget, None)
}

fn daemon_with_settings(
    runtime: &Path,
    path_env: &str,
    budget: Option<u32>,
    config_root: Option<&Path>,
) -> DaemonGuard {
    fs::create_dir_all(runtime).unwrap();
    let mut command = Command::new(BIN);
    command.env_remove("POIMEN_MEMORY_BUDGET_MIB");
    if let Some(root) = config_root {
        command
            .env("XDG_CONFIG_HOME", root)
            .env("XDG_STATE_HOME", root.join("state"))
            .env("HOME", root);
    }
    if let Some(cap) = budget {
        command.env("POIMEN_MEMORY_BUDGET_MIB", cap.to_string());
    }
    let child = command
        .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
        .env("PATH", path_env)
        .env_remove("POIMEN_RUNTIME_DIR")
        .env_remove("POIMEN_SOCKET")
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
            "daemon.sock did not become ready at {}",
            sock.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
    DaemonGuard {
        child,
        runtime: runtime.to_path_buf(),
    }
}

fn run_poimen(runtime: &Path, xdg: &Path, cwd: &Path, path_env: &str, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--runtime-dir")
        .arg(runtime)
        .args(args)
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", xdg)
        .env("HOME", xdg)
        .env("PATH", path_env)
        .env_remove("POIMEN_RUNTIME_DIR")
        .env_remove("POIMEN_SOCKET")
        .env_remove("POIMEN_PANE_ID")
        .env_remove("POIMEN_WORKSPACE_ID")
        .env_remove("POIMEN_TAB_ID")
        .output()
        .expect("run poimen")
}

fn parse_json(out: &Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&s).unwrap_or_else(|e| {
        panic!(
            "invalid stdout json ({e}):\nstatus: {:?}\nstdout: {s}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn e2e_multi_agent_comms_skill_discovery_bus_and_waits() {
    let root = temp_dir("comms");
    let runtime = root.join("run");
    let xdg = root.join("xdg");
    let repo = root.join("repo");
    fs::create_dir_all(&xdg).unwrap();
    init_git_repo(&repo);

    write_private(
        &xdg.join("poimen/config.toml"),
        "schema_version=1\n[skills]\ndisabled=['security-review']\n",
    );
    // Put the freshly compiled `poimen` binary directory first on PATH so agents inside PTYs can invoke `poimen` directly.
    let bin_dir = Path::new(BIN).parent().unwrap();
    let test_path = format!("{}:/usr/bin:/bin", bin_dir.display());
    let _daemon = start_daemon(&runtime, &test_path);

    // 1. Spawn `brain`, `coder` (isolated git worktree), and `reviewer` (read-only default) with real `/bin/sh`.
    let brain = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &[
            "spawn",
            "brain",
            "--command",
            "/bin/sh",
            "--no-prompt-paste",
        ],
    ));
    assert_eq!(brain["ok"], true);
    assert_eq!(brain["agent"], "brain-1");

    let coder = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &[
            "spawn",
            "coder",
            "--skill",
            "debug",
            "--no-skill",
            "write-tests",
            "--skill",
            "security-review",
            "--command",
            "/bin/sh",
            "--no-prompt-paste",
        ],
    ));
    assert_eq!(coder["ok"], true);
    assert_eq!(coder["agent"], "coder-1");
    let catalog_dir = PathBuf::from(coder["skills_dir"].as_str().unwrap());
    assert!(catalog_dir.join("debug/SKILL.md").is_file());
    assert!(!catalog_dir.join("write-tests").exists());
    assert!(!catalog_dir.join("security-review").exists());
    let delivery: Value =
        serde_json::from_slice(&fs::read(catalog_dir.join("delivery.json")).unwrap()).unwrap();
    assert!(
        delivery["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["name"] == "debug" && d["reasons"] == serde_json::json!(["agent"]))
    );
    let coder_wt = PathBuf::from(coder["worktree"].as_str().expect("coder worktree"));
    assert!(coder_wt.is_dir());

    let reviewer = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &[
            "spawn",
            "reviewer",
            "--command",
            "/bin/sh",
            "--no-prompt-paste",
        ],
    ));
    assert_eq!(reviewer["ok"], true);
    assert_eq!(reviewer["agent"], "reviewer-1");
    assert_eq!(reviewer["read_only_default"], true);
    assert_eq!(reviewer["permission_ceiling"], "ask");

    // 2. Every spawned agent MUST automatically receive the global `poimen-comms` skill in its private bundle.
    for agent in [&brain, &coder, &reviewer] {
        let sdir = PathBuf::from(agent["skills_dir"].as_str().unwrap());
        let comms_path = sdir.join("poimen-comms/SKILL.md");
        assert!(
            comms_path.is_file(),
            "{} missing poimen-comms/SKILL.md",
            agent["agent"]
        );
        assert_eq!(
            fs::metadata(&comms_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let body = fs::read_to_string(&comms_path).unwrap();
        assert!(body.contains("poimen agent whoami"));
        assert!(body.contains("poimen agent send"));
        assert!(body.contains("poimen agent inbox --current --unread"));
        assert!(body.contains("poimen agent register-wait"));
        let idx = fs::read_to_string(sdir.join("INDEX.md")).unwrap();
        assert!(idx.contains("poimen-comms"));
    }

    let brain_pane = brain["pane"].as_str().unwrap().to_string();
    let coder_pane = coder["pane"].as_str().unwrap().to_string();
    let reviewer_pane = reviewer["pane"].as_str().unwrap().to_string();

    // 3. From INSIDE coder-1's live PTY (NO --runtime-dir, NO POIMEN_RUNTIME_DIR -> proves POIMEN_SOCKET auto-discovery!),
    //    run `poimen agent whoami` and verify self + peers discovery!
    let whoami_out_file = root.join("coder_whoami.json");
    let cmd = format!(
        "poimen agent whoami > {} && printf 'WHOAMI_%s_DONE\\n' OK",
        whoami_out_file.display()
    );
    let r = run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["pane", "run", &coder_pane, &cmd],
    );
    assert_eq!(r.status.code(), Some(0));
    let w = run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &[
            "pane",
            "wait-output",
            &coder_pane,
            "--match",
            "WHOAMI_OK_DONE",
            "--timeout-ms",
            "5000",
        ],
    );
    assert_eq!(
        w.status.code(),
        Some(0),
        "wait-output stderr: {}",
        String::from_utf8_lossy(&w.stderr)
    );
    let whoami: Value = serde_json::from_str(&fs::read_to_string(&whoami_out_file).unwrap())
        .expect("valid whoami json");
    assert_eq!(whoami["ok"], true);
    assert_eq!(whoami["self"]["name"], "coder-1");
    assert_eq!(whoami["self"]["role"], "coder");
    assert_eq!(whoami["self"]["pane"], coder_pane);
    assert_eq!(
        whoami["self"]["worktree_path"],
        coder_wt.display().to_string()
    );
    let peer_names: Vec<&str> = whoami["peers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(peer_names.contains(&"brain-1"), "peers: {peer_names:?}");
    assert!(peer_names.contains(&"reviewer-1"), "peers: {peer_names:?}");

    // 4. From INSIDE brain-1's live PTY, send a direct brief to `coder-1` BY NAME and register a wait BY NAME!
    let brain_wait_file = root.join("brain_wait.json");
    let brain_cmd = format!(
        "poimen agent send --to coder-1 --kind brief 'TASK_42_BUILD' >/dev/null && \
         poimen agent register-wait --await coder-1 --reason 'WAIT_TASK_42' > {} && \
         printf 'BRAIN_%s_OK\\n' SENT",
        brain_wait_file.display()
    );
    assert_eq!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &["pane", "run", &brain_pane, &brain_cmd],
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &[
                "pane",
                "wait-output",
                &brain_pane,
                "--match",
                "BRAIN_SENT_OK",
                "--timeout-ms",
                "5000",
            ],
        )
        .status
        .code(),
        Some(0)
    );
    let wait_json: Value =
        serde_json::from_str(&fs::read_to_string(&brain_wait_file).unwrap()).unwrap();
    let wait_id = wait_json["wait"]["id"].as_str().unwrap().to_string();
    assert_eq!(wait_json["wait"]["awaited"][0], coder_pane);

    // The daemon derives the caller from the PTY, even if a different
    // participant was selected on the command line.
    let denied = root.join("denied.log");
    let checks = format!(
        "poimen agent send --from brain-1 --to coder-1 --kind brief test > {0} 2>&1; \\
         poimen agent resolve-wait {wait_id} --summary test >> {0} 2>&1; \\
         printf 'CHECKED_%s_OK\\n' SCOPE",
        denied.display()
    );
    assert!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &["pane", "run", &coder_pane, &checks]
        )
        .status
        .success()
    );
    assert!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &[
                "pane",
                "wait-output",
                &coder_pane,
                "--match",
                "CHECKED_SCOPE_OK",
                "--timeout-ms",
                "5000"
            ]
        )
        .status
        .success()
    );
    let errors = fs::read_to_string(denied).unwrap();
    assert_eq!(errors.matches("permission_denied").count(), 2, "{errors}");

    // 5. From INSIDE coder-1's live PTY, read unread inbox, ack message, send deliverable to `@brain-1`, and broadcast!
    let coder_inbox_file = root.join("coder_inbox.json");
    let coder_inbox_cmd = format!(
        "poimen agent inbox --current --unread > {} && printf 'INBOX_%s_OK\\n' READ",
        coder_inbox_file.display()
    );
    assert_eq!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &["pane", "run", &coder_pane, &coder_inbox_cmd],
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &[
                "pane",
                "wait-output",
                &coder_pane,
                "--match",
                "INBOX_READ_OK",
                "--timeout-ms",
                "5000",
            ],
        )
        .status
        .code(),
        Some(0)
    );
    let coder_inbox: Value =
        serde_json::from_str(&fs::read_to_string(&coder_inbox_file).unwrap()).unwrap();
    let msgs = coder_inbox["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["payload"], "TASK_42_BUILD");
    let msg_id = msgs[0]["id"].as_str().unwrap().to_string();

    let coder_reply_cmd = format!(
        "poimen agent ack {msg_id} --current >/dev/null && \
         poimen agent send --to @brain-1 --kind deliverable 'DELIVERABLE_42_DONE' >/dev/null && \
         poimen agent send --kind update 'BROADCAST_42_ALL' >/dev/null && \
         printf 'CODER_%s_OK\\n' REPLIED"
    );
    assert_eq!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &["pane", "run", &coder_pane, &coder_reply_cmd],
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &[
                "pane",
                "wait-output",
                &coder_pane,
                "--match",
                "CODER_REPLIED_OK",
                "--timeout-ms",
                "5000",
            ],
        )
        .status
        .code(),
        Some(0)
    );

    // 6. Verify coder's acked message is gone from unread, brain received deliverable + broadcast,
    //    and reviewer received the workspace broadcast (resolved by agent name!).
    let coder_after = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["agent", "inbox", "--agent", "coder-1", "--unread"],
    ));
    let coder_after_payloads: Vec<&str> = coder_after["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["payload"].as_str())
        .collect();
    assert!(
        !coder_after_payloads.contains(&"TASK_42_BUILD"),
        "acked message must not remain unread: {coder_after_payloads:?}"
    );

    let brain_inbox = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["agent", "inbox", "--agent", "brain-1", "--unread"],
    ));
    let brain_payloads: Vec<&str> = brain_inbox["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["payload"].as_str())
        .collect();
    assert!(brain_payloads.contains(&"DELIVERABLE_42_DONE"));
    assert!(brain_payloads.contains(&"BROADCAST_42_ALL"));

    let rev_inbox = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["agent", "inbox", "--agent", "reviewer-1", "--unread"],
    ));
    let rev_payloads: Vec<&str> = rev_inbox["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["payload"].as_str())
        .collect();
    assert!(rev_payloads.contains(&"BROADCAST_42_ALL"));
    assert!(!rev_payloads.contains(&"DELIVERABLE_42_DONE"));

    // 7. Resolve the blocking wait and verify `agent waits --waiter brain-1` shows resolved.
    let resolved = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["agent", "resolve-wait", &wait_id, "--summary", "DONE_42"],
    ));
    assert_eq!(resolved["ok"], true);
    assert_eq!(resolved["wait"]["status"], "resolved");

    let waits = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["agent", "waits", "--waiter", "brain-1"],
    ));
    assert_eq!(waits["waits"][0]["status"], "resolved");

    // 8. Also test `agent read` + `pane send-keys` on reviewer-1.
    assert_eq!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &[
                "pane",
                "send-keys",
                &reviewer_pane,
                "literal:printf 'REV_%s_OK\\n' KEYS",
                "Enter",
            ],
        )
        .status
        .code(),
        Some(0)
    );
    let waited = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &[
            "agent",
            "wait",
            "reviewer-1",
            "--until",
            "REV_KEYS_OK",
            "--timeout-ms",
            "5000",
        ],
    ));
    assert_eq!(waited["ok"], true);
    let read_rev = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["agent", "read", "reviewer-1", "--mode", "recent"],
    ));
    assert!(read_rev["text"].as_str().unwrap().contains("REV_KEYS_OK"));

    for s in [&brain, &coder, &reviewer] {
        let _ = run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &["stop", s["session"].as_str().unwrap()],
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_pattern_run_cli_spawns_team_worktree_and_broadcasts_roster() {
    let root = temp_dir("pattern-run");
    let runtime = root.join("run");
    let xdg = root.join("xdg");
    let repo = root.join("repo");
    fs::create_dir_all(&xdg).unwrap();
    init_git_repo(&repo);
    let test_path = format!(
        "{}:/usr/bin:/bin",
        Path::new(BIN).parent().unwrap().display()
    );
    let _daemon = start_daemon(&runtime, &test_path);

    let list = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["pattern", "list"],
    ));
    assert_eq!(list["patterns"].as_array().unwrap().len(), 3);

    let show = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["pattern", "show", "bugfix-fast"],
    ));
    let tree_text: String = show["pattern"]["ascii_tree"]
        .as_array()
        .expect("ascii_tree array")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(tree_text.contains("coder"), "tree: {tree_text}");

    let launched = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &[
            "pattern",
            "run",
            "bugfix-fast",
            "fix parser panic",
            "--command",
            "/bin/sh",
            "--no-prompt-paste",
        ],
    ));
    assert_eq!(launched["ok"], true);
    assert_eq!(launched["pattern"], "bugfix-fast");
    assert!(launched["team_brief_id"].as_str().is_some());
    let agents = launched["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2);
    assert_eq!(agents[0]["agent"], "coder-1");
    assert!(PathBuf::from(agents[0]["worktree"].as_str().unwrap()).is_dir());
    assert_eq!(agents[1]["agent"], "tester-1");

    // Both spawned agents received the automatic team brief broadcast on the bus!
    for name in ["coder-1", "tester-1"] {
        let inbox = parse_json(&run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &["agent", "inbox", "--agent", name, "--unread"],
        ));
        let msgs = inbox["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1, "expected team brief for {name}");
        let body = msgs[0]["payload"].as_str().unwrap();
        assert!(body.contains("@coder-1"), "brief: {body}");
        assert!(body.contains("@tester-1"), "brief: {body}");
        assert!(body.contains("fix parser panic"), "brief: {body}");
    }

    for a in agents {
        let _ = run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &["stop", a["session"].as_str().unwrap()],
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_config_roles_skills_export_import_and_wireguard_machines() {
    let root = temp_dir("cli-crud");
    let runtime = root.join("run");
    let xdg = root.join("xdg");
    let repo = root.join("repo");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let test_path = "/usr/bin:/bin";

    // 1. Config init (TOML + Lua), path, check, show, explain.
    assert!(
        run_poimen(&runtime, &xdg, &repo, test_path, &["config", "init"])
            .status
            .success()
    );
    assert!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            test_path,
            &["config", "init", "--lua"]
        )
        .status
        .success()
    );
    assert!(
        run_poimen(&runtime, &xdg, &repo, test_path, &["config", "check"])
            .status
            .success()
    );
    let explain = run_poimen(
        &runtime,
        &xdg,
        &repo,
        test_path,
        &["config", "explain", "tui.mouse"],
    );
    assert!(explain.status.success());
    assert!(String::from_utf8_lossy(&explain.stdout).contains("tui.mouse = true"));

    // 2. Role CRUD + export/import roundtrip.
    let created = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        test_path,
        &[
            "role",
            "create",
            "qa",
            "--vendor",
            "claude",
            "--permission-ceiling",
            "ask",
            "--read-only",
            "--skill",
            "write-tests",
        ],
    ));
    assert_eq!(created["ok"], true);
    let shown = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        test_path,
        &["role", "show", "qa"],
    ));
    assert_eq!(shown["role"]["permission_ceiling"], "ask");
    assert_eq!(shown["role"]["read_only_default"], true);

    assert_eq!(
        parse_json(&run_poimen(
            &runtime,
            &xdg,
            &repo,
            test_path,
            &["role", "add-skill", "qa", "debug"],
        ))["ok"],
        true
    );
    assert_eq!(
        parse_json(&run_poimen(
            &runtime,
            &xdg,
            &repo,
            test_path,
            &["role", "remove-skill", "qa", "debug"],
        ))["ok"],
        true
    );

    let export_file = root.join("qa.role.toml");
    assert_eq!(
        parse_json(&run_poimen(
            &runtime,
            &xdg,
            &repo,
            test_path,
            &[
                "role",
                "export",
                "qa",
                "--out",
                &export_file.display().to_string()
            ],
        ))["ok"],
        true
    );
    assert_eq!(
        parse_json(&run_poimen(
            &runtime,
            &xdg,
            &repo,
            test_path,
            &["role", "delete", "qa"],
        ))["removed"],
        true
    );
    assert_eq!(
        parse_json(&run_poimen(
            &runtime,
            &xdg,
            &repo,
            test_path,
            &["role", "import", &export_file.display().to_string()],
        ))["imported"][0],
        "qa"
    );
    let restored = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        test_path,
        &["role", "show", "qa"],
    ));
    assert_eq!(restored["role"]["permission_ceiling"], "ask");
    assert_eq!(restored["role"]["read_only_default"], true);

    // 3. Skill CRUD + explain + global/disable/reset.
    let sk = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        test_path,
        &[
            "skill",
            "create",
            "custom-proto",
            "--description",
            "Use when validating custom protocols.",
            "--role",
            "qa",
        ],
    ));
    assert_eq!(sk["ok"], true);
    let sk_show = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        test_path,
        &["skill", "show", "custom-proto"],
    ));
    assert_eq!(sk_show["skill"]["tier"], "user");
    let sk_exp = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        test_path,
        &["skill", "explain", "poimen-comms"],
    ));
    assert_eq!(sk_exp["global"], true);
    assert_eq!(
        parse_json(&run_poimen(
            &runtime,
            &xdg,
            &repo,
            test_path,
            &["skill", "reset", "custom-proto"],
        ))["removed_override"],
        true
    );

    // 4. WireGuard private machines accepted, public IP strictly rejected.
    let user_toml = xdg.join("poimen").join("config.toml");
    write_private(
        &user_toml,
        r#"schema_version = 1

[machines.gpu-box]
address = "10.100.0.2"
port = 22
role = "spoke"
user = "apolo"
wireguard_iface = "wg0"
"#,
    );
    let machines = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        test_path,
        &["machine", "list"],
    ));
    let m_list = machines["machines"].as_array().unwrap();
    assert_eq!(m_list.len(), 2);
    assert_eq!(m_list[0]["name"], "local");
    assert_eq!(m_list[1]["name"], "gpu-box");

    // Public IP in [machines] must fail validation!
    write_private(
        &user_toml,
        r#"schema_version = 1

[machines.bad-public]
address = "8.8.8.8"
"#,
    );
    let bad = run_poimen(&runtime, &xdg, &repo, test_path, &["machine", "list"]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("private WireGuard"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_interactive_tui_all_modals_git_diff_commit_ro_lock_and_worktree_spawn() {
    let root = temp_dir("tui-all");
    let runtime = root.join("run");
    let xdg = root.join("xdg");
    let repo = root.join("repo");
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    init_git_repo(&repo);

    // Modify hello.txt so Git Changes/Diff modal has a real unstaged diff to inspect, stage, unstage, and commit.
    fs::write(repo.join("hello.txt"), "initial line\nchanged line e2e\n").unwrap();

    // Configure a private WireGuard machine in user config so Remote Machines modal lists it.
    write_private(
        &xdg.join("poimen").join("config.toml"),
        r#"schema_version = 1

[roles.tester]
vendor = "simulator"
required_capabilities = ["instructions"]
worktree = false

[roles.docs]
vendor = "simulator"
required_capabilities = ["mcp"]

[machines.wg-dev]
address = "10.99.0.2"
port = 22
role = "spoke"
user = "apolo"
wireguard_iface = "wg0"
"#,
    );

    // Spawn `poimen tui --ascii` inside a real PTY with CWD = repo and clean PATH (/usr/bin:/bin -> shell fallback for :spawn).
    let env_args = vec![
        "-u".to_string(),
        "POIMEN_RUNTIME_DIR".to_string(),
        "-u".to_string(),
        "POIMEN_SOCKET".to_string(),
        format!("XDG_CONFIG_HOME={}", xdg.display()),
        format!("HOME={}", xdg.display()),
        "PATH=/usr/bin:/bin".to_string(),
        "SHELL=/bin/sh".to_string(),
        BIN.to_string(),
        "--runtime-dir".to_string(),
        runtime.display().to_string(),
        "tui".to_string(),
        "--ascii".to_string(),
    ];
    let (mut tui, mut reader, mut writer) = poimen_holder::pty::Pty::spawn(
        "/usr/bin/env",
        &env_args,
        Some(&repo),
        poimen_holder::pty::Size {
            rows: 36,
            cols: 120,
        },
    )
    .expect("spawn poimen tui in PTY");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut screen = MiniVtScreen::new(36, 120);
    wait_screen_contains(&rx, &mut screen, "Workspaces");
    wait_screen_contains(&rx, &mut screen, "Agents (");

    // 1. Universal PTY Escape Hatch: Ctrl+\ (0x1c) -> NAV mode!
    writer.write_all(&[0x1c]).unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "NAV");

    // 2. Open Help (?), Roles (R), Skills (S), Machines (M), Patterns (P), Tasks (T), Git Changes (G).
    writer.write_all(b"?").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "Shortcuts");

    writer.write_all(b"R").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "auditor");
    wait_screen_contains(&rx, &mut screen, "researcher");

    writer.write_all(b"S").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "poimen-comms");

    writer.write_all(b"M").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "wg-dev");
    wait_screen_contains(&rx, &mut screen, "10.99.0.2");

    writer.write_all(b"P").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "Patterns Studio");
    wait_screen_contains(&rx, &mut screen, "agentcoder");

    writer.write_all(b"T").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "Tasks / lowmem");
    wait_screen_contains(&rx, &mut screen, "MiB");
    wait_screen_contains(&rx, &mut screen, "[Focus]");
    wait_screen_contains(&rx, &mut screen, "[Stop]");

    // 3. Git Changes / Diff modal (G): inspect diff, stage (`s`), unstage (`u`), stage (`s`), commit (`c` -> `:commit e2e tui commit`).
    writer.write_all(b"G").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "hello.txt");
    wait_screen_contains(&rx, &mut screen, "changed line e2e");

    writer.write_all(b"s").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, " staged hello.txt");

    writer.write_all(b"u").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, " unstaged hello.txt");

    writer.write_all(b"s").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, " staged hello.txt");

    // Press `c` in Changes modal -> opens `:commit ` command bar -> complete message and Enter!
    writer.write_all(b"ce2e tui commit\r").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "git commit:");

    let git_log = Command::new("git")
        .current_dir(&repo)
        .args(["log", "-1", "--pretty=%s"])
        .output()
        .expect("git log");
    assert_eq!(
        String::from_utf8_lossy(&git_log.stdout).trim(),
        "e2e tui commit"
    );

    // 4. `:spawn reviewer` -> auto-locks `[RO]`, blocks typing until `:intervene` unlocks `[RW]`!
    writer.write_all(&[0x1c]).unwrap(); // ensure NAV
    writer.write_all(b":spawn reviewer\r").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "reviewer-1");
    wait_screen_contains(&rx, &mut screen, "[RO]");

    // Typing while locked must show the read-only guard message instead of executing!
    writer.write_all(b"x").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "pane is read-only [RO]");

    // Unlock via `:intervene`, then run a real command in reviewer-1's shell.
    writer.write_all(&[0x1c]).unwrap();
    writer.write_all(b":intervene\r").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "unlocked");

    writer
        .write_all(b"printf 'UNLOCKED_%s_OK\\n' RW\r")
        .unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "UNLOCKED_RW_OK");

    // 5. `:spawn coder` from inside TUI -> creates a REAL isolated git worktree (`poimen/coder-1`)!
    writer.write_all(&[0x1c]).unwrap();
    writer.write_all(b":spawn coder\r").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "coder-1");

    // Preflight also runs for palette commands. A rejected role leaves the tab list intact.
    let tabs = || {
        parse_json(&run_poimen(
            &runtime,
            &xdg,
            &repo,
            "/usr/bin:/bin",
            &["tab", "list"],
        ))
    };
    let before = tabs();
    writer.write_all(&[0x1c]).unwrap();
    writer.write_all(b":spawn docs\r").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "role docs requires");
    assert_eq!(tabs(), before);
    writer.write_all(&[0x1c]).unwrap();
    writer.write_all(b":spawn tester tui-objective\r").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "Simulator ready");
    wait_screen_contains(&rx, &mut screen, "tui-objective");

    // 6. `:ws new` -> creates workspace w2, then detach cleanly with Ctrl-b d.
    writer.write_all(&[0x1c]).unwrap();
    writer.write_all(b":ws new\r").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "new workspace w2");

    writer.write_all(&[0x02, b'd']).unwrap();
    writer.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let exit = loop {
        if let Some(e) = tui.try_wait().unwrap() {
            break e;
        }
        assert!(Instant::now() < deadline, "TUI did not exit after Ctrl-b d");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(exit.code, 0);

    // 7. Verify via CLI that `coder-1` was registered with a real isolated git worktree created by the TUI!
    let agents = parse_json(&run_poimen(
        &runtime,
        &xdg,
        &repo,
        "/usr/bin:/bin",
        &["agent", "list"],
    ));
    let list = agents["agents"].as_array().unwrap();
    let coder_entry = list
        .iter()
        .find(|a| a["name"] == "coder-1")
        .expect("coder-1 registered");
    let wt_str = coder_entry["worktree_path"]
        .as_str()
        .expect("TUI :spawn coder must create and register a real git worktree");
    assert!(PathBuf::from(wt_str).is_dir());

    // Clean up all sessions and isolated daemon.
    let sessions_list = run_poimen(&runtime, &xdg, &repo, "/usr/bin:/bin", &["list"]);
    for line in String::from_utf8_lossy(&sessions_list.stdout)
        .lines()
        .skip(1)
    {
        if let Some(sid) = line.split_whitespace().next() {
            let _ = run_poimen(&runtime, &xdg, &repo, "/usr/bin:/bin", &["stop", sid]);
        }
    }
    kill_daemons_for_runtime(&runtime);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn policy_reports_the_daemon_and_never_starts_a_session() {
    let runtime = temp_dir("policy");
    let path = std::env::var("PATH").unwrap();
    let run = |args: &[&str]| run_poimen(&runtime, &runtime, &runtime, &path, args);
    for args in [
        &["policy", "1"][..],
        &["policy", "0", "16"],
        &["policy", "1", "4294967296"],
    ] {
        assert_eq!(run(args).status.code(), Some(2));
    }
    assert_eq!(run(&["policy"]).status.code(), Some(1));
    let daemon = start_daemon(&runtime, &path);
    let before = run(&["list"]);
    assert!(before.status.success());
    for args in [&["policy"][..], &["policy", "2048", "1024"]] {
        let out = run(args);
        assert!(out.status.success());
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reply["compiled"], "community");
        assert_eq!(reply["active"], "community");
        assert_eq!(
            reply["probe"]["decision"],
            if args.len() == 1 { "allow" } else { "queue" }
        );
        assert_eq!(reply["probe"]["budget_mib"], 1024);
    }
    assert_eq!(run(&["list"]).stdout, before.stdout);
    drop(daemon);
    fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn resources_shows_what_admission_counts_and_reserves_nothing() {
    let runtime = temp_dir("resources");
    let path = std::env::var("PATH").unwrap();
    let run = |args: &[&str]| run_poimen(&runtime, &runtime, &runtime, &path, args);
    assert_eq!(run(&["resources", "--bad"]).status.code(), Some(2));
    assert_eq!(run(&["resources"]).status.code(), Some(1));
    let daemon = daemon_with_budget(&runtime, &path, Some(700));
    let read = || -> Value {
        let out = run(&["resources", "--json"]);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let empty = read();
    assert_eq!(empty["sessions"], serde_json::json!([]));
    assert_eq!(empty["machine"]["budget_bytes"], 700u64 << 20);

    let started = run(&["start", "--", "/bin/sleep", "30"]);
    assert!(started.status.success(), "{started:?}");
    let list = run(&["list"]).stdout;
    let seen = read();
    let (machine, session) = (&seen["machine"], &seen["sessions"][0]);
    let number = |v: &Value| v.as_u64().unwrap_or_else(|| panic!("{seen}"));
    assert_eq!(session["problem"], Value::Null, "{seen}");
    assert!(["rss", "cgroup_v2"].contains(&session["source"].as_str().unwrap()));
    // The use and the part still pending make up the reservation, once.
    let reserved = number(&session["reserved_bytes"]);
    assert_eq!(
        number(&session["used_bytes"]) + number(&session["pending_bytes"]),
        reserved
    );
    assert_eq!(
        number(&machine["budget_left_bytes"]),
        (700 << 20) - number(&machine["overhead_bytes"]) - reserved
    );
    let text = String::from_utf8(run(&["resources"]).stdout).unwrap();
    assert!(text.contains("budget     700 MiB"), "{text}");
    assert!(
        text.is_ascii() && text.lines().all(|l| l.len() <= 80),
        "{text}"
    );
    assert_eq!(run(&["list"]).stdout, list);
    drop(daemon);
    fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn private_environment_reaches_the_pty_without_appearing_in_holder_argv() {
    use poimen_protocol::{ErrorCode, RequestBody, ResponseBody};
    use poimen_sdk::PoimenClient;
    let runtime = temp_dir("env");
    let daemon = start_daemon(&runtime, &std::env::var("PATH").unwrap());
    let mut client = PoimenClient::connect(&runtime.join("daemon.sock")).unwrap();
    let create = |key: &str, value: &str| RequestBody::Create {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            r#"printf %s "$DEMO_KEY" > received; exec sleep 15"#.into(),
        ],
        cwd: Some(runtime.display().to_string()),
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: std::collections::BTreeMap::from([(key.to_owned(), value.to_owned())]),
    };
    for (key, value) in [
        ("", "never-log"),
        ("bad=key", "never-log"),
        ("bad\0key", "never-log"),
        ("DEMO_KEY", "never-log\0"),
    ] {
        assert!(
            matches!(client.call(create(key,value)).unwrap(),ResponseBody::Error{code:ErrorCode::InvalidRequest,message} if !message.contains("never-log"))
        );
    }
    assert!(client.list_sessions().unwrap().is_empty());
    let marker = format!("private-{}-α=β\n{}", std::process::id(), "x".repeat(24000));
    let ResponseBody::Created { info } = client.call(create("DEMO_KEY", &marker)).unwrap() else {
        panic!("creation failed")
    };
    let meta = poimen_daemon::read_meta(&poimen_daemon::session_dir(&runtime, info.id)).unwrap();
    for pid in [meta.holder_pid, meta.child_pid] {
        let argv = Command::new("ps")
            .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        assert!(argv.status.success());
        assert!(!String::from_utf8_lossy(&argv.stdout).contains("private-"));
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while fs::read_to_string(runtime.join("received")).as_deref().ok() != Some(marker.as_str()) {
        assert!(Instant::now() < deadline, "missing PTY environment");
        thread::sleep(Duration::from_millis(10));
    }
    client.stop_session(info.id).unwrap();
    drop(daemon);
    fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn daemon_reaps_finished_holders_while_remaining_available() {
    use poimen_sdk::PoimenClient;
    let runtime = temp_dir("reap");
    let daemon = start_daemon(&runtime, &std::env::var("PATH").unwrap());
    let mut client = PoimenClient::connect(&runtime.join("daemon.sock")).unwrap();
    let mut pids = Vec::new();
    for _ in 0..4 {
        let session = client
            .create_session(
                "/bin/sh",
                vec!["-c".into(), "exec sleep 30".into()],
                None,
                None,
                None,
                None,
            )
            .unwrap();
        pids.push(
            poimen_daemon::read_meta(&poimen_daemon::session_dir(&runtime, session.id))
                .unwrap()
                .holder_pid,
        );
        client.stop_session(session.id).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        // A zombie still has a start time.
        let left = pids
            .iter()
            .filter(|pid| poimen_local::process_birth(**pid).is_ok())
            .count();
        if left == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{left} unreaped holders out of 4"
        );
        thread::sleep(Duration::from_millis(40));
    }
    assert!(client.list_sessions().is_ok());
    drop(daemon);
    fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn concurrent_creates_reserve_once_wait_and_reuse_released_capacity() {
    use poimen_protocol::{ErrorCode, RequestBody, ResponseBody};
    use poimen_sdk::PoimenClient;
    let runtime = temp_dir("admission");
    let daemon = daemon_with_budget(&runtime, "/usr/bin:/bin", Some(256));
    let connect = || PoimenClient::connect(&runtime.join("daemon.sock")).unwrap();
    let create = || RequestBody::Create {
        program: "/bin/sleep".into(),
        args: vec!["30".into()],
        cwd: None,
        workspace: None,
        tab: None,
        request_id: None,
        extra_env: Default::default(),
    };
    let start = std::sync::Barrier::new(2);
    let launch = || {
        let mut client = connect();
        start.wait();
        client.call(create()).unwrap()
    };
    let replies = thread::scope(|scope| {
        let first = scope.spawn(launch);
        [launch(), first.join().unwrap()]
    });
    let mut client = connect();
    let mut winner = None;
    let mut waiting = 0;
    for reply in replies {
        match reply {
            ResponseBody::Created { info } => assert!(winner.replace(info.id).is_none()),
            ResponseBody::Error {
                code: ErrorCode::ResourceCapacity,
                message,
            } if message.contains("resource_capacity") => waiting += 1,
            body => panic!("unexpected admission {body:?}"),
        }
    }
    assert_eq!(waiting, 1);
    assert_eq!(client.list_sessions().unwrap().len(), 1);
    client.stop_session(winner.unwrap()).unwrap();
    let ResponseBody::Created { info } = client.call(create()).unwrap() else {
        panic!("capacity not released")
    };
    assert_eq!(info.id.to_string(), "s2");
    client.stop_session(info.id).unwrap();
    drop(daemon);
    fs::remove_dir_all(runtime).unwrap();
}

#[test]
fn cli_and_80_column_tui_control_the_same_pty_across_crashes() {
    let root = temp_dir("parity");
    let runtime = root.join("run");
    let path = "/usr/bin:/bin";
    let mut first = start_daemon(&runtime, path);
    let cli = |args: &[&str]| {
        let output = run_poimen(&runtime, &root, &root, path, args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let request = [
        "start",
        "--request-id",
        "parity",
        "--",
        "/bin/sh",
        "-c",
        "echo parity-ready; exec /bin/sh",
    ];
    let created = cli(&request);
    assert!(created.starts_with("s1 "));
    let dir = runtime.join("sessions/s1");
    let identity = poimen_daemon::read_meta(&dir).unwrap();
    let pid = identity.child_pid.to_string();
    let check_cli = || {
        assert!(cli(&["list"]).contains(&pid));
        let info = cli(&["inspect", "s1"]);
        assert!(info.contains(&format!("holder_pid: {}", identity.holder_pid)));
        assert!(info.contains(&format!("child_pid: {pid}")));
        assert!(info.contains("state: running"));
        assert!(info.contains("cleanup_capability: "));
        assert!(
            info.contains("memory_source: rss") || info.contains("memory_source: cgroup_v2"),
            "{info}"
        );
        assert!(info.lines().any(|l| {
            l.strip_prefix("memory_bytes: ")
                .and_then(|n| n.parse::<u64>().ok())
                .is_some_and(|n| n > 0)
        }));
        let view: Value = serde_json::from_str(&cli(&["pane", "read", "w1:p1"])).unwrap();
        assert_eq!(view["session"], "s1");
        assert!(view["text"].as_str().unwrap().contains("parity-ready"));
    };
    check_cli();
    let open_tui = |lose_client: bool| {
        let args = vec![
            "-u".into(),
            "POIMEN_RUNTIME_DIR".into(),
            "-u".into(),
            "POIMEN_SOCKET".into(),
            format!("XDG_CONFIG_HOME={}", root.display()),
            format!("HOME={}", root.display()),
            format!("PATH={path}"),
            "SHELL=/bin/sh".into(),
            BIN.into(),
            "--runtime-dir".into(),
            runtime.display().to_string(),
            "tui".into(),
            "--ascii".into(),
        ];
        let (mut tui, mut reader, mut writer) = poimen_holder::pty::Pty::spawn(
            "/usr/bin/env",
            &args,
            Some(&root),
            poimen_holder::pty::Size { rows: 24, cols: 80 },
        )
        .unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut screen = MiniVtScreen::new(24, 80);
        let mut expect = |needle: &str| wait_screen_contains(&rx, &mut screen, needle);
        let mut send = |keys: &[u8]| {
            writer.write_all(keys).unwrap();
            writer.flush().unwrap();
        };
        expect("parity-ready");
        expect("Ctrl-b:");
        expect("[d detach]");
        send(&[0x1c]);
        expect("NAV:");
        send(b"T");
        expect("Tasks / lowmem");
        expect("[Focus] [Stop]");
        expect(&pid);
        expect("MiB");
        if lose_client {
            send(b"\r");
            expect("PTY");
            send(b"printf 'from-%s\\n' tui\r");
            expect("from-tui");
            tui.kill().unwrap();
        } else {
            send(b"x");
            expect("closed s1");
            send(&[b'q', 0x02, b'd']);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while tui.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "TUI did not exit (lost client = {lose_client})"
            );
            thread::sleep(Duration::from_millis(20));
        }
    };
    open_tui(true);
    check_cli();
    first.child.kill().unwrap();
    first.child.wait().unwrap();
    let second = start_daemon(&runtime, path);
    assert_eq!(cli(&request), created);
    check_cli();
    assert!(cli(&["pane", "read", "w1:p1"]).contains("from-tui"));
    open_tui(false);
    assert!(cli(&["inspect", "s1"]).contains("state: terminated"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !poimen_local::process_gone(identity.child_pid)
        || !poimen_local::process_gone(identity.holder_pid)
    {
        assert!(Instant::now() < deadline, "session survived stop");
        thread::sleep(Duration::from_millis(20));
    }
    drop(second);
    drop(first);
    fs::remove_dir_all(root).unwrap();
}

fn ascii_tui(
    root: &Path,
    runtime: &Path,
    path: &str,
) -> (
    poimen_holder::pty::Pty,
    mpsc::Receiver<Vec<u8>>,
    poimen_holder::pty::Input,
) {
    let args = vec![
        "-u".into(),
        "POIMEN_RUNTIME_DIR".into(),
        "-u".into(),
        "POIMEN_SOCKET".into(),
        format!("XDG_CONFIG_HOME={}", root.display()),
        format!("HOME={}", root.display()),
        format!("PATH={path}"),
        "SHELL=/bin/sh".into(),
        BIN.into(),
        "--runtime-dir".into(),
        runtime.display().to_string(),
        "tui".into(),
        "--ascii".into(),
    ];
    let (tui, mut reader, writer) = poimen_holder::pty::Pty::spawn(
        "/usr/bin/env",
        &args,
        Some(root),
        poimen_holder::pty::Size { rows: 24, cols: 80 },
    )
    .unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    (tui, rx, writer)
}

#[test]
fn empty_tab_and_modal_mouse_routing_at_80x24() {
    let root = temp_dir("empty-tab");
    let runtime = root.join("run");
    let path = "/usr/bin:/bin";
    let first = start_daemon(&runtime, path);
    let cli = |args: &[&str]| {
        let out = run_poimen(&runtime, &root, &root, path, args);
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    for _ in 0..2 {
        cli(&["workspace", "new"]);
    }
    cli(&["tab", "new", "--workspace", "w1"]);
    cli(&["tab", "new", "--workspace", "w2"]);
    cli(&["tab", "rename", "w2:t2", "Later"]);
    drop(first);
    let daemon = start_daemon(&runtime, path);
    cli(&["start", "--tab", "w1:t1", "--", "/bin/sh"]);
    write_private(
        &root.join("poimen/config.toml"),
        "schema_version = 1\n[tui]\nmouse = true\nshow_tab_bar = true\n",
    );
    let (mut tui, rx, mut writer) = ascii_tui(&root, &runtime, path);
    let mut screen = MiniVtScreen::new(24, 80);
    let mut send = |keys: &[u8]| {
        writer.write_all(keys).unwrap();
        writer.flush().unwrap();
    };
    wait_screen_contains(&rx, &mut screen, "Later t2 (0)");
    let new_ws = screen.text().lines().nth(1).unwrap().find("[+WS]").unwrap() + 2;
    send(b"\x1cS");
    wait_screen_contains(&rx, &mut screen, "j/k  1/");
    let count: usize = screen
        .text()
        .split("Skills (")
        .nth(1)
        .unwrap()
        .split(')')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(count > 16);
    // A click on a visible but inactive background button must not create w3.
    send(format!("\x1b[<0;{new_ws};2M\x1b[<0;{new_ws};2m").as_bytes());
    send(b"\x1b[<65;10;12M");
    wait_screen_contains(&rx, &mut screen, "j/k  2/");
    send(&vec![b'j'; count - 2]);
    wait_screen_contains(&rx, &mut screen, &format!("{count}/{count}"));
    let ws: Value = serde_json::from_str(&cli(&["workspace", "list"])).unwrap();
    assert_eq!(ws["workspaces"].as_array().unwrap().len(), 2);
    // Select the last visible row by mouse and verify the actual changed
    // skill, not just its highlight. All configuration is under this test root.
    let text = screen.text();
    let (y, line) = text
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("> ["))
        .unwrap();
    let skill = line
        .split(']')
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    send(format!("\x1b[<0;14;{}M", y + 1).as_bytes());
    wait_screen_contains(&rx, &mut screen, &format!("skill {skill:?}"));
    send(b"q\x1cjjjj\r");
    wait_screen_contains(&rx, &mut screen, "opened s2 in w2:t2");
    assert!(screen.text().lines().next().unwrap_or("").contains("Later"));
    let tabs: Value = serde_json::from_str(&cli(&["tab", "list", "--workspace", "w2"])).unwrap();
    assert_eq!(tabs["tabs"][0]["panes"][0], "w2:p2");
    send(b"\x02d");
    let end = Instant::now() + Duration::from_secs(5);
    while tui.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(20));
    }
    cli(&["stop", "s1"]);
    cli(&["stop", "s2"]);
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rename_and_close_from_the_explorer_at_80x24() {
    let root = temp_dir("workspace-mouse");
    let runtime = root.join("run");
    let path = "/usr/bin:/bin";
    let daemon = start_daemon(&runtime, path);
    let cli = |args: &[&str]| {
        let out = run_poimen(&runtime, &root, &root, path, args);
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    cli(&["workspace", "new"]);
    cli(&["tab", "new", "--workspace", "w1"]);
    cli(&["tab", "new", "--workspace", "w1"]);
    cli(&["start", "--tab", "w1:t1", "--", "/bin/sh"]);
    write_private(
        &root.join("poimen/config.toml"),
        "schema_version = 1\n[tui]\nmouse = true\nshow_tab_bar = true\n",
    );
    let (mut tui, rx, mut writer) = ascii_tui(&root, &runtime, path);
    let mut screen = MiniVtScreen::new(24, 80);
    let mut send = |keys: &[u8]| {
        writer.write_all(keys).unwrap();
        writer.flush().unwrap();
    };
    let click = |screen: &MiniVtScreen, line: &str, item: &str, button: u8| {
        let text = screen.text();
        let (y, row) = text
            .lines()
            .enumerate()
            .find(|(_, row)| row.contains(line) && row.contains(item))
            .unwrap_or_else(|| panic!("missing {item} on {line} in {text}"));
        let x = row.find(item).unwrap() + 2;
        let y = y + 1;
        format!("\x1b[<{button};{x};{y}M\x1b[<{button};{x};{y}m")
    };
    wait_screen_contains(&rx, &mut screen, "t2 (0)");
    // Choosing Close in Actions opens the review dialog. Enter there cancels.
    send(b"\x02 ");
    wait_screen_contains(&rx, &mut screen, "Search actions");
    send(b"cerrar pestana\r");
    wait_screen_contains(&rx, &mut screen, "Close tab w1:t1?");
    send(b"\r");
    send(click(&screen, "[Rename tab]", "[Rename tab]", 0).as_bytes());
    wait_screen_contains(&rx, &mut screen, "[Enter Save]");
    send(b"Build");
    send(click(&screen, "[Enter Save]", "[Enter Save]", 0).as_bytes());
    wait_screen_contains(&rx, &mut screen, "Build t1");
    // Right-clicking an empty tab must not start a shell or rename the active tab.
    send(click(&screen, "t2 (0)", "t2", 2).as_bytes());
    wait_screen_contains(&rx, &mut screen, "Rename tab w1:t2");
    send(b"Build\r");
    wait_screen_contains(&rx, &mut screen, "already uses that name");
    send(b"\x15Later\r");
    wait_screen_contains(&rx, &mut screen, "Later t2 (0)");
    let tabs: Value = serde_json::from_str(&cli(&["tab", "list", "--workspace", "w1"])).unwrap();
    assert_eq!(tabs["tabs"][0]["name"], "Build");
    assert_eq!(tabs["tabs"][1]["name"], "Later");
    send(click(&screen, "Later t2", "[x]", 0).as_bytes());
    wait_screen_contains(&rx, &mut screen, "[y Close]");
    send(click(&screen, "[y Close]", "[y Close]", 0).as_bytes());
    wait_screen_contains(&rx, &mut screen, "closed tab w1:t2");
    send(click(&screen, "w1 (1t/1p)", "w1", 2).as_bytes());
    wait_screen_contains(&rx, &mut screen, "Rename workspace w1");
    send(b"Project\r");
    wait_screen_contains(&rx, &mut screen, "Project w1");
    let ws: Value = serde_json::from_str(&cli(&["workspace", "list"])).unwrap();
    assert_eq!(ws["workspaces"][0]["name"], "Project");
    assert_eq!(ws["workspaces"][0]["tabs"], serde_json::json!(["w1:t1"]));
    send(click(&screen, "Project w1", "[x]", 0).as_bytes());
    wait_screen_contains(&rx, &mut screen, "Stop 1 running session");
    send(b"y");
    wait_screen_contains(&rx, &mut screen, "closed workspace w1");
    let ws: Value = serde_json::from_str(&cli(&["workspace", "list"])).unwrap();
    assert_eq!(ws["workspaces"], serde_json::json!([]));
    send(b"q");
    let end = Instant::now() + Duration::from_secs(5);
    while tui.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(20));
    }
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rename_selection_and_live_process_marks_at_80x24() {
    let root = temp_dir("rename");
    let runtime = root.join("run");
    let path = "/usr/bin:/bin";
    let daemon = start_daemon(&runtime, path);
    let cli = |args: &[&str]| {
        let out = run_poimen(&runtime, &root, &root, path, args);
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    cli(&["workspace", "new"]);
    for _ in 0..3 {
        cli(&["tab", "new", "--workspace", "w1"]);
    }
    cli(&[
        "start",
        "--tab",
        "w1:t1",
        "--",
        "/usr/bin/python3",
        "-I",
        "-c",
        "import time; time.sleep(120)",
    ]);
    cli(&[
        "agent",
        "start",
        "--name",
        "dev",
        "--workspace",
        "w1",
        "--tab",
        "w1:t2",
        "--provider",
        "codex",
        "--",
        "/bin/sh",
    ]);
    let (mut tui, rx, mut writer) = ascii_tui(&root, &runtime, path);
    let mut screen = MiniVtScreen::new(24, 80);
    let mut send = |keys: &[u8]| {
        writer.write_all(keys).unwrap();
        writer.flush().unwrap();
    };
    wait_screen_contains(&rx, &mut screen, "[Py] w1:p1");
    wait_screen_contains(&rx, &mut screen, "[Cx] dev");
    // F2 on a different pane must leave the live Python terminal focused.
    send(b"\x1cjjjj\x1bOQ");
    wait_screen_contains(&rx, &mut screen, ":rename w1:p2 ");
    send(b"Review\r");
    wait_screen_contains(&rx, &mut screen, "[Cx] Review");
    assert!(screen.text().contains("[Py] w1:p1"));
    let panes: Value = serde_json::from_str(&cli(&["pane", "list"])).unwrap();
    let name = |id: &str| {
        panes["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["pane"] == id)
            .unwrap()["name"]
            .clone()
    };
    assert_eq!(name("w1:p2"), "Review");
    assert!(name("w1:p1").is_null());
    let agents: Value = serde_json::from_str(&cli(&["agent", "list"])).unwrap();
    assert_eq!(agents["agents"][0]["name"], "dev");
    send(b" rr");
    wait_screen_contains(&rx, &mut screen, ":rename w1:p2 Review");
    send(b"\x15\r");
    wait_screen_contains(&rx, &mut screen, "[Cx] dev");
    send(b"j rr");
    wait_screen_contains(&rx, &mut screen, ":rename w1:t3 ");
    send(b"Later\r");
    wait_screen_contains(&rx, &mut screen, "Later t3 (0)");
    send(b"j\x1bOQ");
    wait_screen_contains(&rx, &mut screen, ":rename w1 ");
    send(b"Product\r");
    wait_screen_contains(&rx, &mut screen, "Product w1");
    send(b"q");
    let end = Instant::now() + Duration::from_secs(5);
    while tui.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(20));
    }
    cli(&["stop", "s1"]);
    cli(&["stop", "s2"]);
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")] // macOS names a script after its interpreter.
#[test]
fn process_names_from_live_ptys_reach_the_explorer() {
    let root = temp_dir("marks");
    let runtime = root.join("run");
    let path = "/usr/bin:/bin";
    let daemon = start_daemon(&runtime, path);
    let cli = |args: &[&str]| {
        let out = run_poimen(&runtime, &root, &root, path, args);
        assert!(out.status.success(), "{args:?} {out:?}");
    };
    cli(&["workspace", "new"]);
    cli(&["tab", "new", "--workspace", "w1"]);
    // Linux sets comm from the executable name. Use three local processes so
    // this exercises /proc discovery without requiring any provider account.
    for name in ["claude", "cargo", "go"] {
        let exe = root.join(name);
        write_private(&exe, "#!/bin/sh\nread -r line\n");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        cli(&["start", "--tab", "w1:t1", "--", exe.to_str().unwrap()]);
    }
    let (mut tui, rx, mut writer) = ascii_tui(&root, &runtime, path);
    let mut screen = MiniVtScreen::new(24, 80);
    for marker in ["[Cl] w1:p1", "[Rs] w1:p2", "[Go] w1:p3"] {
        wait_screen_contains(&rx, &mut screen, marker);
    }
    writer.write_all(b"\x02d").unwrap();
    writer.flush().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while tui.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(20));
    }
    for id in ["s1", "s2", "s3"] {
        cli(&["stop", id]);
    }
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn start_keeps_runtime_dir_arguments_after_the_program() {
    let root = temp_dir("argv");
    let runtime = root.join("run");
    let path = "/usr/bin:/bin";
    let daemon = start_daemon(&runtime, path);
    let other = root.join("other");
    // Select the real daemon after `start`. Everything after the executable
    // belongs to the child, including a literal trailing --runtime-dir.
    for (i, separator) in [false, true].into_iter().enumerate() {
        let marker = root.join(format!("received-{i}"));
        let mut args = vec![
            "start",
            "--cwd",
            root.to_str().unwrap(),
            "--runtime-dir",
            runtime.to_str().unwrap(),
        ];
        if separator {
            args.push("--");
        }
        args.extend([
            "/bin/sh",
            "-c",
            r#"printf '%s\n' "$@" > "$0""#,
            marker.to_str().unwrap(),
            "--runtime-dir",
            "child-dir",
            "--runtime-dir",
        ]);
        let out = run_poimen(&other, &root, &root, path, &args);
        assert!(out.status.success(), "{out:?}");
        let deadline = Instant::now() + Duration::from_secs(3);
        while fs::read_to_string(&marker).unwrap_or_default()
            != "--runtime-dir\nchild-dir\n--runtime-dir\n"
        {
            assert!(
                Instant::now() < deadline,
                "wrong child arguments: {:?}",
                fs::read_to_string(&marker)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn tui_aborts_role_and_pattern_if_worktree_creation_fails() {
    let root = temp_dir("blocked-tree");
    let runtime = root.join("run");
    let repo = root.join("repo");
    init_git_repo(&repo);
    fs::write(root.join("_worktrees"), "keep this file").unwrap();
    write_private(
        &repo.join("poimen/config.toml"),
        r#"schema_version = 1
[patterns.blocked]
description = "Stop before launching a dependent role"
steps = [{role = "coder"}, {role = "reviewer"}]
[patterns.partial]
description = "Keep the first agent"
steps = [{role = "reviewer"}, {role = "coder"}, {role = "docs"}]
"#,
    );
    let path = "/usr/bin:/bin";
    let daemon = start_daemon(&runtime, path);
    let (mut tui, rx, mut writer) = ascii_tui(&repo, &runtime, path);
    let mut screen = MiniVtScreen::new(24, 80);
    wait_screen_contains(&rx, &mut screen, "Workspaces");
    let list = |kind: &str| parse_json(&run_poimen(&runtime, &repo, &repo, path, &[kind, "list"]));
    let before = list("tab");
    for (command, expected) in [
        (b"\x1c:spawn coder\r".as_slice(), "worktree failed"),
        (b"\x1c:pattern run blocked\r".as_slice(), "stopped at coder"),
    ] {
        writer.write_all(command).unwrap();
        writer.flush().unwrap();
        wait_screen_contains(&rx, &mut screen, expected);
        assert_eq!(list("tab"), before);
        assert!(list("agent")["agents"].as_array().unwrap().is_empty());
    }
    writer.write_all(b"\x1c:pattern run partial\r").unwrap();
    writer.flush().unwrap();
    wait_screen_contains(&rx, &mut screen, "stopped at coder (1 started)");
    let agents = list("agent");
    assert_eq!(agents["agents"].as_array().unwrap().len(), 1);
    assert_eq!(agents["agents"][0]["role"], "reviewer");
    assert_eq!(
        fs::read_to_string(root.join("_worktrees")).unwrap(),
        "keep this file"
    );
    writer.write_all(b"\x02d").unwrap();
    writer.flush().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while tui.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(20));
    }
    run_poimen(&runtime, &repo, &repo, path, &["stop", "s1"]);
    run_poimen(&runtime, &repo, &repo, path, &["stop", "s2"]);
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn spawn_reports_a_git_failure_before_creating_an_agent_tab() {
    let root = temp_dir("unborn");
    let runtime = root.join("run");
    let repo = root.join("repo");
    let path = "/usr/bin:/bin";
    assert!(
        Command::new("git")
            .arg("init")
            .arg(&repo)
            .output()
            .unwrap()
            .status
            .success()
    );
    let daemon = start_daemon(&runtime, path);
    let args = ["spawn", "coder", "--command", "/bin/sh"];
    for bin_path in [path, "/nonexistent"] {
        let out = run_poimen(&runtime, &root, &repo, bin_path, &args);
        assert!(!out.status.success());
        let failure: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(failure["error"]["code"], "worktree_failed");
        let tabs = parse_json(&run_poimen(&runtime, &root, &repo, path, &["tab", "list"]));
        assert!(tabs["tabs"].as_array().unwrap().is_empty());
    }
    let mut args = args.to_vec();
    args.push("--no-worktree");
    let out = run_poimen(&runtime, &root, &repo, path, &args);
    assert!(out.status.success(), "{out:?}");
    let launched = parse_json(&out);
    assert!(launched["worktree"].is_null());
    assert_eq!(launched["cwd"], repo.to_str().unwrap());
    run_poimen(
        &runtime,
        &root,
        &repo,
        path,
        &["stop", launched["session"].as_str().unwrap()],
    );
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn project_role_edits_preserve_user_instructions_and_reject_partial_imports() {
    let root = temp_dir("role-file");
    let runtime = root.join("run");
    let repo = root.join("project");
    let project = repo.join(".poimen/config.toml");
    write_private(
        &project,
        "schema_version = 1\n[roles.coder]\nskills = ['debug']\n",
    );
    write_private(
        &root.join("poimen/init.lua"),
        r#"return {roles={coder={prompt="private instructions"}}}"#,
    );
    let cli = |args: &[&str]| run_poimen(&runtime, &root, &repo, "/usr/bin:/bin", args);
    let out = cli(&["role", "add-skill", "coder", "write-tests", "--project"]);
    assert!(out.status.success(), "{out:?}");
    let saved = fs::read_to_string(&project).unwrap();
    assert!(saved.contains("write-tests") && saved.contains("debug"));
    assert!(
        !saved.contains("prompt")
            && !saved.contains("private instructions")
            && !saved.contains("worktree")
    );
    let file = root.join("team.toml");
    write_private(
        &file,
        "schema_version=1\n[roles.aaa]\nvendor='simulator'\n[roles.coder]\nworktree=false\n",
    );
    for args in [
        vec!["role", "import", file.to_str().unwrap(), "--project"],
        vec![
            "role",
            "create",
            "coder",
            "--worktree",
            "--prompt",
            "new",
            "--project",
        ],
    ] {
        let out = cli(&args);
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("roles.coder."),
            "{out:?}"
        );
        assert_eq!(fs::read_to_string(&project).unwrap(), saved);
    }
    let out = cli(&[
        "role",
        "create",
        "local",
        "--vendor",
        "simulator",
        "--prompt",
        "test",
        "--project",
    ]);
    assert!(out.status.success(), "{out:?}");
    assert!(cli(&["config", "check"]).status.success());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn catalog_review_in_an_80_column_terminal_never_launches_an_agent() {
    let root = temp_dir("catalog");
    let runtime = root.join("run");
    let path = "/usr/bin:/bin";
    let daemon = start_daemon(&runtime, path);
    let (mut tui, rx, mut writer) = ascii_tui(&root, &runtime, path);
    let mut screen = MiniVtScreen::new(24, 80);
    wait_screen_contains(&rx, &mut screen, "Workspaces");
    let mut send = |keys: &[u8]| {
        writer.write_all(keys).unwrap();
        writer.flush().unwrap();
    };
    let command = b"\x1c:catalog copy pattern tests-first tests-first --project\r";
    let target = root.join(".poimen/patterns/tests-first.toml");
    send(command);
    wait_screen_contains(&rx, &mut screen, "project > built-in");
    assert!(screen.text().contains("y save"));
    assert!(!target.exists());
    send(b"\x1b");
    wait_screen_contains(&rx, &mut screen, "Workspaces");
    assert!(!target.exists());
    send(command);
    wait_screen_contains(&rx, &mut screen, "Coordinator  plan");
    send(b"y");
    wait_screen_contains(&rx, &mut screen, "Catalog saved");
    assert!(target.is_file());
    send(b"\x1c:catalog assign tests-first green docs --project\r");
    wait_screen_contains(&rx, &mut screen, "green  docs");
    send(b"y");
    let end = Instant::now() + Duration::from_secs(5);
    while !fs::read_to_string(&target).unwrap().contains("\"docs\"") {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(20));
    }
    let agents = parse_json(&run_poimen(
        &runtime,
        &root,
        &root,
        path,
        &["agent", "list"],
    ));
    assert!(agents["agents"].as_array().unwrap().is_empty());
    send(b"\x02d");
    while tui.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(20));
    }
    run_poimen(&runtime, &root, &root, path, &["stop", "s1"]);
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn work_survives_detach_and_answers_on_an_80_column_terminal() {
    let root = temp_dir("op");
    let runtime = root.join("run");
    let path = format!("{}:/usr/bin:/bin", root.display());
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/work");
    fs::copy(fixture.join("operator.py"), root.join("claude")).unwrap();
    fs::set_permissions(root.join("claude"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::copy(fixture.join("prompt.toml"), root.join("prompt.toml")).unwrap();
    write_private(
        &root.join("poimen/config.toml"),
        "schema_version=1\n[roles.brain]\nvendor='claude'\nfallback=[]\n",
    );
    let child = Command::new(BIN)
        .args(["--runtime-dir", runtime.to_str().unwrap(), "daemon"])
        .env_clear()
        .env("TEST_BINARY", BIN)
        .env("PATH", &path)
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", &root)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("POIMEN_MEMORY_BUDGET_MIB", "2048")
        .spawn()
        .unwrap();
    let daemon = DaemonGuard {
        child,
        runtime: runtime.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    while UnixStream::connect(runtime.join("daemon.sock")).is_err() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    let cli = |args: &[&str]| {
        let out = run_poimen(&runtime, &root, &root, &path, args);
        assert!(out.status.success(), "{args:?} {out:?}");
        parse_json(&out)
    };
    cli(&["workspace", "new"]);
    let shell = run_poimen(
        &runtime,
        &root,
        &root,
        &path,
        &["start", "--workspace", "w1", "--", "/bin/sh"],
    );
    assert!(shell.status.success(), "{shell:?}");
    let id = cli(&[
        "work",
        "submit",
        "prompt.toml",
        "--workspace",
        "w1",
        "--revision",
        "abc",
        "--",
        "Compare times",
    ]);
    let uid = id["uid"].as_str().unwrap();
    let pending = cli(&["work", "wait", "w1", uid, "--timeout-ms", "8000"]);
    assert_eq!(
        pending["pending"].as_array().unwrap().len(),
        1,
        "{pending:?}"
    );
    let question = &pending["pending"][0];
    for respond in [false, true] {
        let (mut tui, rx, mut writer) = ascii_tui(&root, &runtime, &path);
        let mut screen = MiniVtScreen::new(24, 80);
        let mut send = |keys: &[u8]| {
            writer.write_all(keys).unwrap();
            writer.flush().unwrap();
        };
        wait_screen_contains(&rx, &mut screen, "Workspaces");
        send(b"\x1c:work w1\r");
        wait_screen_contains(&rx, &mut screen, "Which baseline?");
        assert!(screen.text().contains("Compare times"));
        assert_eq!(&cli(&["work", "show", "w1", uid])["pending"][0], question);
        if respond {
            send(b"a");
            wait_screen_contains(&rx, &mut screen, "Answer >");
            send(b"Series A\r");
            wait_screen_contains(&rx, &mut screen, "Answer saved");
            wait_screen_contains(&rx, &mut screen, "done  completed");
            send(b"jjj\r");
            wait_screen_contains(&rx, &mut screen, "Series A");
            wait_screen_contains(&rx, &mut screen, "SHA-256");
            send(b"\x1b");
            wait_screen_contains(&rx, &mut screen, "done  completed");
            send(b"q\x1c:work submit prompt.toml abc Another comparison\r");
            wait_screen_contains(&rx, &mut screen, "Start flow?");
            assert_eq!(
                cli(&["work", "list", "w1"])["runs"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            send(b"y");
            wait_screen_contains(&rx, &mut screen, "Which baseline?");
            let list = cli(&["work", "list", "w1"]);
            assert_eq!(list["runs"][0]["goal"], "Another comparison");
            send(b"x");
            wait_screen_contains(&rx, &mut screen, "y confirm");
            send(b"y");
            wait_screen_contains(&rx, &mut screen, "cancelled  cancelled");
        }
        send(b"q\x02d");
        let until = Instant::now() + Duration::from_secs(5);
        while tui.try_wait().unwrap().is_none() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(20));
        }
    }
    let output = cli(&["work", "result", "w1", uid, "decide"]);
    let value: Value = serde_json::from_str(output["payload"].as_str().unwrap()).unwrap();
    assert_eq!(value["baseline"], "Series A");
    assert_eq!(cli(&["pattern", "output", "w1", uid, "decide"]), output);
    assert_eq!(
        cli(&["work", "list", "w1"])["runs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    run_poimen(&runtime, &root, &root, &path, &["stop", "s1"]);
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_plugin_is_approved_in_an_80_column_terminal_and_its_notice_is_shown() {
    let root = temp_dir("plugins-tui");
    let runtime = root.join("run");
    let path = "/usr/bin:/bin";
    fs::create_dir_all(&runtime).unwrap();
    let manifest = "id = \"aviso\"\nversion = \"1.0.0\"\napi = 1\nentry = \"main.lua\"\n\
                    permissions = [\"sessions.read\", \"ui.notify\"]\n";
    let code = include_str!("../../../tests/fixtures/plugins/aviso/main.lua");
    write_private(&root.join("poimen/plugins/aviso/plugin.toml"), manifest);
    write_private(&root.join("poimen/plugins/aviso/main.lua"), code);
    // This daemon must read this configuration, not that of whoever runs the tests.
    let child = Command::new(BIN)
        .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
        .env_clear()
        .env("PATH", path)
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", &root)
        .env("XDG_STATE_HOME", root.join("state"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let daemon = DaemonGuard {
        child,
        runtime: runtime.clone(),
    };
    let end = Instant::now() + Duration::from_secs(5);
    while UnixStream::connect(runtime.join("daemon.sock")).is_err() {
        assert!(Instant::now() < end, "the daemon did not start");
        thread::sleep(Duration::from_millis(20));
    }
    let cli = |args: &[&str]| {
        let out = run_poimen(&runtime, &root, &root, path, args);
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    cli(&["workspace", "new"]);
    let shell = ["start", "--workspace", "w1", "--", "/bin/sh", "-c"];
    cli(&[&shell[..], &["exec sleep 60"]].concat());

    let (mut tui, rx, mut writer) = ascii_tui(&root, &runtime, path);
    let mut screen = MiniVtScreen::new(24, 80);
    let mut send = |keys: &[u8]| {
        writer.write_all(keys).unwrap();
        writer.flush().unwrap();
    };
    wait_screen_contains(&rx, &mut screen, "Ctrl-b:");
    send(b"\x1c:plugins\r");
    wait_screen_contains(&rx, &mut screen, "Plugins (1)");
    wait_screen_contains(&rx, &mut screen, "sessions.read,ui.notify");
    send(b"y"); // nothing was asked yet
    send(b"e");
    wait_screen_contains(&rx, &mut screen, "Approve this version and start it?");
    assert!(screen.text().contains("know when a session ends"));
    assert!(cli(&["plugin", "list"]).contains("aviso  off"));
    send(b"y");
    wait_screen_contains(&rx, &mut screen, "aviso: approved");
    assert!(cli(&["plugin", "list"]).contains("aviso  running"));
    send(b"\x1b");

    cli(&[&shell[..], &["exit 0"]].concat());
    wait_screen_contains(&rx, &mut screen, "[aviso s2] ");

    send(b"\x1c:plugins\r");
    wait_screen_contains(&rx, &mut screen, "Plugins (1)");
    send(b"d");
    wait_screen_contains(&rx, &mut screen, "aviso: stopped, not approved");
    assert!(cli(&["plugin", "list"]).contains("aviso  off"));
    send(b"\x1b");
    thread::sleep(Duration::from_millis(200));
    send(b"\x02d");
    let end = Instant::now() + Duration::from_secs(5);
    while tui.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "the TUI did not leave");
        thread::sleep(Duration::from_millis(20));
    }
    cli(&["stop", "s1"]);
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

/// #474: `poimen spawn` runs each agent with the account it resolved, and
/// only that process gets the profile.
#[test]
fn spawn_runs_each_agent_with_its_resolved_account() {
    let root = temp_dir("spawn-accounts");
    let runtime = root.join("run");
    let repo = root.join("repo");
    let xdg = root.join("xdg");
    fs::create_dir_all(&repo).unwrap();
    let path = "/usr/bin:/bin";
    let log = root.join("profiles.log");
    let agent = root.join("agent.sh");
    fs::write(
        &agent,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"${{CODEX_HOME:-none}}\" >> '{}'\nexec sleep 30\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o700)).unwrap();
    let mut accounts = String::from("schema_version = 1\n");
    for (id, provider, alias, default) in [
        ("id-x", "codex", "x", true),
        ("id-y", "codex", "y", false),
        ("id-z", "claude", "z", true),
    ] {
        let dir = root.join(format!("profile-{alias}"));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        accounts += &format!(
            "[[account]]\nid = {id:?}\nprovider = {provider:?}\nalias = {alias:?}\naccess = \"subscription\"\nprofile = {:?}\ndefault = {default}\n",
            dir.display().to_string()
        );
    }
    write_private(&xdg.join("poimen/accounts.toml"), &accounts);
    let daemon = start_daemon(&runtime, path);
    let script = agent.display().to_string();
    let spawn = |extra: &[&str]| {
        let mut args = vec!["spawn", "coder", "--command", &script, "--no-worktree"];
        args.extend_from_slice(extra);
        run_poimen(&runtime, &xdg, &repo, path, &args)
    };
    let lines = |n: usize| {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let text = fs::read_to_string(&log).unwrap_or_default();
            if text.lines().count() >= n {
                return text.lines().map(str::to_owned).collect::<Vec<_>>();
            }
            assert!(Instant::now() < end, "the agent did not start: {text:?}");
            thread::sleep(Duration::from_millis(20));
        }
    };
    let profile = |alias: &str| root.join(format!("profile-{alias}")).display().to_string();

    // The provider default, then an explicit account.
    let first = parse_json(&spawn(&[]));
    assert_eq!(first["account"]["alias"], "x");
    assert_eq!(lines(1)[0], profile("x"));
    let second = parse_json(&spawn(&["--account", "y"]));
    assert_eq!(second["account"]["id"], "id-y");
    assert_eq!(lines(2)[1], profile("y"));

    // The workspace preference wins over the default for new agents only.
    let ws = first["workspace"].as_str().unwrap();
    let pref = run_poimen(
        &runtime,
        &xdg,
        &repo,
        path,
        &["account", "default", "y", "--workspace", ws],
    );
    assert!(pref.status.success(), "{pref:?}");
    let third = parse_json(&spawn(&["--workspace", ws]));
    assert_eq!(third["account"]["alias"], "y");
    assert_eq!(lines(3)[2], profile("y"));

    // Another provider's account is refused before anything starts.
    let wrong = spawn(&["--account", "z"]);
    assert!(!wrong.status.success());
    let failure: Value = serde_json::from_slice(&wrong.stderr).unwrap();
    assert_eq!(failure["error"]["code"], "account_provider_mismatch");
    assert_eq!(lines(3).len(), 3);

    for s in [&first, &second, &third] {
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            path,
            &["stop", s["session"].as_str().unwrap()],
        );
    }
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn library_cli_and_sdk_reopen_and_restore_exact_sources() {
    let root = temp_dir("library");
    let runtime = root.join("run");
    let project = root.canonicalize().unwrap();
    let project_str = project.to_str().unwrap();
    let daemon = daemon_with_settings(&runtime, "/usr/bin:/bin", None, Some(&root));
    let cli = |args: &[&str]| {
        let out = run_poimen(&runtime, &root, &root, "/usr/bin:/bin", args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    cli(&["workspace", "new"]);
    let action = |args: &[&str]| {
        let mut cmd = vec!["library", "w1", "--project", project_str];
        cmd.extend_from_slice(args);
        cli(&cmd)
    };
    let json = |text: String| serde_json::from_str::<Value>(&text).unwrap();
    let name = "review";
    let path = root.join("flow.toml");
    let source = format!(
        "# {}\n{}",
        "✓".repeat(3000),
        include_str!("../../../tests/fixtures/flows/review.toml")
    );
    write_private(&path, &source);
    let personal = json(cli(&[
        "library",
        "w1",
        "--user",
        "save",
        name,
        path.to_str().unwrap(),
    ]));
    let entry = json(action(&["save", name, path.to_str().unwrap()]));
    assert_ne!(personal["id"], entry["id"]);
    assert_eq!(
        json(cli(&["pattern", "show", "@review"]))["pattern"]["tier"],
        "project"
    );
    let id = entry["id"].as_str().unwrap();
    let rev = entry["revision"].as_str().unwrap();
    assert_eq!(action(&["open", id, rev]), source);
    let copy = json(action(&["duplicate", id, rev, "copy"]));
    assert_ne!(copy["entry"]["id"], entry["id"]);
    let page = json(action(&["list", "reviewer", "--limit", "1"]));
    let cursor = &page["next"];
    let next = json(action(&[
        "list",
        "reviewer",
        "--limit",
        "1",
        "--cursor",
        &cursor["snapshot"].to_string(),
        cursor["after"].as_str().unwrap(),
    ]));
    assert_ne!(page["entries"][0]["id"], next["entries"][0]["id"]);
    let deleted = json(action(&["delete", id, rev]));
    assert!(!project.join(".poimen/patterns/review.toml").exists());
    assert_eq!(
        json(cli(&["pattern", "show", "@review"]))["pattern"]["tier"],
        "user"
    );
    let restored = json(action(&[
        "restore",
        id,
        deleted["entry"]["revision"].as_str().unwrap(),
        rev,
    ]));
    assert_eq!(restored["entry"]["id"], id);
    assert_eq!(action(&["open", id]), source);
    cli(&["pattern", "duplicate", "@review", "from-cli", "--project"]);
    assert_eq!(
        json(action(&["list", "from-cli"]))["entries"][0]["name"],
        "from-cli"
    );
    cli(&["pattern", "delete", "from-cli", "--project"]);
    assert_eq!(
        json(action(&["list", "from-cli", "--deleted"]))["entries"][0]["deleted"],
        true
    );
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}
