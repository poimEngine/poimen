//! End-to-end test for `poimen mesh propose` (P22 / #168) across two real networked daemons
//! with `poimen-net`: verifies deterministic JSON & ASCII proposals, zero-quota exclusion of
//! unauthorized peers, remote peer inclusion with `--quota`, and transfer summary reporting.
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
        let dir = std::env::temp_dir().join(format!(
            "poimen-mesh-propose-{label}-{}",
            std::process::id()
        ));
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
fn mesh_propose_explains_local_vs_remote_candidates_and_exclusions() {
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
    let b_prefix = &id_b[..12];

    assert!(run(&a.0, &["mesh", "create", "prop-net"]).status.success());
    let inv = run(&a.0, &["mesh", "invite", &id_b]);
    assert!(inv.status.success());
    let token = String::from_utf8(inv.stdout).unwrap().trim().to_string();
    assert!(run(&b.0, &["mesh", "join", &token]).status.success());

    // Wait until A sees B online with a fresh telemetry sample.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = run(&a.0, &["mesh", "fleet", "--json"]);
        let text = String::from_utf8_lossy(&out.stdout);
        if out.status.success()
            && text.lines().any(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .is_some_and(|r| {
                        r["id"] == id_b
                            && r["state"] == "online"
                            && r["mem_available_mib"].is_number()
                            && r["age_secs"].is_number()
                    })
            })
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "peer B did not report live telemetry; fleet: {text}"
        );
        thread::sleep(Duration::from_millis(200));
    }

    // 1. Without remote quota, peer B is excluded as unauthorized and local A is selected.
    let out1 = run(
        &a.0,
        &[
            "mesh",
            "propose",
            "--memory-mib",
            "64",
            "--transfer-bytes",
            "4096",
            "--transfer-files",
            "2",
            "--json",
        ],
    );
    assert!(
        out1.status.success(),
        "mesh propose failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let p1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(p1["selected"]["machine_id"], id_a, "{p1}");
    assert_eq!(p1["selected"]["is_local"], true, "{p1}");
    assert_eq!(p1["data_to_move"]["will_transfer"], false, "{p1}");
    assert_eq!(p1["data_to_move"]["bytes"], 0, "{p1}");
    assert_eq!(p1["requires_confirmation"], true, "{p1}");
    assert_eq!(p1["never_migrates_live_processes"], true, "{p1}");
    assert!(
        p1["excluded"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["machine_id"] == id_b && e["code"] == "unauthorized"),
        "expected peer B excluded without quota: {p1}"
    );

    // 2. Supplying an explicit remote quota for B admits B as an eligible candidate alongside A.
    let quota_arg = format!("{b_prefix}=2048:2");
    let out2 = run(
        &a.0,
        &[
            "mesh",
            "propose",
            "--memory-mib",
            "64",
            "--transfer-bytes",
            "8192",
            "--transfer-files",
            "3",
            "--quota",
            &quota_arg,
            "--json",
        ],
    );
    assert!(
        out2.status.success(),
        "mesh propose --quota failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let p2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    let cand_ids: Vec<&str> = p2["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["machine_id"].as_str())
        .collect();
    assert!(
        cand_ids.contains(&id_a.as_str()) && cand_ids.contains(&id_b.as_str()),
        "expected both A and B eligible with --quota: {p2}"
    );

    // 3. Human-readable ASCII view prints PROPOSE / REASON / DATA cleanly.
    let ascii = run(
        &a.0,
        &[
            "mesh",
            "propose",
            "--memory-mib",
            "64",
            "--quota",
            &quota_arg,
        ],
    );
    assert!(ascii.status.success());
    let text = String::from_utf8(ascii.stdout).unwrap();
    assert!(text.contains("PROPOSE"), "{text}");
    assert!(text.contains("REASON"), "{text}");
    assert!(text.contains("confirm: manual"), "{text}");
    assert!(text.is_ascii(), "output must be pure ASCII: {text}");
}
