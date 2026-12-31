//! End-to-end tests for per-account quota exposure in daemon, SDK and CLI (#475).
//! Covers: accounts without threads, 32/100 exact %, 0% real vs unknown vs invalid,
//! multiple simultaneous windows & shared model groups, independent credits/spend,
//! shared cache preserving original observation age, concurrent refresh deduplication,
//! retry-after respect, stale fallback on failure, and cache invalidation on identity/profile switch.

use poimen_protocol::v2::quota::{MeasurementState, QuotaStatus, WindowKind};
use poimen_sdk::ControlClient;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn private_dir(p: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .unwrap();
}

struct QuotaEnv {
    root: PathBuf,
    runtime: PathBuf,
    xdg: PathBuf,
    bin: PathBuf,
    daemon: Child,
}

impl QuotaEnv {
    fn start(tag: &str, claude_script: &str) -> Self {
        let root = std::env::temp_dir().join(format!("p-q475-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let runtime = root.join("run");
        let xdg = root.join("xdg");
        let bin = root.join("bin");
        let state = root.join("state");
        for d in [&runtime, &xdg, &bin, &state] {
            private_dir(d);
        }
        let claude = bin.join("claude");
        fs::write(&claude, claude_script).unwrap();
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

    fn ok_json(&self, args: &[&str]) -> Value {
        let out = self.cli(args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn profile(&self, name: &str, payload: &str) -> PathBuf {
        let dir = self.root.join("profiles").join(name);
        private_dir(&dir);
        fs::write(dir.join("quota.json"), payload).unwrap();
        dir
    }

    fn sdk(&self) -> ControlClient {
        ControlClient::connect_until(
            &self.runtime.join("daemon.sock"),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap()
    }
}

impl Drop for QuotaEnv {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn quota_exposes_exact_percentages_windows_cache_dedup_stale_and_identity_invalidation() {
    // Fake claude reads `<CLAUDE_CONFIG_DIR>/quota.json`, increments a per-profile call counter,
    // optionally sleeps if `<CLAUDE_CONFIG_DIR>/delay` exists, and fails if `<CLAUDE_CONFIG_DIR>/fail` exists.
    let script = r#"#!/bin/sh
dir="$CLAUDE_CONFIG_DIR"
if [ -n "$dir" ]; then
  count_file="$dir/calls"
  n=$(cat "$count_file" 2>/dev/null || echo 0)
  echo $((n + 1)) > "$count_file"
  if [ -f "$dir/delay" ]; then
    sleep "$(cat "$dir/delay")"
  fi
  if [ -f "$dir/fail" ]; then
    cat "$dir/fail"
    exit 1
  fi
  if [ -f "$dir/quota.json" ]; then
    cat "$dir/quota.json"
    exit 0
  fi
fi
exit 0
"#;
    let env = QuotaEnv::start("full", script);

    let p_work = env.profile(
        "work",
        r#"{
  "identity_fingerprint": "fp-work-1",
  "source": "provider_cli",
  "observed_at_ms": 1700000000000,
  "ttl_secs": 300,
  "limits": [
    {
      "id": "5h_shared",
      "model_group": "claude-4",
      "models": ["sonnet", "opus"],
      "window": {"kind": "rolling", "duration_secs": 18000, "label": "5h", "resets_at_ms": 1700018000000},
      "unit": "requests",
      "used": 32,
      "total": 100
    },
    {
      "id": "5h_shared",
      "model_group": "claude-4",
      "models": ["sonnet", "opus"],
      "window": {"kind": "rolling", "duration_secs": 18000, "label": "5h"},
      "unit": "requests",
      "used": 32,
      "total": 100
    },
    {
      "id": "7d_zero",
      "window": {"kind": "fixed", "duration_secs": 604800, "label": "weekly", "resets_at_ms": 1700604800000},
      "unit": "percent",
      "used_pct": 0.0
    },
    {
      "id": "mystery_unknown",
      "window": {"kind": "unknown"},
      "unit": "unknown"
    },
    {
      "id": "broken_value",
      "window": {"kind": "fixed", "duration_secs": 3600, "label": "1h"},
      "unit": "requests",
      "used": 10,
      "total": 0
    }
  ],
  "credits": [{"id": "prepaid", "unit": "credits", "remaining": 250.0, "total": 500.0}],
  "spend": [{"id": "monthly_usd", "currency": "USD", "period": "monthly", "spent": 14.25, "limit": 100.0}]
}"#,
    );
    let p_empty = env.profile("empty", "");

    env.ok_json(&[
        "account",
        "add",
        "claude",
        "work",
        "--profile",
        p_work.to_str().unwrap(),
        "--default",
    ]);
    env.ok_json(&[
        "account",
        "add",
        "claude",
        "empty",
        "--profile",
        p_empty.to_str().unwrap(),
    ]);

    // 1. Account with NO threads can be queried via CLI and SDK.
    let cli_out = env.ok_json(&["account", "quota", "work"]);
    assert_eq!(cli_out["ok"], true);
    let w = &cli_out["accounts"][0];
    assert_eq!(w["alias"], "work");
    assert_eq!(w["status"], "ok");
    assert_eq!(w["observed_at_ms"], 1_700_000_000_000i64);
    assert!(w["age_secs"].as_u64().unwrap() > 0);
    // Shared limit recorded only ONCE even though payload duplicated its id.
    let limits = w["limits"].as_array().unwrap();
    assert_eq!(limits.len(), 4);
    assert_eq!(limits[0]["id"], "5h_shared");
    assert_eq!(limits[0]["measurement"]["used_pct"], 32.0);
    assert_eq!(limits[0]["measurement"]["remaining_pct"], 68.0);
    assert_eq!(limits[0]["models"], serde_json::json!(["sonnet", "opus"]));
    // 0% real preserved!
    assert_eq!(limits[1]["id"], "7d_zero");
    assert_eq!(limits[1]["measurement"]["state"]["kind"], "known");
    assert_eq!(limits[1]["measurement"]["used_pct"], 0.0);
    assert_eq!(limits[1]["measurement"]["remaining_pct"], 100.0);
    // Unknown stays unknown!
    assert_eq!(limits[2]["id"], "mystery_unknown");
    assert_eq!(limits[2]["measurement"]["state"]["kind"], "unknown");
    assert!(limits[2]["measurement"].get("used_pct").is_none());
    // Invalid (total == 0) is marked invalid!
    assert_eq!(limits[3]["id"], "broken_value");
    assert_eq!(limits[3]["measurement"]["state"]["kind"], "invalid");
    // Independent credits & spend preserved.
    assert_eq!(w["credits"][0]["remaining"], 250.0);
    assert_eq!(w["spend"][0]["currency"], "USD");
    assert_eq!(w["spend"][0]["spent"], 14.25);

    // 2. Shared cache between clients: SDK read hits cache without re-running probe
    //    and preserves the original observed_at_ms!
    let mut sdk = env.sdk();
    let reps = sdk
        .account_quota_until(
            Some("claude".into()),
            Some("work".into()),
            false,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reps.len(), 1);
    assert_eq!(reps[0].observed_at_ms, Some(1_700_000_000_000));
    assert_eq!(reps[0].limits[0].window.kind, WindowKind::Rolling);
    assert_eq!(reps[0].limits[0].window.duration_secs, Some(18_000));
    assert_eq!(reps[0].limits[1].measurement.used_pct, Some(0.0));
    assert_eq!(
        reps[0].limits[2].measurement.state,
        MeasurementState::Unknown
    );
    assert_eq!(
        fs::read_to_string(p_work.join("calls")).unwrap().trim(),
        "1",
        "second client must read from shared cache"
    );

    // Empty profile reports NoData cleanly.
    let empty_reps = sdk
        .account_quota_until(
            Some("claude".into()),
            Some("empty".into()),
            false,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(empty_reps[0].status, QuotaStatus::NoData);

    // 3. Concurrent refresh deduplication: two clients call refresh=true at the same time
    //    while the probe takes 0.4s -> probe must run only ONCE more (calls == 2).
    fs::write(p_work.join("delay"), "0.4").unwrap();
    let sock = env.runtime.join("daemon.sock");
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let s = sock.clone();
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut c =
                ControlClient::connect_until(&s, Instant::now() + Duration::from_secs(5)).unwrap();
            b.wait();
            c.account_quota_until(
                Some("claude".into()),
                Some("work".into()),
                true,
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
        }));
    }
    for h in handles {
        let res = h.join().unwrap();
        assert_eq!(res[0].status, QuotaStatus::Ok);
    }
    fs::remove_file(p_work.join("delay")).unwrap();
    assert_eq!(
        fs::read_to_string(p_work.join("calls")).unwrap().trim(),
        "2",
        "concurrent refresh calls must deduplicate into one provider probe"
    );

    // 4. Refresh failure marks previous reading stale, retains original observed_at_ms,
    //    and respects provider retry_after_secs so immediate follow-up refresh does not re-probe.
    fs::write(
        p_work.join("fail"),
        r#"{"error": "rate limited", "retry_after_secs": 120}"#,
    )
    .unwrap();
    let stale_rep = sdk
        .account_quota_until(
            Some("claude".into()),
            Some("work".into()),
            true,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(stale_rep[0].status, QuotaStatus::Stale);
    assert!(stale_rep[0].stale);
    assert_eq!(stale_rep[0].observed_at_ms, Some(1_700_000_000_000));
    assert!(stale_rep[0].retry_after_secs.unwrap_or(0) > 0);
    let calls_after_fail: u32 = fs::read_to_string(p_work.join("calls"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Immediate retry must honor retry_after_secs without invoking the provider again.
    let retry_blocked = sdk
        .account_quota_until(
            Some("claude".into()),
            Some("work".into()),
            true,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    assert!(retry_blocked[0].stale);
    assert_eq!(
        fs::read_to_string(p_work.join("calls"))
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap(),
        calls_after_fail,
        "retry_after_secs must prevent hammering the provider"
    );

    // 5. Late arrival after account profile/unlink switch is discarded and never pollutes cache.
    fs::remove_file(p_work.join("fail")).unwrap();
    // Create a third account whose probe delays 0.4s, and unlink it mid-probe!
    let p_race = env.profile(
        "race",
        r#"{"identity_fingerprint":"fp-race","observed_at_ms":1700000000000,"limits":[{"id":"5h","window":{"kind":"rolling","duration_secs":18000},"unit":"percent","used_pct":50.0}]}"#,
    );
    fs::write(p_race.join("delay"), "0.4").unwrap();
    env.ok_json(&[
        "account",
        "add",
        "claude",
        "race",
        "--profile",
        p_race.to_str().unwrap(),
    ]);
    let sock2 = env.runtime.join("daemon.sock");
    let race_handle = std::thread::spawn(move || {
        let mut c =
            ControlClient::connect_until(&sock2, Instant::now() + Duration::from_secs(5)).unwrap();
        c.account_quota_until(
            Some("claude".into()),
            Some("race".into()),
            true,
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap()
    });
    std::thread::sleep(Duration::from_millis(120));
    env.ok_json(&["account", "unlink", "race", "--yes"]);
    let late = race_handle.join().unwrap();
    assert_eq!(
        late[0].status,
        QuotaStatus::Stale,
        "late result after account unlink must be discarded as stale"
    );
    assert!(
        late[0].limits.is_empty(),
        "stale late result must not carry old account limits"
    );
}

#[test]
fn native_metadata_and_models_are_scoped_to_the_selected_profile() {
    let env = QuotaEnv::start("native", "#!/bin/sh\nexit 1");
    let codex = env.bin.join("codex");
    fs::write(
        &codex,
        r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
assert sys.argv[1:] == ["app-server"]
profile = Path(os.environ["CODEX_HOME"])
def expect(method):
    msg = json.loads(input())
    assert msg["method"] == method
    return msg
def reply(msg, result):
    print(json.dumps({"id":msg["id"], "result":result}), flush=True)
reply(expect("initialize"), {"userAgent":"fixture"})
expect("initialized")
reply(expect("account/read"), {"account":{"type":"chatgpt" if profile.name == "sub" else "apiKey"}})
m = expect("model/list")
assert not m["params"]["includeHidden"]
reply(m, {"data":[{"model":"hidden","hidden":True},{"model":"first"}],"nextCursor":"second"})
m = expect("model/list")
assert m["params"]["cursor"] == "second"
reply(m, {"data":[{"model":profile.name},{"model":"first"}],"nextCursor":None})
"#,
    )
    .unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();
    for (alias, access) in [("sub", "subscription"), ("api", "api_key")] {
        let profile = env.profile(alias, "{}");
        env.ok_json(&[
            "account",
            "add",
            "codex",
            alias,
            "--access",
            access,
            "--profile",
            profile.to_str().unwrap(),
        ]);
    }
    let rows = env.ok_json(&["account", "capabilities"]);
    let rows = rows["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert!(!row.to_string().contains(env.root.to_str().unwrap()));
        assert!(row.get("profile").is_none());
        let alias = row["alias"].as_str().unwrap();
        assert_eq!(row["backend"], "codex-acp");
        let features = row["features"].as_array().unwrap();
        assert_eq!(features.iter().any(|v| v == "device_login"), alias == "sub");
        let mut expected = vec!["first", alias];
        expected.sort_unstable();
        let models = env.ok_json(&["account", "models", alias]);
        assert_eq!(models["models"], serde_json::json!(expected));
    }
    let profile = env.profile("wrong", "{}");
    env.ok_json(&[
        "account",
        "add",
        "codex",
        "wrong",
        "--access",
        "subscription",
        "--profile",
        profile.to_str().unwrap(),
    ]);
    let output = env.cli(&["account", "models", "wrong"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("account_login_required"));
}

#[test]
fn claude_catalog_checks_the_active_billing_identity_before_reading_session_options() {
    let env = QuotaEnv::start("claude-catalog", "#!/bin/sh\nexit 1");
    let adapter = env.bin.join("claude-agent-acp");
    fs::write(&adapter, r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

assert "--hide-claude-auth" in sys.argv[1:]
profile = Path(os.environ["CLAUDE_CONFIG_DIR"])
def respond(method, result):
    request = json.loads(input())
    assert request["method"] == method
    if method == "session/options":
        assert Path(request["params"]["cwd"]).is_absolute()
        (profile / "options-read").touch()
    print(json.dumps({"jsonrpc":"2.0", "id":request["id"], "result":result}), flush=True)

respond("initialize", {"protocolVersion":1,"agentCapabilities":{"auth":{"status":{}}, "sessionCapabilities":{"options":{}}}})
identities = {"api":("api_key","Claude"), "cloud":("external","AWS Bedrock"), "personal":("subscription","Claude"), "external":("external","Unknown gateway")}
kind, label = identities[profile.name]
respond("auth/status", {"state":"authenticated", "accounts":[{"active":True, "label":label, "_meta":{"claudeCode":{"kind":kind}}}]})
respond("session/options", {"configOptions":[{"id":"model", "category":"model", "type":"select", "options":[{"group":"catalog", "options":[{"value":"claude-fast"}, {"value":"claude-fast"}, {"value":"claude-deep"}]}]}]})
"#).unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    for (alias, access, allowed) in [
        ("api", "api_key", true),
        ("cloud", "cloud", true),
        ("personal", "api_key", false),
        ("external", "cloud", false),
    ] {
        let profile = env.profile(alias, "{}");
        env.ok_json(&[
            "account",
            "add",
            "claude",
            alias,
            "--access",
            access,
            "--profile",
            profile.to_str().unwrap(),
        ]);
        let request = env.cli(&["account", "models", alias]);
        assert_eq!(
            request.status.success(),
            allowed,
            "{}",
            String::from_utf8_lossy(&request.stderr)
        );
        assert_eq!(profile.join("options-read").exists(), allowed);
        if allowed {
            let data: Value = serde_json::from_slice(&request.stdout).unwrap();
            assert_eq!(
                data["models"],
                serde_json::json!(["claude-deep", "claude-fast"])
            );
        } else {
            assert!(String::from_utf8_lossy(&request.stderr).contains("claude_api_auth_required"));
        }
    }
}
