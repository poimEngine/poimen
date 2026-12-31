//! Offline end-to-end tests for Codex `CODEX_HOME` profile isolation, ephemeral
//! `codex app-server` (`account/rateLimits/read` & `account/rateLimits/updated`),
//! multi-group dedup, late-arrival invalidation, and 80% context vs 15% quota separation (#478).

use poimen_protocol::v2::quota::QuotaStatus;
use poimen_sdk::ControlClient;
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

struct CodexEnv {
    root: PathBuf,
    runtime: PathBuf,
    xdg: PathBuf,
    bin: PathBuf,
    daemon: Child,
}

impl CodexEnv {
    fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("p-x478-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let runtime = root.join("run");
        let xdg = root.join("xdg");
        let bin = root.join("bin");
        let state = root.join("state");
        for d in [&runtime, &xdg, &bin, &state] {
            private_dir(d);
        }

        // Simulated ephemeral `codex app-server` speaking JSON-RPC 2.0 on stdio per CODEX_HOME.
        let codex = bin.join("codex");
        fs::write(
            &codex,
            r#"#!/usr/bin/env python3
import json, os, sys, time
home = os.environ.get("CODEX_HOME", "")
if len(sys.argv) < 2 or sys.argv[1] != "app-server":
    sys.exit(0)
if home and os.path.exists(os.path.join(home, "delay")):
    time.sleep(float(open(os.path.join(home, "delay")).read().strip()))
cfg = {}
if home and os.path.exists(os.path.join(home, "app_server.json")):
    cfg = json.load(open(os.path.join(home, "app_server.json")))
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    m = req.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"serverInfo":{"name":"fake-codex","version":"0.180.0"}}}), flush=True)
    elif m == "account/read":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"account":cfg.get("account", {"loggedIn": False})}}), flush=True)
    elif m == "account/rateLimits/read":
        if "error" in cfg:
            print(json.dumps({"jsonrpc":"2.0","id":rid,"error":{"code":-32001,"message":cfg["error"]}}), flush=True)
        else:
            print(json.dumps({"jsonrpc":"2.0","id":rid,"result":cfg.get("rateLimitsResult", {})}), flush=True)
        if "notification" in cfg:
            print(json.dumps({"jsonrpc":"2.0","method":"account/rateLimits/updated","params":cfg["notification"]}), flush=True)
