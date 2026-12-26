//! End-to-end test for `poimen agent coord fleet` across two real networked daemons with
//! `poimen-net`: an authenticated agent pane reads online fleet machines and local offered quotas
//! via `agent coord fleet`, while mutating `mesh quota` from inside the agent pane remains denied.
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

struct Sandbox(PathBuf);
impl Sandbox {
    fn new(label: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("poimen-coord-fleet-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        Self(dir)
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cmd(root: &Path) -> Command {
    assert!(
        Path::new(BIN).with_file_name("poimen-net").is_file(),
        "poimen-net must be built alongside poimen"
    );
    let mut c = Command::new(BIN);
    c.env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("HOME", root)
        .env_remove("POIMEN_RUNTIME_DIR");
    c
}

fn run(root: &Path, args: &[&str]) -> std::process::Output {
    let runtime = root.join("run");
    cmd(root)
        .args(["--runtime-dir", &runtime.display().to_string()])
        .args(args)
        .output()
        .unwrap()
}

fn enable_mesh(root: &Path) {
    let dir = root.join("config").join("poimen");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let file = dir.join("config.toml");
    fs::write(&file, "schema_version = 1\n[mesh]\nenabled = true\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

fn start_daemon(root: &Path) -> Daemon {
    let runtime = root.join("run");
    let child = cmd(root)
        .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let guard = Daemon(child);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !run(root, &["mesh", "members"]).status.success()
        && !run(root, &["mesh", "grants"]).status.success()
    {
        assert!(Instant::now() < deadline, "daemon did not start");
        thread::sleep(Duration::from_millis(50));
    }
    guard
}

#[test]
fn authenticated_agent_reads_live_fleet_and_quotas_without_gaining_mesh_admin() {
    let a = Sandbox::new("a");
    let b = Sandbox::new("b");
    enable_mesh(&a.0);
    enable_mesh(&b.0);
    let _da = start_daemon(&a.0);
    let _db = start_daemon(&b.0);

    let id_a = String::from_utf8(run(&a.0, &["mesh", "id"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    let id_b = String::from_utf8(run(&b.0, &["mesh", "id"]).stdout)
        .unwrap()
        .trim()
        .to_string();

    assert!(run(&a.0, &["mesh", "create", "agent-net"]).status.success());
    let inv = run(&a.0, &["mesh", "invite", &id_b]);
    assert!(
        inv.status.success(),
        "invite failed: {}",
        String::from_utf8_lossy(&inv.stderr)
    );
    let invite_token = String::from_utf8(inv.stdout).unwrap().trim().to_string();
    let joined = run(&b.0, &["mesh", "join", &invite_token]);
    assert!(
        joined.status.success(),
        "join failed: {}",
        String::from_utf8_lossy(&joined.stderr)
    );

    // Operator on A offers quota to B so `local_offered_quotas` is non-empty.
    let quota_out = run(&a.0, &["mesh", "quota", &id_b, "512", "2"]);
    assert!(
        quota_out.status.success(),
        "mesh quota failed: {}",
        String::from_utf8_lossy(&quota_out.stderr)
    );

    // Wait until A sees B online in `mesh fleet --json` (NDJSON: one JSON row per line).
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = run(&a.0, &["mesh", "fleet", "--json"]);
        let text = String::from_utf8_lossy(&out.stdout);
        if out.status.success()
            && text.lines().any(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .is_some_and(|r| r["id"] == id_b && r["state"] == "online")
            })
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "peer B did not come online; last fleet output: {text}"
        );
        thread::sleep(Duration::from_millis(200));
    }

    // Start an authenticated managed agent pane on A via `spawn` that runs BOTH `agent coord fleet`
    // (must succeed and report peer B + local offered quota) AND `mesh quota` (must be denied!).
    let fleet_out_path = a.0.join("fleet.json");
    let deny_rc_path = a.0.join("deny.rc");
    let probe_path = a.0.join("probe.sh");
    let runtime_a = a.0.join("run");
    let script = format!(
        "#!/bin/sh\n\"{BIN}\" --runtime-dir \"{}\" agent coord fleet > \"{}\" 2>&1\n\"{BIN}\" --runtime-dir \"{}\" mesh quota \"{id_b}\" 1024 4 > /dev/null 2>&1\necho $? > \"{}\"\nsleep 2\n",
        runtime_a.display(),
        fleet_out_path.display(),
        runtime_a.display(),
        deny_rc_path.display(),
    );
    fs::write(&probe_path, script).unwrap();
    fs::set_permissions(&probe_path, fs::Permissions::from_mode(0o700)).unwrap();

    let start_out = cmd(&a.0)
        .current_dir(&a.0)
        .args([
            "--runtime-dir",
            &runtime_a.display().to_string(),
            "spawn",
            "brain",
            "--vendor",
            "simulator",
            "--command",
            &probe_path.display().to_string(),
            "--name",
            "planner",
            "--no-worktree",
        ])
        .output()
        .unwrap();
    assert!(
        start_out.status.success(),
        "spawn failed: {}",
        String::from_utf8_lossy(&start_out.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    while !deny_rc_path.is_file() {
        assert!(
            Instant::now() < deadline,
            "agent pane script did not finish"
        );
        thread::sleep(Duration::from_millis(100));
    }

    let fleet_raw = fs::read_to_string(&fleet_out_path).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&fleet_raw).unwrap();
    assert_eq!(parsed["ok"], true, "{parsed}");
    let data = &parsed["data"];
    assert_eq!(data["network_enabled"], true, "{data}");
    assert_eq!(data["local_id"], id_a, "{data}");
    assert!(
        data["machines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == id_b && m["state"] == "online"),
        "expected peer B online in coord fleet: {data}"
    );
    assert!(
        data["local_offered_quotas"]
            .as_array()
            .unwrap()
            .iter()
            .any(|q| q["peer"] == id_b && q["memory_mib"] == 512 && q["max_sessions"] == 2),
        "expected local offered quota for B: {data}"
    );

    // Mutating mesh quota from inside the agent pane MUST remain rejected (non-zero exit code).
    let deny_rc = fs::read_to_string(&deny_rc_path).unwrap();
    assert_ne!(
        deny_rc.trim(),
        "0",
        "agent pane must NOT be allowed to run `poimen mesh quota`"
    );

    // Non-agent operator shell calling `agent coord fleet` directly MUST be rejected (agent-only).
    let outsider = run(&a.0, &["agent", "coord", "fleet"]);
    assert!(!outsider.status.success());
}
