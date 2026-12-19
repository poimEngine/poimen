use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "poimen-spawn-e2e-{label}-{}-{n}",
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

fn poimen_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_poimen"))
}

struct DaemonGuard {
    child: Child,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_daemon(runtime: &Path, path_env: &str) -> DaemonGuard {
    let child = Command::new(poimen_bin())
        .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
        .env("PATH", path_env)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn poimen daemon");
    let sock = runtime.join("daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() {
        assert!(Instant::now() < deadline, "daemon.sock did not appear");
        thread::sleep(Duration::from_millis(20));
    }
    DaemonGuard { child }
}

fn write_fake_vendor(bin_dir: &Path, name: &str) {
    let p = bin_dir.join(name);
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(&p)
        .unwrap();
    // Print Poimen role/vendor/skills/pane env vars and stay alive briefly so daemon/holder tests can inspect it.
    f.write_all(
        b"#!/bin/sh\necho \"VENDOR_ENV role=$POIMEN_ROLE vendor=$POIMEN_VENDOR pane=$POIMEN_PANE_ID skills=$POIMEN_SKILLS_DIR wt=$POIMEN_WORKTREE\"\nexec sleep 30\n",
    )
    .unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
}

fn run_poimen(runtime: &Path, xdg: &Path, cwd: &Path, path_env: &str, args: &[&str]) -> Output {
    Command::new(poimen_bin())
        .arg("--runtime-dir")
        .arg(runtime)
        .args(args)
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", xdg)
        .env("PATH", path_env)
        .output()
        .expect("run poimen")
}

fn parse_json(out: &Output) -> Value {
    let s = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&s).unwrap_or_else(|e| {
        panic!(
            "invalid stdout json ({e}):\nstdout: {s}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn spawn_role_creates_worktree_materializes_skills_and_honors_must_differ_from() {
    let root = temp_dir("worktree-cross");
    let runtime = root.join("run");
    let xdg = root.join("xdg");
    let fake_bin = root.join("bin");
    let repo = root.join("demo-repo");
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();
    fs::create_dir_all(&repo).unwrap();

    // Create a real git repository with a Cargo.toml (triggers `lang-rust` auto-detection).
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    for git_args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test User"][..],
        &["add", "Cargo.toml"][..],
        &["commit", "-m", "initial"][..],
    ] {
        let st = Command::new("git")
            .current_dir(&repo)
            .args(git_args)
            .status()
            .expect("git");
        assert!(st.success(), "git {git_args:?} failed");
    }

    // Install fake `codex` and `agy` (gemini) executables on PATH so `coder` -> codex and `reviewer` -> gemini.
    write_fake_vendor(&fake_bin, "codex");
    write_fake_vendor(&fake_bin, "agy");
    let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let test_path = format!("{}:{base_path}", fake_bin.display());

    let _daemon = start_daemon(&runtime, &test_path);

    // 1. Spawn `coder` -> uses `codex`, creates isolated git worktree, materializes skills incl. `lang-rust`.
    let out = run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &[
            "spawn",
            "coder",
            "Implement health endpoint",
            "--no-prompt-paste",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "spawn coder stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let coder = parse_json(&out);
    assert_eq!(coder["ok"], true);
    assert_eq!(coder["agent"], "coder-1");
    assert_eq!(coder["role"], "coder");
    assert_eq!(coder["vendor"], "codex");
    assert_eq!(coder["resource_role"], "active");
    let wt = PathBuf::from(coder["worktree"].as_str().expect("worktree created"));
    assert!(wt.is_dir(), "worktree dir must exist at {}", wt.display());
    assert!(wt.join("Cargo.toml").is_file());
    assert_eq!(coder["worktree_branch"], "poimen/coder-1");

    let skills_dir = PathBuf::from(coder["skills_dir"].as_str().unwrap());
    assert_eq!(
        fs::metadata(&skills_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(skills_dir.join("INDEX.md").is_file());
    assert!(skills_dir.join("implement-task/SKILL.md").is_file());
    assert!(skills_dir.join("lang-rust/SKILL.md").is_file());
    assert_eq!(
        fs::metadata(skills_dir.join("lang-rust/SKILL.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Wait briefly and verify the spawned vendor received POIMEN_ROLE / POIMEN_VENDOR / POIMEN_SKILLS_DIR / POIMEN_PANE_ID.
    let coder_pane = coder["pane"].as_str().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_env = false;
    while Instant::now() < deadline {
        let r = run_poimen(
            &runtime,
            &xdg,
            &repo,
            &test_path,
            &["pane", "read", &coder_pane, "--mode", "recent"],
        );
        if r.status.success() {
            let txt = String::from_utf8_lossy(&r.stdout);
            if txt.contains("role=coder")
                && txt.contains("vendor=codex")
                && txt.contains(&format!("pane={coder_pane}"))
            {
                saw_env = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_env,
        "expected spawned coder to print POIMEN_ROLE/VENDOR/PANE_ID"
    );

    // 2. Spawn `reviewer` -> must_differ_from=coder -> selects `gemini` (`agy`), no worktree.
    let out = run_poimen(
        &runtime,
        &xdg,
        &repo,
        &test_path,
        &["spawn", "reviewer", "--no-prompt-paste"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "spawn reviewer stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reviewer = parse_json(&out);
    assert_eq!(reviewer["role"], "reviewer");
    assert_eq!(reviewer["vendor"], "gemini");
    assert!(reviewer["worktree"].is_null());

    // 3. `poimen agent list` exposes role, provider, and worktree_path for both agents.
    let out = run_poimen(&runtime, &xdg, &repo, &test_path, &["agent", "list"]);
    assert_eq!(out.status.code(), Some(0));
    let listed = parse_json(&out);
    let agents = listed["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2);
    let c_entry = agents.iter().find(|a| a["name"] == "coder-1").unwrap();
    assert_eq!(c_entry["role"], "coder");
    assert_eq!(c_entry["provider"], "codex");
    assert_eq!(c_entry["worktree_path"], wt.display().to_string());
    let r_entry = agents.iter().find(|a| a["name"] == "reviewer-1").unwrap();
    assert_eq!(r_entry["role"], "reviewer");
    assert_eq!(r_entry["provider"], "gemini");

    // Clean up spawned sessions before removing temp dir.
    for sid in [
        coder["session"].as_str().unwrap(),
        reviewer["session"].as_str().unwrap(),
    ] {
        let _ = run_poimen(&runtime, &xdg, &repo, &test_path, &["stop", sid]);
    }
    let _ = fs::remove_dir_all(&root);
}
