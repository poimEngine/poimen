//! End-to-end offline tests for Claude Code profile isolation, 5h/7d rate limits,
//! API-key separation, identity mismatch blocking, and opt-in statusLine chaining (#477).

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

struct ClaudeEnv {
    root: PathBuf,
    runtime: PathBuf,
    xdg: PathBuf,
    bin: PathBuf,
    daemon: Child,
}

impl ClaudeEnv {
    fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("p-c477-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let runtime = root.join("run");
        let xdg = root.join("xdg");
        let bin = root.join("bin");
        let state = root.join("state");
        for d in [&runtime, &xdg, &bin, &state] {
            private_dir(d);
        }

        // Simulated `claude` CLI answering `auth status --json` per CLAUDE_CONFIG_DIR.
        let claude = bin.join("claude");
        fs::write(
            &claude,
            r#"#!/bin/sh
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  if [ -f "$CLAUDE_CONFIG_DIR/auth.json" ]; then
    cat "$CLAUDE_CONFIG_DIR/auth.json"
    exit 0
  fi
  echo '{"loggedIn":false}'
  exit 0
fi
exit 0
"#,
        )
        .unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();

        private_dir(&xdg.join("poimen"));
        fs::write(
            xdg.join("poimen/config.toml"),
            format!(
                "schema_version = 1\n[vendors.claude]\ncommand = {:?}\nargs = []\n",
                claude.display().to_string()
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
            .env_remove("CLAUDE_CONFIG_DIR")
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
            .env_remove("CLAUDE_CONFIG_DIR")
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

    fn err_code(&self, args: &[&str]) -> String {
        let out = self.cli(args);
        assert!(!out.status.success(), "{args:?} should fail");
        let v: Value = serde_json::from_slice(&out.stderr).unwrap();
        v["error"]["code"].as_str().unwrap().to_owned()
    }
}

impl Drop for ClaudeEnv {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn claude_isolates_subscription_and_api_profiles_preserves_5h_without_7d_and_chains_statusline() {
    let env = ClaudeEnv::start("full");

    // 1. Personal subscription profile with BOTH 5h and 7d windows + separate monetary extra_usage.
    let p_personal = env.root.join("profiles/personal");
    private_dir(&p_personal);
    fs::write(
        p_personal.join("auth.json"),
        r#"{"loggedIn":true,"email":"me@personal.test","orgId":"org-p","authMethod":"subscription"}"#,
    )
    .unwrap();
    // Pre-existing custom user statusLine in settings.json.
    let custom_out = env.root.join("custom-statusline.out");
    fs::write(
        p_personal.join("settings.json"),
        serde_json::json!({
            "theme": "dark",
            "statusLine": {
                "type": "command",
                "command": format!("cat > {}", custom_out.display())
            }
        })
        .to_string(),
    )
    .unwrap();

    // 2. Work subscription profile with ONLY 5h (missing 7d) + distinct reset.
    let p_work_partial = env.root.join("profiles/work-partial");
    private_dir(&p_work_partial);
    fs::write(
        p_work_partial.join("auth.json"),
        r#"{"loggedIn":true,"email":"dev@work.test","orgId":"org-w","authMethod":"subscription"}"#,
    )
    .unwrap();
    fs::write(
        p_work_partial.join("poimen-statusline.json"),
        r#"{"observed_at_ms":1800000000000,"rate_limits":{"five_hour":{"used_percentage":42.0,"resets_at":1800018000}}}"#,
    )
    .unwrap();

    // 3. Two API-key work profiles with the SAME ACP label ("Anthropic API key").
    let p_api_1 = env.root.join("profiles/api-1");
    let p_api_2 = env.root.join("profiles/api-2");
    private_dir(&p_api_1);
    private_dir(&p_api_2);
    for (dir, org, cost) in [(&p_api_1, "org-api-1", 4.5), (&p_api_2, "org-api-2", 19.75)] {
        fs::write(
            dir.join("auth.json"),
            format!(
                r#"{{"loggedIn":true,"accountId":"Anthropic API key","orgId":"{org}","authMethod":"api_key"}}"#
            ),
        )
        .unwrap();
        fs::write(
            dir.join("poimen-statusline.json"),
            format!(r#"{{"observed_at_ms":1800000000000,"cost":{{"total_cost_usd":{cost}}}}}"#),
        )
        .unwrap();
    }

    // 4. Logged-out profile.
    let p_logged_out = env.root.join("profiles/logged-out");
    private_dir(&p_logged_out);
    fs::write(p_logged_out.join("auth.json"), r#"{"loggedIn":false}"#).unwrap();

    // Register all accounts.
    env.ok(&[
        "account",
        "add",
        "claude",
        "personal",
        "--profile",
        p_personal.to_str().unwrap(),
        "--access",
        "subscription",
        "--default",
    ]);
    env.ok(&[
        "account",
        "add",
        "claude",
        "work",
        "--profile",
        p_work_partial.to_str().unwrap(),
        "--access",
        "subscription",
    ]);
    env.ok(&[
        "account",
        "add",
        "claude",
        "api1",
        "--profile",
        p_api_1.to_str().unwrap(),
        "--access",
        "api_key",
    ]);
    env.ok(&[
        "account",
        "add",
        "claude",
        "api2",
        "--profile",
        p_api_2.to_str().unwrap(),
        "--access",
        "api_key",
    ]);
    env.ok(&[
        "account",
        "add",
        "claude",
        "loggedout",
        "--profile",
        p_logged_out.to_str().unwrap(),
        "--access",
        "subscription",
    ]);

    // Before installing statusLine or receiving first response: personal reports NoData cleanly.
    let pre = env.ok(&["account", "quota", "personal", "--refresh"]);
    assert_eq!(pre["accounts"][0]["status"], "no_data");
    assert!(
        pre["accounts"][0]["limits"].is_null()
            || pre["accounts"][0]["limits"].as_array().unwrap().is_empty()
    );

    // Opt-in bridge requires --yes confirmation.
    assert_eq!(
        env.err_code(&["account", "claude-statusline", "install", "personal"]),
        "confirmation_required"
    );
    let installed = env.ok(&[
        "account",
        "claude-statusline",
        "install",
        "personal",
        "--yes",
    ]);
    let bridge_path = installed["bridge"].as_str().unwrap();

    // Simulate Claude Code invoking the installed statusLine bridge with official JSON on stdin.
    let payload = r#"{"rate_limits":{"five_hour":{"used_percentage":62.0,"resets_at":1800006000},"seven_day":{"used_percentage":28.0,"resets_at":1800259200}},"extra_usage":{"used_usd":7.5,"limit_usd":50.0,"currency":"USD","period":"monthly"}}"#;
    let mut bridge_proc = Command::new(bridge_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write;
    bridge_proc
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    assert!(bridge_proc.wait().unwrap().success());
    // Original user statusLine command received the full payload intact!
    assert_eq!(fs::read_to_string(&custom_out).unwrap(), payload);

    // Query personal quota: 5h = 62%/38%, 7d = 28%/72%, extra_usage kept separate in spend!
    let personal_q = env.ok(&["account", "quota", "personal", "--refresh"]);
    let pq = &personal_q["accounts"][0];
    assert_eq!(pq["status"], "ok");
    let plims = pq["limits"].as_array().unwrap();
    assert_eq!(plims.len(), 2);
    assert_eq!(plims[0]["id"], "five_hour");
    assert_eq!(plims[0]["measurement"]["used_pct"], 62.0);
    assert_eq!(plims[0]["measurement"]["remaining_pct"], 38.0);
    assert_eq!(plims[1]["id"], "seven_day");
    assert_eq!(plims[1]["measurement"]["used_pct"], 28.0);
    assert_eq!(plims[1]["measurement"]["remaining_pct"], 72.0);
    assert_eq!(pq["spend"][0]["spent"], 7.5);
    assert_eq!(pq["spend"][0]["limit"], 50.0);

    // Missing 7d keeps 5h visible with status: partial!
    let work_q = env.ok(&["account", "quota", "work", "--refresh"]);
    let wq = &work_q["accounts"][0];
    assert_eq!(wq["status"], "partial");
    assert_eq!(wq["limits"].as_array().unwrap().len(), 1);
    assert_eq!(wq["limits"][0]["id"], "five_hour");
    assert_eq!(wq["limits"][0]["measurement"]["used_pct"], 42.0);

    // Two API-key accounts with identical ACP label stay separate and NEVER convert cost into plan %.
    let api1_q = env.ok(&["account", "quota", "api1", "--refresh"]);
    let api2_q = env.ok(&["account", "quota", "api2", "--refresh"]);
    assert_eq!(api1_q["accounts"][0]["spend"][0]["spent"], 4.5);
    assert_eq!(api2_q["accounts"][0]["spend"][0]["spent"], 19.75);
    assert!(api1_q["accounts"][0].get("limits").is_none());
    assert!(api2_q["accounts"][0].get("limits").is_none());
    assert_ne!(
        api1_q["accounts"][0]["identity_fingerprint"],
        api2_q["accounts"][0]["identity_fingerprint"]
    );

    // Logged-out profile blocks attribution cleanly.
    let lo_q = env.ok(&["account", "quota", "loggedout", "--refresh"]);
    assert_eq!(lo_q["accounts"][0]["status"], "unavailable");

    // Identity mismatch between auth status and snapshot blocks attribution!
    fs::write(
        p_work_partial.join("poimen-statusline.json"),
        r#"{"identity_fingerprint":"wrong-fp-999","observed_at_ms":1800000000000,"rate_limits":{"five_hour":{"used_percentage":10.0}}}"#,
    )
    .unwrap();
    let mismatch_q = env.ok(&["account", "quota", "work", "--refresh"]);
    assert_eq!(mismatch_q["accounts"][0]["status"], "unavailable");
    assert!(mismatch_q["accounts"][0].get("limits").is_none());

    // Removing the bridge restores the user's original custom statusLine and theme!
    env.ok(&["account", "claude-statusline", "remove", "personal"]);
    let restored: Value =
        serde_json::from_str(&fs::read_to_string(p_personal.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(restored["theme"], "dark");
    assert_eq!(
        restored["statusLine"]["command"],
        format!("cat > {}", custom_out.display())
    );
}
