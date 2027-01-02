//! End-to-end tests for historical account usage and quota samples (#476).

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

struct HistEnv {
    root: PathBuf,
    runtime: PathBuf,
    xdg: PathBuf,
    bin: PathBuf,
    daemon: Child,
}

impl HistEnv {
    fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("p-h476-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let runtime = root.join("run");
        let xdg = root.join("xdg");
        let bin = root.join("bin");
        let state = root.join("state");
        for d in [&runtime, &xdg, &bin, &state] {
            private_dir(d);
        }
        let claude = bin.join("claude");
        fs::write(
            &claude,
            "#!/bin/sh\nif [ -f \"$CLAUDE_CONFIG_DIR/quota.json\" ]; then cat \"$CLAUDE_CONFIG_DIR/quota.json\"; fi\n",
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

    fn ok_json(&self, args: &[&str]) -> Value {
        let out = self.cli(args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for HistEnv {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn history_records_quota_samples_preserves_gaps_and_clears_cleanly() {
    let env = HistEnv::start("cli");
    let p_work = env.root.join("profiles/work");
    private_dir(&p_work);

    // 10:00 UTC: 5h rolling window at 60%.
    let t10: i64 = 1_798_624_800_000; // 2026-12-30T10:00:00Z
    let t11: i64 = t10 + 3_600_000;
    let as_of: i64 = t11 + 1_800_000;

    fs::write(
        p_work.join("quota.json"),
        format!(
            r#"{{"identity_fingerprint":"fp-a","observed_at_ms":{},"limits":[{{"id":"5h","window":{{"kind":"rolling","duration_secs":18000,"label":"5h","resets_at_ms":{}}},"unit":"percent","used_pct":60.0}}]}}"#,
            t10 + 5000,
            t10 + 18_000_000
        ),
    )
    .unwrap();

    env.ok_json(&[
        "account",
        "add",
        "claude",
        "work",
        "--profile",
        p_work.to_str().unwrap(),
        "--default",
    ]);
    env.ok_json(&["account", "quota", "work", "--refresh"]);

    // 11:00 UTC: 5h rolling window drops to 50% (rolling expiry) and plan window reset moves.
    fs::write(
        p_work.join("quota.json"),
        format!(
            r#"{{"identity_fingerprint":"fp-a","observed_at_ms":{},"limits":[{{"id":"5h","window":{{"kind":"rolling","duration_secs":18000,"label":"5h","resets_at_ms":{}}},"unit":"percent","used_pct":50.0}}]}}"#,
            t11 + 5000,
            t11 + 18_000_000
        ),
    )
    .unwrap();
    env.ok_json(&["account", "quota", "work", "--refresh"]);

    let h = env.ok_json(&[
        "account",
        "history",
        "work",
        "--range",
        "day",
        "--group-by",
        "hour",
        "--tz-offset-mins",
        "60",
        "--as-of-ms",
        &as_of.to_string(),
    ]);
    assert_eq!(h["ok"], true);
    assert_eq!(h["history"]["range_kind"], "calendar_day");
    assert_eq!(h["history"]["timezone_label"], "UTC+01:00");
    let acct = &h["history"]["accounts"][0];
    assert_eq!(acct["coverage"]["buckets_with_quota_samples"], 2);
    assert!(acct["coverage"]["missing_buckets"].as_u64().unwrap() > 0);
    let buckets = acct["buckets"].as_array().unwrap();
    let b10 = buckets
        .iter()
        .find(|b| b["start_ms"].as_i64() == Some(t10))
        .unwrap();
    let b11 = buckets
        .iter()
        .find(|b| b["start_ms"].as_i64() == Some(t11))
        .unwrap();
    assert_eq!(b10["quota_closing"][0]["used_pct"], 60.0);
    assert!(
        b10["quota_closing"][0]
            .get("interval_consumed_pct")
            .is_none()
    );
    assert_eq!(b11["quota_closing"][0]["used_pct"], 50.0);
    assert!(
        b11["quota_closing"][0]
            .get("interval_consumed_pct")
            .is_none()
    );

    // Clear removes locally stored dated samples cleanly.
    let cleared = env.ok_json(&["account", "history", "clear", "work"]);
    assert_eq!(cleared["deleted"], 2);
}
