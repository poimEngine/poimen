//! End-to-end tests for `run_checks` over `poimen validate` (CLI + agent coord/MCP, #553).

use poimen_daemon::{Config as DaemonConfig, current_uid, serve_until, socket_path};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

struct LiveDaemon {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LiveDaemon {
    fn start(runtime: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let cfg = DaemonConfig {
            runtime_dir: runtime.clone(),
            holder_program: BIN.into(),
            holder_args: vec!["holder".into()],
            owner_uid: current_uid().unwrap(),
        };
        let sock = socket_path(&runtime);
        let handle = thread::spawn(move || {
            let _ = serve_until(cfg, stop_bg);
        });
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if UnixStream::connect(&sock).is_ok() {
                return Self {
                    stop,
                    handle: Some(handle),
                };
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("daemon did not start at {}", sock.display());
    }
}

impl Drop for LiveDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn make_private_dir(path: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

#[test]
fn run_checks_cli_verdict_by_exit_code_trimmed_output_and_timeout() {
    let root = std::env::temp_dir().join(format!("poimen-run-checks-cli-{}", Uuid::now_v7()));
    let runtime = root.join("run");
    let home = root.join("home");
    make_private_dir(&runtime);
    make_private_dir(&home);

    let run = |args: &[&str]| {
        let out = Command::new(BIN)
            .env_clear()
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("PATH", "/usr/bin:/bin")
            .args(args)
            .output()
            .expect("run poimen run-checks");
        let code = out.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let report: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("invalid JSON (code {code}): {e}\nstdout: {stdout}"));
        (code, report)
    };

    // 1. Exit code 0 -> PASSED with real stdout.
    let (code, rep) = run(&["run-checks", "--", "/bin/sh", "-c", "echo real-ok"]);
    assert_eq!(code, 0, "{rep}");
    assert_eq!(rep["status"], "PASSED");
    assert_eq!(rep["exit_code"], 0);
    assert_eq!(rep["timed_out"], false);
    assert_eq!(rep["truncated"], false);
    assert!(rep["stdout"].as_str().unwrap().contains("real-ok"));

    // 2. Non-zero exit code -> FAILED even if stdout falsely prints "PASSED"!
    let (code, rep) = run(&[
        "run-checks",
        "--",
        "/bin/sh",
        "-c",
        "echo PASSED; echo real-failure >&2; exit 7",
    ]);
    assert_eq!(code, 1, "{rep}");
    assert_eq!(rep["status"], "FAILED");
    assert_eq!(rep["exit_code"], 7);
    assert!(rep["stderr"].as_str().unwrap().contains("real-failure"));

    // 3. Noisy output is truncated cleanly, preserving the tail error marker.
    let (code, rep) = run(&[
        "run-checks",
        "--max-output-bytes",
        "300",
        "--",
        "/bin/sh",
        "-c",
        "i=0; while [ $i -lt 80 ]; do echo \"line-$i-padding-padding-padding\"; i=$((i+1)); done; echo TAIL_MARKER",
    ]);
    assert_eq!(code, 0, "{rep}");
    assert_eq!(rep["status"], "PASSED");
    assert_eq!(rep["truncated"], true);
    let out = rep["stdout"].as_str().unwrap();
    assert!(out.len() <= 300, "stdout exceeded cap: {}", out.len());
    assert!(out.contains("TAIL_MARKER"), "tail not preserved: {out}");

    // 4. Timeout terminates the check and reports FAILED + timed_out=true.
    let (code, rep) = run(&[
        "run-checks",
        "--timeout-ms",
        "1000",
        "--",
        "/bin/sh",
        "-c",
        "sleep 10",
    ]);
    assert_eq!(code, 1, "{rep}");
    assert_eq!(rep["status"], "FAILED");
    assert_eq!(rep["timed_out"], true);
    assert_eq!(rep["outcome"], "timeout");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn agent_coord_run_checks_enforces_cwd_and_rejects_deny_role() {
    let root = std::env::temp_dir().join(format!("poimen-run-checks-agent-{}", Uuid::now_v7()));
    let runtime = root.join("run");
    let workdir = root.join("work");
    let home = root.join("home");
    make_private_dir(&runtime);
    make_private_dir(&workdir);
    make_private_dir(&home);
    fs::write(workdir.join("marker.txt"), "hello-check\n").unwrap();

    let _daemon = LiveDaemon::start(runtime.clone());
    let poimen = |args: &[&str]| {
        let out = Command::new(BIN)
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &runtime)
            .arg("--runtime-dir")
            .arg(&runtime)
            .args(args)
            .output()
            .expect("run poimen");
        let code = out.status.code().unwrap_or(-1);
        let text = if code == 0 {
            String::from_utf8_lossy(&out.stdout).to_string()
        } else {
            String::from_utf8_lossy(&out.stderr).to_string()
        };
        let val: Value = serde_json::from_str(&text).unwrap_or_else(|e| {
            panic!("invalid JSON for {args:?} (code {code}): {e}\nraw: {text}")
        });
        (code, val)
    };

    let (c, ws) = poimen(&["workspace", "new"]);
    assert_eq!(c, 0, "{ws}");
    let ws_id = ws["workspace"].as_str().unwrap().to_owned();

    // 1. A `deny`-ceiling agent (plain `agent start`) is rejected from executing `run_checks`.
    let (c, denied_agent) = poimen(&[
        "agent",
        "start",
        "--workspace",
        &ws_id,
        "--name",
        "readonly1",
        "--cwd",
        workdir.to_str().unwrap(),
        "--",
        "/bin/sh",
    ]);
    assert_eq!(c, 0, "{denied_agent}");
    let denied_pane = denied_agent["agent"]["pane"].as_str().unwrap().to_owned();
    let deny_out = root.join("deny.json");
    let deny_cmd = format!(
        "({BIN} --runtime-dir {} agent coord run-checks -- /bin/cat marker.txt 2> {} || true)",
        runtime.display(),
        deny_out.display(),
    );
    let (c, res) = poimen(&["pane", "run", &denied_pane, &deny_cmd]);
    assert_eq!(c, 0, "{res}");

    // 2. A `tester` role (`edit` ceiling) spawned in `workdir` can run checks inside its root,
    //    gets PASSED/FAILED strictly by exit code, and cannot escape `..`.
    let (c, started) = poimen(&[
        "spawn",
        "tester",
        "--workspace",
        &ws_id,
        "--cwd",
        workdir.to_str().unwrap(),
        "--no-worktree",
        "--no-prompt-paste",
        "--command",
        "/bin/sh",
    ]);
    assert_eq!(c, 0, "{started}");
    let pane = started["pane"].as_str().unwrap().to_owned();

    let pass_out = root.join("pass.json");
    let fail_out = root.join("fail.json");
    let escape_out = root.join("escape.json");
    let cmd = format!(
        "{BIN} --runtime-dir {} agent coord run-checks -- /bin/cat marker.txt > {} && \
         {BIN} --runtime-dir {} agent coord run-checks -- /bin/sh -c 'exit 3' > {} && \
         ({BIN} --runtime-dir {} agent coord run-checks --cwd .. -- /bin/pwd 2> {} || true)",
        runtime.display(),
        pass_out.display(),
        runtime.display(),
        fail_out.display(),
        runtime.display(),
        escape_out.display(),
    );
    let (c, res) = poimen(&["pane", "run", &pane, &cmd]);
    assert_eq!(c, 0, "{res}");

    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if escape_out.is_file()
            && fs::metadata(&escape_out).unwrap().len() > 0
            && deny_out.is_file()
            && fs::metadata(&deny_out).unwrap().len() > 0
        {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }

    let deny_val: Value =
        serde_json::from_str(&fs::read_to_string(&deny_out).expect("deny.json")).unwrap();
    assert_eq!(deny_val["ok"], false, "{deny_val}");
    assert_eq!(deny_val["error"]["code"], "permission_denied");

    let pass_val: Value =
        serde_json::from_str(&fs::read_to_string(&pass_out).expect("pass.json")).unwrap();
    assert_eq!(pass_val["ok"], true, "{pass_val}");
    assert_eq!(pass_val["data"]["status"], "PASSED");
    assert!(
        pass_val["data"]["stdout"]
            .as_str()
            .unwrap()
            .contains("hello-check")
    );

    let fail_val: Value =
        serde_json::from_str(&fs::read_to_string(&fail_out).expect("fail.json")).unwrap();
    assert_eq!(fail_val["ok"], true, "{fail_val}");
    assert_eq!(fail_val["data"]["status"], "FAILED");
    assert_eq!(fail_val["data"]["exit_code"], 3);

    let escape_val: Value =
        serde_json::from_str(&fs::read_to_string(&escape_out).expect("escape.json")).unwrap();
    assert_eq!(escape_val["ok"], false, "{escape_val}");
    assert_eq!(escape_val["error"]["code"], "permission_denied");

    let _ = fs::remove_dir_all(&root);
}
