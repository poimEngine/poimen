use std::collections::BTreeMap;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

fn unique_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "ptopo-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ))
}

fn poimen(runtime: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--runtime-dir")
        .arg(runtime)
        .args(args)
        .output()
        .expect("run poimen")
}

fn start_daemon_with_spoofed_env(runtime: &Path) -> Child {
    let child = Command::new(BIN)
        .arg("--runtime-dir")
        .arg(runtime)
        .arg("daemon")
        // Attempt to spoof all POIMEN_* variables from the caller environment; the holder
        // must strip and replace every single one with daemon-assigned values.
        .env("POIMEN_ENV", "spoofed")
        .env("POIMEN_MACHINE_ID", "evil-machine")
        .env("POIMEN_WORKSPACE_ID", "w999")
        .env("POIMEN_TAB_ID", "w999:t999")
        .env("POIMEN_PANE_ID", "w999:p999")
        .env("POIMEN_SOCKET", "/tmp/evil.sock")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn poimen daemon");

    let sock = runtime.join("daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(5);
    while UnixStream::connect(&sock).is_err() {
        assert!(
            Instant::now() < deadline,
            "poimen daemon did not listen on {}",
            sock.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
    child
}

fn parse_kv_lines(raw: &str, sep: &str) -> BTreeMap<String, String> {
    raw.lines()
        .filter_map(|line| line.split_once(sep))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn wait_for_file(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && text.contains("DONE=1")
        {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn injected_poimen_env_matches_daemon_cannot_be_spoofed_and_ids_are_never_reused() {
    let root = unique_dir();
    let runtime = root.join("run");
    fs::create_dir_all(&root).unwrap();

    // 1. Start daemon #1 with spoofed POIMEN_* env vars in its environment.
    let mut daemon1 = start_daemon_with_spoofed_env(&runtime);

    let env_file_1 = root.join("pane1.env");
    let dump_cmd_1 = format!(
        "printf 'POIMEN_ENV=%s\\nPOIMEN_MACHINE_ID=%s\\nPOIMEN_WORKSPACE_ID=%s\\nPOIMEN_TAB_ID=%s\\nPOIMEN_PANE_ID=%s\\nPOIMEN_SOCKET=%s\\nDONE=1\\n' \
         \"$POIMEN_ENV\" \"$POIMEN_MACHINE_ID\" \"$POIMEN_WORKSPACE_ID\" \"$POIMEN_TAB_ID\" \"$POIMEN_PANE_ID\" \"$POIMEN_SOCKET\" > '{}'; sleep 60",
        env_file_1.display()
    );
    let out = poimen(&runtime, &["start", "--", "sh", "-c", &dump_cmd_1]);
    assert!(
        out.status.success(),
        "start s1 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let env1 = parse_kv_lines(&wait_for_file(&env_file_1), "=");
    let inspect1 = poimen(&runtime, &["inspect", "s1"]);
    assert!(inspect1.status.success());
    let insp1 = parse_kv_lines(&String::from_utf8_lossy(&inspect1.stdout), ":");

    // Injected values must match the daemon's view and ignore all spoofed caller values.
    assert_eq!(env1.get("POIMEN_ENV").map(String::as_str), Some("1"));
    assert_eq!(env1.get("POIMEN_MACHINE_ID"), insp1.get("machine"));
    assert_ne!(
        env1.get("POIMEN_MACHINE_ID").map(String::as_str),
        Some("evil-machine")
    );
    assert_eq!(
        env1.get("POIMEN_WORKSPACE_ID").map(String::as_str),
        Some("w1")
    );
    assert_eq!(env1.get("POIMEN_WORKSPACE_ID"), insp1.get("workspace"));
    assert_eq!(env1.get("POIMEN_TAB_ID").map(String::as_str), Some("w1:t1"));
    assert_eq!(env1.get("POIMEN_TAB_ID"), insp1.get("tab"));
    assert_eq!(
        env1.get("POIMEN_PANE_ID").map(String::as_str),
        Some("w1:p1")
    );
    assert_eq!(env1.get("POIMEN_PANE_ID"), insp1.get("pane"));
    assert_eq!(
        env1.get("POIMEN_SOCKET").map(String::as_str),
        Some(runtime.join("daemon.sock").to_string_lossy().as_ref())
    );

    // 2. Close pane w1:p1 (stop s1), kill the daemon with SIGKILL, and restart it.
    let stop1 = poimen(&runtime, &["stop", "s1"]);
    assert!(stop1.status.success());
    // Give the holder a brief moment to clean up its socket after stop.
    thread::sleep(Duration::from_millis(150));

    daemon1.kill().expect("SIGKILL daemon #1");
    let _ = daemon1.wait();

    let mut daemon2 = start_daemon_with_spoofed_env(&runtime);

    // 3. Create a new pane after close + daemon restart: neither s1 nor w1:p1 may be reused!
    let env_file_2 = root.join("pane2.env");
    let dump_cmd_2 = format!(
        "printf 'POIMEN_WORKSPACE_ID=%s\\nPOIMEN_TAB_ID=%s\\nPOIMEN_PANE_ID=%s\\nDONE=1\\n' \
         \"$POIMEN_WORKSPACE_ID\" \"$POIMEN_TAB_ID\" \"$POIMEN_PANE_ID\" > '{}'; sleep 60",
        env_file_2.display()
    );
    let out2 = poimen(&runtime, &["start", "--", "sh", "-c", &dump_cmd_2]);
    assert!(
        out2.status.success(),
        "start after restart failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let out2_str = String::from_utf8_lossy(&out2.stdout);
    assert!(
        out2_str.starts_with("s2 "),
        "expected s2 (never reusing s1), got: {out2_str}"
    );
    let env2 = parse_kv_lines(&wait_for_file(&env_file_2), "=");
    let ws2 = env2.get("POIMEN_WORKSPACE_ID").unwrap().clone();
    let tab2 = env2.get("POIMEN_TAB_ID").unwrap().clone();
    let pane2 = env2.get("POIMEN_PANE_ID").unwrap().clone();
    assert_ne!(pane2, "w1:p1", "closed pane id must never be reused");

    // 4. Create a sibling pane explicitly targeting the same workspace & tab.
    let env_file_3 = root.join("pane3.env");
    let dump_cmd_3 = format!(
        "printf 'POIMEN_WORKSPACE_ID=%s\\nPOIMEN_TAB_ID=%s\\nPOIMEN_PANE_ID=%s\\nDONE=1\\n' \
         \"$POIMEN_WORKSPACE_ID\" \"$POIMEN_TAB_ID\" \"$POIMEN_PANE_ID\" > '{}'; sleep 60",
        env_file_3.display()
    );
    let out3 = poimen(
        &runtime,
        &[
            "start",
            "--workspace",
            &ws2,
            "--tab",
            &tab2,
            "--",
            "sh",
            "-c",
            &dump_cmd_3,
        ],
    );
    assert!(
        out3.status.success(),
        "sibling start failed: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let env3 = parse_kv_lines(&wait_for_file(&env_file_3), "=");
    assert_eq!(env3.get("POIMEN_WORKSPACE_ID"), Some(&ws2));
    assert_eq!(env3.get("POIMEN_TAB_ID"), Some(&tab2));
    let pane3 = env3.get("POIMEN_PANE_ID").unwrap();
    assert_ne!(pane3, &pane2, "sibling pane must get a fresh pane id");
    assert_ne!(pane3, "w1:p1", "sibling pane must never reuse closed id");

    // 5. Explicitly allocate a new workspace and new tab via JSON CLI.
    let ws_new = poimen(&runtime, &["workspace", "new"]);
    assert!(
        ws_new.status.success(),
        "workspace new failed: {}",
        String::from_utf8_lossy(&ws_new.stderr)
    );
    let ws_new_json: serde_json::Value = serde_json::from_slice(&ws_new.stdout).unwrap();
    let new_ws = ws_new_json["workspace"].as_str().unwrap().to_string();
    assert_ne!(new_ws, ws2);

    let tab_new = poimen(&runtime, &["tab", "new", "--workspace", &new_ws]);
    assert!(
        tab_new.status.success(),
        "tab new failed: {}",
        String::from_utf8_lossy(&tab_new.stderr)
    );
    let tab_new_json: serde_json::Value = serde_json::from_slice(&tab_new.stdout).unwrap();
    let new_tab = tab_new_json["tab"].as_str().unwrap().to_string();
    assert!(new_tab.starts_with(&format!("{new_ws}:t")));

    // Clean up sessions and daemon.
    let _ = poimen(&runtime, &["stop", "s2"]);
    let _ = poimen(&runtime, &["stop", "s3"]);
    let _ = daemon2.kill();
    let _ = daemon2.wait();
    let _ = fs::remove_dir_all(&root);
}
