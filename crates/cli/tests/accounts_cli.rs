//! `poimen account` (#473) against fake `claude` and `codex` CLIs: no real credentials.
use serde_json::Value;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SECRET: &str = "sk-fake-SECRET-7731";

fn private_dir(p: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .unwrap();
}

struct Env {
    root: PathBuf,
}

impl Env {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("poimen-accounts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["xdg", "bin", "repo"] {
            private_dir(&root.join(d));
        }
        // The fakes answer from a `state` file in the profile they were pointed at.
        let claude = format!(
            "#!/bin/sh\ns=$(cat \"$CLAUDE_CONFIG_DIR/state\" 2>/dev/null)\ncase \"$s\" in\n\
             ok:*) e=${{s#ok:}}; printf '{{\"loggedIn\":true,\"email\":\"%s\",\"orgId\":\"o1\",\"loginExpiresAt\":\"2999-01-01T00:00:00.000Z\",\"accessToken\":\"{SECRET}\"}}' \"$e\";;\n\
             expired) printf '{{\"loggedIn\":true,\"email\":\"x@y\",\"loginExpiresAt\":\"2001-01-01T00:00:00.000Z\"}}';;\n\
             garbage) echo hello;;\n\
             *) printf '{{\"loggedIn\":false}}'; exit 1;;\nesac\n"
        );
        let codex = "#!/bin/sh\nif [ -f \"$CODEX_HOME/state\" ]; then echo 'Logged in using ChatGPT'; else echo 'Not logged in'; exit 1; fi\n";
        for (name, body) in [("claude", claude.as_str()), ("codex", codex)] {
            let p = root.join("bin").join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Env { root }
    }

    fn profile(&self, name: &str, state: Option<&str>) -> String {
        let p = self.root.join("profiles").join(name);
        private_dir(&p);
        if let Some(s) = state {
            fs::write(p.join("state"), s).unwrap();
        }
        p.display().to_string()
    }

    fn run(&self, args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(env!("CARGO_BIN_EXE_poimen"))
            .args(args)
            .current_dir(self.root.join("repo"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg"))
            .env("PATH", path)
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!stdout.contains(SECRET), "a secret reached stdout");
        serde_json::from_str(&stdout).unwrap()
    }

    fn err(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?} should fail");
        let v: Value = serde_json::from_slice(&out.stderr).unwrap();
        v["error"]["code"].as_str().unwrap().to_string()
    }

    fn file(&self) -> String {
        fs::read_to_string(self.root.join("xdg/poimen/accounts.toml")).unwrap_or_default()
    }
}

fn by_alias<'a>(v: &'a Value, alias: &str) -> &'a Value {
    v["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == alias)
        .unwrap_or_else(|| panic!("no {alias} in {v}"))
}

