//! Offline end-to-end tests for Antigravity (`agy usage --json`) shared model-group
//! quotas, single-group & exhausted/incomplete responses, incompatible version detection,
//! and strict separation from standalone Gemini CLI (#479).

use serde_json::Value;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn private_dir(p: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .unwrap();
}

struct AgyEnv {
    root: PathBuf,
    runtime: PathBuf,
    xdg: PathBuf,
    bin: PathBuf,
    daemon: Child,
}

impl AgyEnv {
    fn start(tag: &str, agy_script: &str, gemini_cli_script: &str) -> Self {
        let root = std::env::temp_dir().join(format!("p-a479-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let runtime = root.join("run");
        let xdg = root.join("xdg");
        let bin = root.join("bin");
        let state = root.join("state");
        for d in [&runtime, &xdg, &bin, &state] {
            private_dir(d);
        }
        let agy = bin.join("agy");
        fs::write(&agy, agy_script).unwrap();
        fs::set_permissions(&agy, fs::Permissions::from_mode(0o700)).unwrap();

        let gemini_cli = bin.join("gemini");
        fs::write(&gemini_cli, gemini_cli_script).unwrap();
        fs::set_permissions(&gemini_cli, fs::Permissions::from_mode(0o700)).unwrap();

        private_dir(&xdg.join("poimen"));
        // Built-in `gemini` points at `agy` (preserving existing roles), while `gemini-cli`
        // points at the standalone `gemini` binary.
        fs::write(
            xdg.join("poimen/config.toml"),
            format!(
                "schema_version = 1\n\
                 [vendors.gemini]\ncommand = {:?}\nargs = []\n\
                 [vendors.antigravity]\ncommand = {:?}\nargs = []\n\
                 [vendors.gemini-cli]\ncommand = {:?}\nargs = []\n",
                agy.display().to_string(),
                agy.display().to_string(),
                gemini_cli.display().to_string(),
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
        let daemon = Command::new(env!("CARGO_BIN_EXE_poimen"))
            .arg("--runtime-dir")
            .arg(&runtime)
            .arg("daemon")
            .env("XDG_CONFIG_HOME", &xdg)
            .env("XDG_STATE_HOME", &state)
            .env("PATH", &path_env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let end = Instant::now() + Duration::from_secs(10);
        while !runtime.join("daemon.sock").exists() || !runtime.join("daemon.auth").exists() {
            assert!(Instant::now() < end, "daemon did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        Self {
            root,
            runtime,
            xdg,
            bin,
            daemon,
        }
    }

    fn cli(&self, args: &[&str]) -> Output {
        let path_env = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(env!("CARGO_BIN_EXE_poimen"))
            .arg("--runtime-dir")
            .arg(&self.runtime)
            .args(args)
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("PATH", &path_env)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let out = self.cli(args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for AgyEnv {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn antigravity_parses_shared_model_groups_exhausted_partial_incompatible_and_separates_gemini_cli()
{
    // Fake `agy` reads scenario file selected by POIMEN_AGY_SCENARIO or state file.
    let agy_script = r#"#!/bin/sh
if [ "$1" = "usage" ] && [ "$2" = "--json" ]; then
  f="$(dirname "$0")/../agy_response.txt"
  mode="$(cat "$(dirname "$0")/../agy_mode.txt" 2>/dev/null || echo ok)"
  if [ "$mode" = "old_flag" ]; then
    echo "error: unknown flag --json" >&2
    exit 2
  fi
  if [ "$mode" = "plain_text" ]; then
    echo "Interactive table: Gemini Pro 50%"
    exit 0
  fi
  cat "$f"
  exit 0
fi
exit 0
"#;
    // Standalone `gemini-cli` has no quota JSON output; must NOT share Antigravity readings!
    let gemini_script = "#!/bin/sh\nexit 0\n";

    let env = AgyEnv::start("full", agy_script, gemini_script);
    let resp_file = env.root.join("agy_response.txt");
    let mode_file = env.root.join("agy_mode.txt");

    // Register built-in `gemini` (backed by `agy`), `antigravity`, and standalone `gemini-cli`.
    env.ok(&["account", "add", "gemini", "studio", "--default"]);
    env.ok(&["account", "add", "antigravity", "personal", "--default"]);
    env.ok(&["account", "add", "gemini-cli", "gcli", "--default"]);

    // 1. Two shared model groups + duplicate pool id (must NOT be summed) + separate credits & payg.
    fs::write(&mode_file, "ok").unwrap();
    fs::write(
        &resp_file,
        r#"{
  "account": {"email": "studio@example.test", "plan": "team_premium"},
  "observed_at_ms": 1800000000000,
  "model_groups": [
    {
      "id": "gemini-pro-pool",
      "name": "Gemini Pro",
      "models": ["gemini-2.5-pro", "gemini-2.5-flash"],
      "usedPercent": 35.0,
      "windowDurationSecs": 18000,
      "windowLabel": "5h",
      "resetsAt": 1800018000
    },
    {
      "id": "gemini-pro-pool",
      "name": "Gemini Pro",
      "models": ["gemini-2.5-pro", "gemini-2.5-flash"],
      "usedPercent": 35.0
    },
    {
      "id": "claude-via-agy",
      "name": "Antigravity Claude Pool",
      "models": ["claude-sonnet-agy"],
      "remainingPercent": 80.0,
      "windowDurationSecs": 604800,
      "windowLabel": "7d",
      "resetsAt": 1800604800
    }
  ],
  "credits": {"unit": "ai_credits", "remaining": 900.0, "total": 1000.0},
  "pay_as_you_go": {"currency": "USD", "period": "monthly", "spent": 6.4, "limit": 50.0}
}"#,
    )
    .unwrap();

    let q_studio = env.ok(&["account", "quota", "studio", "--refresh"]);
    let s = &q_studio["accounts"][0];
    assert_eq!(s["status"], "ok");
    let lims = s["limits"].as_array().unwrap();
    assert_eq!(
        lims.len(),
        2,
        "duplicate shared model pool must only be recorded once"
    );
    assert_eq!(lims[0]["id"], "antigravity:gemini-pro-pool");
    assert_eq!(lims[0]["measurement"]["used_pct"], 35.0);
    assert_eq!(lims[0]["measurement"]["remaining_pct"], 65.0);
    assert_eq!(lims[1]["id"], "antigravity:claude-via-agy");
    assert_eq!(lims[1]["measurement"]["used_pct"], 20.0);
    assert_eq!(lims[1]["measurement"]["remaining_pct"], 80.0);
    assert_eq!(s["credits"][0]["remaining"], 900.0);
    assert_eq!(s["spend"][0]["spent"], 6.4);

    // Standalone `gemini-cli` does NOT inherit Antigravity's quota even for the same model name!
    let q_gcli = env.ok(&["account", "quota", "gcli", "--refresh"]);
    assert_eq!(q_gcli["accounts"][0]["status"], "no_data");
    assert!(q_gcli["accounts"][0].get("limits").is_none());

    // 2. Single model group + exhausted pool.
    fs::write(
        &resp_file,
        r#"{
  "account": {"email": "personal@example.test", "plan": "individual"},
  "observed_at_ms": 1800000005000,
  "groups": [
    {"id": "only-pool", "name": "Gemini", "models": ["gemini-2.5-pro"], "usedPercent": 100.0}
  ]
}"#,
    )
    .unwrap();
    let q_pers = env.ok(&["account", "quota", "personal", "--refresh"]);
    assert_eq!(q_pers["accounts"][0]["status"], "exhausted");
    assert_eq!(q_pers["accounts"][0]["limits"].as_array().unwrap().len(), 1);
    assert_eq!(q_pers["accounts"][0]["limits"][0]["exhausted"], true);

    // 3. Incomplete data reports `partial`.
    fs::write(
        &resp_file,
        r#"{
  "account": {"email": "personal@example.test"},
  "groups": [
    {"id": "known-pool", "name": "Known", "usedPercent": 10.0},
    {"id": "missing-pct", "name": "Pending"}
  ]
}"#,
    )
    .unwrap();
    let q_part = env.ok(&["account", "quota", "personal", "--refresh"]);
    assert_eq!(q_part["accounts"][0]["status"], "partial");

    // 4. Incompatible agy version (unknown --json flag or plain text table) reports `unsupported`.
    fs::write(&mode_file, "old_flag").unwrap();
    let q_old = env.ok(&["account", "quota", "personal", "--refresh"]);
    assert_eq!(q_old["accounts"][0]["status"], "unsupported");

    fs::write(&mode_file, "plain_text").unwrap();
    let q_txt = env.ok(&["account", "quota", "personal", "--refresh"]);
    assert_eq!(q_txt["accounts"][0]["status"], "unsupported");
}
