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

#[test]
fn simulator_and_claude_receive_private_guides_and_check_capabilities_before_creation() {
    let root = temp_dir("delivery");
    let runtime = root.join("run");
    let xdg = root.join("config");
    let fake = root.join("bin");
    let repo = root.join("with spaces");
    for dir in [&runtime, &xdg.join("poimen"), &fake, &repo] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .unwrap();
    }
    fs::write(repo.join("Cargo.toml"), "").unwrap();
    let config = xdg.join("poimen/config.toml");
    fs::write(
        &config,
        r#"schema_version = 1
[roles.coder]
required_capabilities = ["instructions"]
prompt = "private role brief"
[skills]
global = ["write-tests"]
disabled = ["implement-task"]
"#,
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let recorder = fake.join("claude");
    fs::write(
        &recorder,
        r#"#!/bin/sh
printf '%s\n' "$@" > "$POIMEN_SKILLS_DIR/received"
exec sleep 20
"#,
    )
    .unwrap();
    fs::set_permissions(&recorder, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:/usr/bin:/bin", fake.display());
    let run = |args: &[&str]| run_poimen(&runtime, &xdg, &repo, &path, args);
    // Even without a daemon the failure must be capability resolution, never PTY creation.
    for flags in [["--command", "sh"], ["--vendor", "codex"]] {
        if flags[1] == "codex" {
            write_fake_vendor(&fake, "codex");
        }
        let err = run(&["spawn", "coder", flags[0], flags[1]]);
        assert!(!err.status.success());
        assert!(
            String::from_utf8_lossy(&err.stderr).contains("missing_capability"),
            "{err:?}"
        );
    }
    // An agent that speaks ACP has no terminal, and offers only what ACP assures.
    let user = fs::read_to_string(&config).unwrap();
    for (needs, reason) in [
        ("structured_output", "speaks ACP"),
        ("resume", "missing_capability"),
    ] {
        let text = user.replace("[\"instructions\"]", &format!("[\"{needs}\"]"))
            + "[vendors.talker]\ncommand = \"codex\"\nacp_mode = \"ask\"\n";
        fs::write(&config, text).unwrap();
        let err = run(&["spawn", "coder", "--vendor", "talker"]);
        assert!(!err.status.success());
        assert!(
            String::from_utf8_lossy(&err.stderr).contains(reason),
            "{err:?}"
        );
    }
    fs::write(&config, user).unwrap();
    assert!(!runtime.join("skills").exists());
    let target = root.join("target");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(target.join(".poimen"))
        .unwrap();
    let config = target.join(".poimen/config.toml");
    fs::write(
        &config,
        "schema_version = 1\n[roles.coder]\nrequired_capabilities = ['instructions','mcp']\n",
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let err = run(&[
        "spawn",
        "coder",
        "--vendor",
        "simulator",
        "--cwd",
        target.to_str().unwrap(),
    ]);
    assert!(
        String::from_utf8_lossy(&err.stderr).contains("missing_capability"),
        "{err:?}"
    );
    let _daemon = start_daemon(&runtime, &path);
    let spawn = |vendor: &str, name: &str| {
        let out = run(&[
            "spawn",
            "coder",
            "private objective $(ignored)",
            "--name",
            name,
            "--vendor",
            vendor,
            "--no-worktree",
        ]);
        assert!(out.status.success(), "{out:?}");
        parse_json(&out)
    };
    let first = spawn("claude", "first");
    let second = spawn("simulator", "second");
    let dir = Path::new(first["skills_dir"].as_str().unwrap());
    assert_ne!(first["skills_dir"], second["skills_dir"]);
    for file in ["INSTRUCTIONS.md", "delivery.json", "TASK.json"] {
        assert_eq!(
            fs::metadata(dir.join(file)).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    while !fs::read_to_string(dir.join("received")).is_ok_and(|s| s.contains("TASK.json")) {
        assert!(Instant::now() < deadline, "no provider invocation");
        thread::sleep(Duration::from_millis(20));
    }
    let args = fs::read_to_string(dir.join("received")).unwrap();
    assert!(args.contains(&format!(
        "--append-system-prompt-file\n{}\n",
        dir.join("INSTRUCTIONS.md").display()
    )));
    assert!(!args.contains("private objective"));
    let brief = fs::read_to_string(dir.join("TASK.json")).unwrap();
    assert!(brief.contains("private objective $(ignored)") && brief.contains("private role brief"));
    let guide = fs::read_to_string(dir.join("INSTRUCTIONS.md")).unwrap();
    assert!(guide.contains("poimen agent whoami") && guide.contains("poimen agent send"));
    assert!(!guide.contains("private role brief"));
    assert!(!dir.join("implement-task").exists());
    assert!(!repo.join("INSTRUCTIONS.md").exists());
    let skills = second["delivery"]["skills"].as_array().unwrap();
    for (name, expected) in [
        ("poimen-comms", vec!["global"]),
        ("write-tests", vec!["global", "role"]),
        ("lang-rust", vec!["language"]),
    ] {
        let entry = skills.iter().find(|e| e["name"] == name).unwrap();
        assert_eq!(entry["reasons"], serde_json::json!(expected));
        assert_eq!(entry["sha256"].as_str().unwrap().len(), 64);
    }
    let pane = second["pane"].as_str().unwrap();
    loop {
        let output = run(&["pane", "read", pane, "--mode", "recent"]);
        let text = String::from_utf8_lossy(&output.stdout);
        if text.contains("Simulator ready") {
            for word in [
                "first",
                "second",
                "poimen-comms",
                "global",
                "role",
                "lang-rust",
                "language",
                "private objective",
            ] {
                assert!(text.contains(word), "missing {word} in {text}");
            }
            break;
        }
        assert!(Instant::now() < deadline, "simulator did not start: {text}");
        thread::sleep(Duration::from_millis(30));
    }
    for agent in [first, second] {
        assert!(
            run(&["stop", agent["session"].as_str().unwrap()])
                .status
                .success()
        );
    }
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_failed_spawn_leaves_no_worktree_or_branch_behind() {
    let root = temp_dir("failed-spawn");
    let runtime = root.join("run");
    let xdg = root.join("xdg");
    let repo = root.join("demo-repo");
    for dir in [&runtime, &xdg, &repo] {
        fs::create_dir_all(dir).unwrap();
    }
    for git_args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test User"][..],
        &["commit", "--allow-empty", "-m", "initial"][..],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&repo)
                .args(git_args)
                .status()
                .unwrap()
                .success()
        );
    }
    let path = "/usr/bin:/bin";
    let _daemon = start_daemon(&runtime, path);
    let out = run_poimen(
        &runtime,
        &xdg,
        &repo,
        path,
        &[
            "spawn",
            "coder",
            "task",
            "--command",
            "/nonexistent/poimen-test-binary",
            "--no-prompt-paste",
        ],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "the launch must fail: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let branches = Command::new("git")
        .current_dir(&repo)
        .args(["branch", "--list", "poimen/*"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&branches.stdout).trim().is_empty(),
        "branch left behind"
    );
    let worktrees = root.join("_worktrees");
    assert!(
        !worktrees.exists() || fs::read_dir(&worktrees).unwrap().next().is_none(),
        "worktree left behind"
    );
    fs::remove_dir_all(&root).unwrap();
}

/// Vendors without `Instructions` (codex, gemini) learn where their role and skills are (#560).
#[test]
fn terminal_vendors_without_instructions_are_told_where_their_role_and_skills_are() {
    let root = temp_dir("generic-delivery");
    let runtime = root.join("run");
    let xdg = root.join("xdg");
    let fake = root.join("bin");
    let repo = root.join("repo");
    for dir in [&runtime, &xdg, &fake, &repo] {
        fs::create_dir_all(dir).unwrap();
    }
    // Record every byte pasted into the terminal, without waiting for a newline.
    let typed = root.join("typed.txt");
    let script = format!(
        "#!/bin/sh\nstty -icanon -echo\nexec cat > '{}'\n",
        typed.display()
    );
    let agy = fake.join("agy");
    fs::write(&agy, script).unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:/usr/bin:/bin", fake.display());
    let _daemon = start_daemon(&runtime, &path);

    // Admission can lag a moment behind the agent just stopped.
    let spawn = |args: &[&str]| -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let out = run_poimen(&runtime, &xdg, &repo, &path, args);
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            if out.status.code() == Some(0) {
                return parse_json(&out);
            }
            assert!(
                stderr.contains("resource_capacity") && Instant::now() < deadline,
                "{stderr}"
            );
            thread::sleep(Duration::from_millis(200));
        }
    };

    let wait_for = |needle: &str| -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let text = fs::read_to_string(&typed).unwrap_or_default();
            if text.contains(needle) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "never typed {needle:?}: {text:?}"
            );
            thread::sleep(Duration::from_millis(30));
        }
    };

    let agent = spawn(&[
        "spawn",
        "reviewer",
        "Review the parser",
        "--vendor",
        "gemini",
    ]);
    assert_eq!(agent["prompt_sent"], true);
    let dir = PathBuf::from(agent["skills_dir"].as_str().unwrap());
    let text = wait_for("Review the parser");
    assert!(text.contains("role reviewer"), "{text}");
    assert!(
        text.contains(&format!("{}/INSTRUCTIONS.md", dir.display())),
        "{text}"
    );
    assert!(
        text.contains(&format!("{}/TASK.json", dir.display())),
        "{text}"
    );
    let brief: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("TASK.json")).unwrap()).unwrap();
    assert_eq!(brief["objective"], "Review the parser");
    assert!(!repo.join("INSTRUCTIONS.md").exists());
    assert!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &path,
            &["stop", agent["session"].as_str().unwrap()]
        )
        .status
        .success()
    );

    // Without a task the role still arrives, and the agent is asked to wait.
    fs::remove_file(&typed).unwrap();
    let agent = spawn(&["spawn", "reviewer", "--vendor", "gemini"]);
    let text = wait_for("wait for instructions");
    assert!(text.contains("INSTRUCTIONS.md"), "{text}");

    // --no-prompt-paste still types nothing.
    assert!(
        run_poimen(
            &runtime,
            &xdg,
            &repo,
            &path,
            &["stop", agent["session"].as_str().unwrap()]
        )
        .status
        .success()
    );
    fs::remove_file(&typed).unwrap();
    let agent = spawn(&[
        "spawn",
        "reviewer",
        "Quiet",
        "--vendor",
        "gemini",
        "--no-prompt-paste",
    ]);
    assert_eq!(agent["prompt_sent"], false);
    thread::sleep(Duration::from_millis(400));
    assert_eq!(fs::read_to_string(&typed).unwrap_or_default(), "");
    let _ = run_poimen(
        &runtime,
        &xdg,
        &repo,
        &path,
        &["stop", agent["session"].as_str().unwrap()],
    );
    fs::remove_dir_all(&root).unwrap();
}