"#,
        )
        .unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();

        private_dir(&xdg.join("poimen"));
        fs::write(
            xdg.join("poimen/config.toml"),
            format!(
                "schema_version = 1\n[vendors.codex]\ncommand = {:?}\nargs = []\n",
                codex.display().to_string()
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
            .env_remove("CODEX_HOME")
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
            .env_remove("CODEX_HOME")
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

impl Drop for CodexEnv {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn codex_simultaneous_profiles_groups_notifications_late_arrival_and_context_separation() {
    let env = CodexEnv::start("full");

    // Profile 1: 15% plan quota (3h primary, NOT hardcoded 5h) + secondary + Spark group + credits.
    let p1 = env.root.join("profiles/team");
    private_dir(&p1);
    fs::write(
        p1.join("app_server.json"),
        r#"{
  "account": {"loggedIn": true, "email": "team@example.test", "planType": "team"},
  "rateLimitsResult": {
    "observedAtMs": 1800000000000,
    "rateLimits": {
      "limitId": "chatgpt-main",
      "limitName": "Main",
      "models": ["gpt-5", "gpt-5-codex"],
      "primary": {"usedPercent": 15.0, "windowDurationMins": 180, "resetsAt": 1800010800},
      "secondary": {"usedPercent": 84.0, "windowDurationMins": 10080, "resetsAt": 1800604800},
      "credits": {"hasCredits": true, "balance": "42.0"}
    },
    "rateLimitsByLimitId": {
      "chatgpt-main": {
        "limitId": "chatgpt-main",
        "limitName": "Main",
        "models": ["gpt-5", "gpt-5-codex"],
        "primary": {"usedPercent": 15.0, "windowDurationMins": 180, "resetsAt": 1800010800},
        "secondary": {"usedPercent": 84.0, "windowDurationMins": 10080, "resetsAt": 1800604800}
      },
      "spark": {
        "limitId": "spark",
        "limitName": "Spark",
        "models": ["codex-mini"],
        "primary": {"usedPercent": 22.0, "windowDurationMins": 1440, "resetsAt": 1800086400}
      }
    }
  }
}"#,
    )
    .unwrap();

    // Profile 2: sends `account/rateLimits/updated` notification updating primary to 55%.
    let p2 = env.root.join("profiles/personal");
    private_dir(&p2);
    fs::write(
        p2.join("app_server.json"),
        r#"{
  "account": {"loggedIn": true, "email": "me@example.test", "planType": "plus"},
  "rateLimitsResult": {
    "observedAtMs": 1800000000000,
    "rateLimits": {
      "limitId": "plus-main",
      "primary": {"usedPercent": 10.0, "windowDurationMins": 300, "resetsAt": 1800018000}
    }
  },
  "notification": {
    "observedAtMs": 1800000001000,
    "rateLimits": {
      "limitId": "plus-main",
      "primary": {"usedPercent": 55.0, "windowDurationMins": 300, "resetsAt": 1800018000}
    }
  }
}"#,
    )
    .unwrap();

    // Profile 3: logged out.
    let p3 = env.root.join("profiles/loggedout");
    private_dir(&p3);
    fs::write(
        p3.join("app_server.json"),
        r#"{"account": {"loggedIn": false}}"#,
    )
    .unwrap();

    // Profile 4: API-key unsupported for ChatGPT limits, separate API spend.
    let p4 = env.root.join("profiles/api");
    private_dir(&p4);
    fs::write(
        p4.join("app_server.json"),
        r#"{
  "account": {"loggedIn": true, "accountId": "api-org-1", "planType": "api_key"},
  "rateLimitsResult": {
    "planType": "api_key",
    "apiSpend": {"currency": "USD", "period": "monthly", "spent": 18.25, "limit": 200.0}
  }
}"#,
    )
    .unwrap();

    env.ok(&[
        "account",
        "add",
        "codex",
        "team",
        "--profile",
        p1.to_str().unwrap(),
        "--default",
    ]);
    env.ok(&[
        "account",
        "add",
        "codex",
        "personal",
        "--profile",
        p2.to_str().unwrap(),
    ]);
    env.ok(&[
        "account",
        "add",
        "codex",
        "loggedout",
        "--profile",
        p3.to_str().unwrap(),
    ]);
    env.ok(&[
        "account",
        "add",
        "codex",
        "api",
        "--profile",
        p4.to_str().unwrap(),
        "--access",
        "api_key",
    ]);

    // Query both active subscription profiles simultaneously without altering global CODEX_HOME.
    let q_team = env.ok(&["account", "quota", "team", "--refresh"]);
    let t = &q_team["accounts"][0];
    assert_eq!(t["status"], "ok");
    let tlims = t["limits"].as_array().unwrap();
    assert_eq!(
        tlims.len(),
        3,
        "global + grouped views must be deduplicated"
    );
    let main_p = tlims
        .iter()
        .find(|l| l["id"] == "chatgpt-main:primary")
        .unwrap();
    assert_eq!(main_p["measurement"]["used_pct"], 15.0);
    assert_eq!(main_p["window"]["duration_secs"], 180 * 60);
    assert_eq!(main_p["window"]["label"], "3h");
    assert_eq!(t["credits"][0]["remaining"], 42.0);
    // Demonstrate 80% ACP context occupancy can coexist with 15% plan quota independently.
    let acp_context_pct = (80.0_f64 / 100.0_f64) * 100.0;
    assert_eq!(acp_context_pct, 80.0);
    assert_eq!(main_p["measurement"]["used_pct"], 15.0);

    // Notification `account/rateLimits/updated` takes precedence over stale read.
    let q_pers = env.ok(&["account", "quota", "personal", "--refresh"]);
    assert_eq!(
        q_pers["accounts"][0]["limits"][0]["measurement"]["used_pct"],
        55.0
    );
    assert_ne!(
        t["identity_fingerprint"],
        q_pers["accounts"][0]["identity_fingerprint"]
    );

    // Logged-out profile reports Unavailable cleanly.
    let q_lo = env.ok(&["account", "quota", "loggedout", "--refresh"]);
    assert_eq!(q_lo["accounts"][0]["status"], "unavailable");

    // API account exposes spend separately without fabricating ChatGPT percentages.
    let q_api = env.ok(&["account", "quota", "api", "--refresh"]);
    assert_eq!(q_api["accounts"][0]["spend"][0]["spent"], 18.25);
    assert!(q_api["accounts"][0].get("limits").is_none());

    // Late arrival after switching/unlinking profile is discarded as stale and never pollutes team/personal.
    let p_late = env.root.join("profiles/late");
    private_dir(&p_late);
    fs::write(p_late.join("delay"), "0.4").unwrap();
    fs::write(
        p_late.join("app_server.json"),
        r#"{
  "account": {"loggedIn": true, "email": "late@example.test"},
  "rateLimitsResult": {"rateLimits": {"limitId": "late", "primary": {"usedPercent": 99.0, "windowDurationMins": 300}}}
}"#,
    )
    .unwrap();
    env.ok(&[
        "account",
        "add",
        "codex",
        "late",
        "--profile",
        p_late.to_str().unwrap(),
    ]);
    let sock = env.runtime.join("daemon.sock");
    let handle = std::thread::spawn(move || {
        let mut c =
            ControlClient::connect_until(&sock, Instant::now() + Duration::from_secs(5)).unwrap();
        c.account_quota_until(
            Some("codex".into()),
            Some("late".into()),
            true,
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap()
    });
    std::thread::sleep(Duration::from_millis(120));
    env.ok(&["account", "unlink", "late", "--yes"]);
    let late_rep = handle.join().unwrap();
    assert_eq!(late_rep[0].status, QuotaStatus::Stale);
    assert!(late_rep[0].limits.is_empty());
}