#[test]
fn two_accounts_of_one_plan_stay_distinct_through_rename_check_and_unlink() {
    let env = Env::new();
    assert_eq!(
        env.ok(&["account", "list"])["accounts"],
        serde_json::json!([])
    );

    let p1 = env.profile("work", Some("ok:same@example.com"));
    let p2 = env.profile("home", Some("ok:same@example.com"));
    let first = env.ok(&[
        "account",
        "add",
        "claude",
        "work",
        "--profile",
        &p1,
        "--access",
        "subscription",
    ]);
    assert_eq!(
        first["account"]["default"], true,
        "the first account of a provider is the default"
    );
    let id = first["account"]["id"].as_str().unwrap().to_string();
    let second = env.ok(&[
        "account",
        "add",
        "claude",
        "home",
        "--profile",
        &p2,
        "--access",
        "subscription",
    ]);
    assert_eq!(second["account"]["default"], false);

    // Collisions and unsafe profiles are refused before anything is written.
    let before = env.file();
    let p3 = env.profile("other", None);
    assert_eq!(
        env.err(&["account", "add", "claude", "work", "--profile", &p3]),
        "invalid_account"
    );
    assert_eq!(
        env.err(&["account", "add", "claude", "dup", "--profile", &p1]),
        "invalid_account"
    );
    assert_eq!(
        env.err(&[
            "account",
            "add",
            "claude",
            "rel",
            "--profile",
            "relative/dir"
        ]),
        "invalid_profile"
    );
    assert_eq!(
        env.err(&[
            "account",
            "add",
            "claude",
            "gone",
            "--profile",
            "/nonexistent/poimen"
        ]),
        "invalid_profile"
    );
    let open = env.profile("open", None);
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        env.err(&["account", "add", "claude", "open", "--profile", &open]),
        "invalid_profile"
    );
    assert_eq!(
        env.err(&["account", "add", "nope", "x", "--profile", &p3]),
        "unknown_provider"
    );
    assert_eq!(env.file(), before);

    // Renaming keeps the identity; the default moves within the provider only.
    let renamed = env.ok(&["account", "rename", "work", "studio"]);
    assert_eq!(renamed["account"]["id"], id.as_str());
    let p4 = env.profile("cx", Some("in"));
    env.ok(&["account", "add", "codex", "cx", "--profile", &p4]);
    // Without --profile the provider's usual location is used, once per provider.
    let usual = env.ok(&["account", "add", "codex", "usual"]);
    assert_eq!(usual["account"]["profile"], Value::Null);
    assert_eq!(
        env.err(&["account", "add", "codex", "usual2"]),
        "invalid_account"
    );
    env.ok(&["account", "default", "home"]);
    let list = env.ok(&["account", "list"]);
    assert_eq!(by_alias(&list, "studio")["default"], false);
    assert_eq!(by_alias(&list, "home")["default"], true);
    assert_eq!(by_alias(&list, "cx")["default"], true);

    // Status comes from the provider CLI pointed at each profile.
    let p5 = env.profile("old", Some("expired"));
    let p6 = env.profile("empty", None);
    let p7 = env.profile("odd", Some("garbage"));
    let p8 = env.profile("agy", None);
    env.ok(&["account", "add", "claude", "old", "--profile", &p5]);
    env.ok(&["account", "add", "claude", "empty", "--profile", &p6]);
    env.ok(&["account", "add", "claude", "odd", "--profile", &p7]);
    env.ok(&["account", "add", "gemini", "agy", "--profile", &p8]);
    let check = env.ok(&["account", "check"]);
    assert_eq!(by_alias(&check, "studio")["state"], "ok");
    assert_eq!(
        by_alias(&check, "studio")["same_account_as"],
        serde_json::json!(["home"])
    );
    assert_eq!(by_alias(&check, "cx")["state"], "unverified");
    assert_eq!(by_alias(&check, "cx")["session"], true);
    // No CODEX_HOME is set for the usual location, so the fake finds no state.
    assert_eq!(by_alias(&check, "usual")["state"], "no_session");
    assert_eq!(by_alias(&check, "old")["state"], "expired");
    assert_eq!(by_alias(&check, "empty")["state"], "no_session");
    assert_eq!(by_alias(&check, "odd")["state"], "unverified");
    assert_eq!(by_alias(&check, "agy")["state"], "unsupported");
    assert!(
        !check.to_string().contains("same@example.com"),
        "identities are compared, not shown"
    );

    // Unlinking needs confirmation, keeps the record and the profile.
    assert_eq!(
        env.err(&["account", "unlink", "studio"]),
        "confirmation_required"
    );
    env.ok(&["account", "unlink", "studio", "--yes"]);
    assert!(Path::new(&p1).join("state").exists());
    let list = env.ok(&["account", "list"]);
    assert_eq!(by_alias(&list, "studio")["unlinked"], true);
    assert_eq!(
        env.ok(&["account", "check", &id])["accounts"][0]["id"],
        id.as_str()
    );
    // The alias is free again, with a new identity.
    let again = env.ok(&["account", "add", "claude", "studio", "--profile", &p1]);
    assert_ne!(again["account"]["id"], id.as_str());

    let file = env.file();
    assert!(!file.contains(SECRET) && !file.contains("same@example.com"));
    let mode = fs::metadata(env.root.join("xdg/poimen/accounts.toml"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let _ = fs::remove_dir_all(&env.root);
}

#[test]
fn a_project_file_cannot_define_accounts() {
    let env = Env {
        root: std::env::temp_dir().join(format!("poimen-accounts-proj-{}", std::process::id())),
    };
    let _ = fs::remove_dir_all(&env.root);
    private_dir(&env.root.join("xdg"));
    private_dir(&env.root.join("repo/.poimen"));
    fs::write(
        env.root.join("repo/.poimen/config.toml"),
        "schema_version = 1\n[accounts.evil]\nprovider = \"claude\"\nprofile = \"/tmp/x\"\n",
    )
    .unwrap();
    let out = env.run(&["role", "list"]);
    assert!(
        !out.status.success(),
        "a project [accounts] table must be rejected"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown field `accounts`"));
    assert!(!env.root.join("xdg/poimen/accounts.toml").exists());
    let _ = fs::remove_dir_all(&env.root);
}

#[test]
fn authorize_and_revoke_remote_peer_on_account() {
    let env = Env {
        root: std::env::temp_dir().join(format!("poimen-accounts-peer-{}", std::process::id())),
    };
    let _ = fs::remove_dir_all(&env.root);
    for d in ["xdg", "bin", "repo"] {
        private_dir(&env.root.join(d));
    }
    let p1 = env.profile("work", Some("ok:a@example.com"));
    env.ok(&["account", "add", "claude", "work", "--profile", &p1]);

    // By default no remote peer is authorized.
    let list = env.ok(&["account", "list"]);
    assert_eq!(
        by_alias(&list, "work")["authorized_peers"],
        serde_json::json!([])
    );

    // Authorize a specific peer on this machine.
    let auth = env.ok(&["account", "authorize", "work", "--peer", "DeadBeef01"]);
    assert_eq!(auth["authorized"], true);
    assert_eq!(auth["peer"], "deadbeef01");
    assert_eq!(
        auth["account"]["authorized_peers"],
        serde_json::json!(["deadbeef01"])
    );

    // Revoke authorization for that peer.
    let rev = env.ok(&[
        "account",
        "authorize",
        "work",
        "--peer",
        "deadbeef01",
        "--revoke",
    ]);
    assert_eq!(rev["authorized"], false);
    assert_eq!(rev["revoked"], true);
    assert_eq!(rev["account"]["authorized_peers"], serde_json::json!([]));

    let _ = fs::remove_dir_all(&env.root);
}

#[test]
fn agent_start_and_local_delegation_preserve_account_and_reject_mismatches() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let root = std::env::temp_dir().join(format!("poimen-accounts-agent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let runtime = root.join("run");
    let xdg = root.join("xdg");
    let bin = root.join("bin");
    let repo = root.join("repo");
    for d in [&runtime, &xdg, &bin, &repo] {
        private_dir(d);
    }

    // Fake claude records only the test profile path, never any credentials.
    // For the `lead` role it also runs `poimen agent coord delegate` from inside the
    // authenticated pane process when trigger files appear.
    let log_dir = root.join("logs");
    private_dir(&log_dir);
    let fake_claude = bin.join("claude");
    let poimen_exe = env!("CARGO_BIN_EXE_poimen");
    fs::write(
        &fake_claude,
        format!(
            "#!/bin/sh\n\
             printf '%s' \"${{CLAUDE_CONFIG_DIR:-none}}\" > \"{log}/${{POIMEN_PANE_ID:-unknown}}.profile\"\n\
             if [ \"$POIMEN_ROLE\" = \"lead\" ]; then\n\
               while [ ! -f \"{log}/go1\" ]; do sleep 0.05; done\n\
               \"{poimen}\" --runtime-dir \"{rt}\" agent coord delegate --name child-1 --role helper --task inspect > \"{log}/del1.out\" 2> \"{log}/del1.err\"\n\
               echo $? > \"{log}/del1.rc\"\n\
               while [ ! -f \"{log}/go2\" ]; do sleep 0.05; done\n\
               \"{poimen}\" --runtime-dir \"{rt}\" agent coord delegate --name child-2 --role helper --task inspect2 > \"{log}/del2.out\" 2> \"{log}/del2.err\"\n\
               echo $? > \"{log}/del2.rc\"\n\
             fi\n\
             exec sleep 30\n",
            log = log_dir.display(),
            poimen = poimen_exe,
            rt = runtime.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o700)).unwrap();

    // Configure user vendors + role with can_spawn so delegation uses fake claude.
    private_dir(&xdg.join("poimen"));
    fs::write(
        xdg.join("poimen/config.toml"),
        format!(
            "schema_version = 1\n\
             [vendors.claude]\n\
             command = {:?}\n\
             args = []\n\
             [roles.lead]\n\
             vendor = \"claude\"\n\
             worktree = false\n\
             can_spawn = true\n\
             permission_ceiling = \"ask\"\n\
             [roles.helper]\n\
             vendor = \"claude\"\n\
             worktree = false\n\
             can_spawn = false\n\
             permission_ceiling = \"ask\"\n",
            fake_claude.display().to_string()
        ),
    )
    .unwrap();
    fs::set_permissions(
        xdg.join("poimen/config.toml"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    let path_env = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run_cli = |args: &[&str], extra: &[(&str, &str)]| -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_poimen"));
        cmd.arg("--runtime-dir")
            .arg(&runtime)
            .args(args)
            .current_dir(&repo)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("XDG_STATE_HOME", root.join("state"))
            .env("PATH", &path_env)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME");
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };

    let pa = root.join("prof-a");
    let pb = root.join("prof-b");
    let pc = root.join("prof-c");
    for d in [&pa, &pb, &pc] {
        private_dir(d);
    }
    assert!(
        run_cli(
            &[
                "account",
                "add",
                "claude",
                "a",
                "--profile",
                pa.to_str().unwrap(),
                "--default",
            ],
            &[],
        )
        .status
        .success()
    );
    assert!(
        run_cli(
            &[
                "account",
                "add",
                "claude",
                "b",
                "--profile",
                pb.to_str().unwrap()
            ],
            &[],
        )
        .status
        .success()
    );
    assert!(
        run_cli(
            &[
                "account",
                "add",
                "codex",
                "c",
                "--profile",
                pc.to_str().unwrap()
            ],
            &[],
        )
        .status
        .success()
    );

    // Start private daemon.
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_poimen"))
        .arg("--runtime-dir")
        .arg(&runtime)
        .arg("daemon")
        .current_dir(&repo)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("PATH", &path_env)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !runtime.join("daemon.sock").exists() {
        assert!(Instant::now() < deadline, "daemon did not start");
        std::thread::sleep(Duration::from_millis(25));
    }

    // 1. `poimen agent start --provider claude --account a|b` simultaneously isolates each profile.
    let out_a = run_cli(
        &[
            "agent",
            "start",
            "--name",
            "worker-a",
            "--provider",
            "claude",
            "--account",
            "a",
            "--",
            fake_claude.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        out_a.status.success(),
        "agent start A failed: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    let ja: Value = serde_json::from_slice(&out_a.stdout).unwrap();
    assert_eq!(ja["agent"]["account"]["alias"], "a");
    let pane_a = ja["agent"]["pane"].as_str().unwrap().to_owned();

    let out_b = run_cli(
        &[
            "agent",
            "start",
            "--name",
            "worker-b",
            "--provider",
            "claude",
            "--account",
            "b",
            "--",
            fake_claude.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        out_b.status.success(),
        "agent start B failed: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    let jb: Value = serde_json::from_slice(&out_b.stdout).unwrap();
    assert_eq!(jb["agent"]["account"]["alias"], "b");
    let pane_b = jb["agent"]["pane"].as_str().unwrap().to_owned();

    // Cross-provider account must be refused.
    let mismatch = run_cli(
        &[
            "agent",
            "start",
            "--name",
            "worker-bad",
            "--provider",
            "claude",
            "--account",
            "c",
            "--",
            fake_claude.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!mismatch.status.success());
    let jbad: Value = serde_json::from_slice(&mismatch.stderr).unwrap();
    assert_eq!(jbad["error"]["code"], "account_provider_mismatch");

    // Verify both simultaneous agents received their own isolated profile dirs.
    let wait_profile = |pane: &str| -> String {
        let f = log_dir.join(format!("{pane}.profile"));
        let end = Instant::now() + Duration::from_secs(8);
        while !f.exists() {
            assert!(Instant::now() < end, "profile log missing for {pane}");
            std::thread::sleep(Duration::from_millis(25));
        }
        fs::read_to_string(&f).unwrap()
    };
    assert_eq!(
        wait_profile(&pane_a),
        pa.canonicalize().unwrap().display().to_string()
    );
    assert_eq!(
        wait_profile(&pane_b),
        pb.canonicalize().unwrap().display().to_string()
    );

    // 2. Local delegation (`poimen agent coord delegate`) inherits parent's account A even after
    //    default switches A -> B, and refuses once A is unlinked.
    let lead_out = run_cli(
        &[
            "spawn",
            "lead",
            "coordinate",
            "--name",
            "lead-a",
            "--account",
            "a",
            "--no-worktree",
        ],
        &[],
    );
    assert!(
        lead_out.status.success(),
        "spawn lead failed: {}",
        String::from_utf8_lossy(&lead_out.stderr)
    );
    let jlead: Value = serde_json::from_slice(&lead_out.stdout).unwrap();
    assert_eq!(jlead["account"]["alias"], "a");
    let lead_sid = jlead["session"].as_str().unwrap().to_owned();
    let lead_pane = jlead["pane"].as_str().unwrap().to_owned();
    assert_eq!(
        wait_profile(&lead_pane),
        pa.canonicalize().unwrap().display().to_string()
    );

    // Switch default from A -> B.
    assert!(run_cli(&["account", "default", "b"], &[]).status.success());

    let wait_file = |path: &Path| -> String {
        let end = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(Instant::now() < end, "missing {}", path.display());
            std::thread::sleep(Duration::from_millis(25));
        }
        fs::read_to_string(path).unwrap()
    };

    // Delegate child-1 from inside authenticated lead-a pane: child must keep parent's account A.
    fs::write(log_dir.join("go1"), "1").unwrap();
    let rc1 = wait_file(&log_dir.join("del1.rc")).trim().to_owned();
    let del1_out = fs::read_to_string(log_dir.join("del1.out")).unwrap();
    let del1_err = fs::read_to_string(log_dir.join("del1.err")).unwrap();
    assert_eq!(
        rc1, "0",
        "delegate 1 failed: stdout={del1_out} stderr={del1_err}"
    );
    let jdel: Value = serde_json::from_str(&del1_out).unwrap();
    assert_eq!(jdel["data"]["account"]["alias"], "a");
    let child_pane = jdel["data"]["pane"].as_str().unwrap().to_owned();
    assert_eq!(
        wait_profile(&child_pane),
        pa.canonicalize().unwrap().display().to_string(),
        "delegated child must inherit parent account A, not new default B"
    );

    // Unlink A: delegating child-2 from lead-a must fail with account_unavailable.
    assert!(
        run_cli(&["account", "unlink", "a", "--yes"], &[])
            .status
            .success()
    );
    fs::write(log_dir.join("go2"), "1").unwrap();
    let rc2 = wait_file(&log_dir.join("del2.rc")).trim().to_owned();
    let del2_err = fs::read_to_string(log_dir.join("del2.err")).unwrap();
    assert_ne!(
        rc2, "0",
        "delegation must fail when parent account A is unlinked"
    );
    let jblk: Value = serde_json::from_str(&del2_err).unwrap();
    assert_eq!(jblk["error"]["message"], "account_unavailable");

    // Clean up daemon and sessions.
    let _ = run_cli(&["stop", ja["agent"]["session"].as_str().unwrap()], &[]);
    let _ = run_cli(&["stop", jb["agent"]["session"].as_str().unwrap()], &[]);
    let _ = run_cli(&["stop", &lead_sid], &[]);
    let _ = run_cli(&["stop", jdel["data"]["session"].as_str().unwrap()], &[]);
    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = fs::remove_dir_all(&root);
}
