use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

fn unique_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "ppoc-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ))
}

fn proc_alive(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    rest.split_whitespace().next() != Some("Z")
}

fn poimen(runtime: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--runtime-dir")
        .arg(runtime)
        .args(args)
        .output()
        .expect("run poimen")
}

fn start_daemon(runtime: &Path) -> Child {
    let child = Command::new(BIN)
        .arg("--runtime-dir")
        .arg(runtime)
        .arg("daemon")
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

fn attach_send_and_expect(runtime: &Path, session: &str, command: &str, needle: &str) -> String {
    let mut child = Command::new(BIN)
        .arg("--runtime-dir")
        .arg(runtime)
        .args(["attach", session])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn poimen attach");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    stdin.write_all(command.as_bytes()).unwrap();
    stdin.flush().unwrap();

    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !seen.contains(needle) {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(bytes) => seen.push_str(&String::from_utf8_lossy(&bytes)),
            Err(_) => {
                let _ = child.kill();
                panic!("timed out waiting for {needle:?}; saw {seen:?}");
            }
        }
    }

    // Send Ctrl-] (0x1d) to detach cleanly.
    stdin.write_all(&[0x1d]).unwrap();
    stdin.flush().unwrap();
    drop(stdin);

    let status = child.wait().expect("wait attach");
    assert!(status.success(), "attach exited with {status}");
    seen
}

fn parse_field(text: &str, key: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{key}: ")))
        .unwrap_or_else(|| panic!("missing {key:?} in {text:?}"))
        .trim()
        .to_string()
}

#[test]
fn poc_shell_survives_daemon_sigkill_and_reattaches_to_same_pid() {
    let runtime = unique_dir();

    // 1. Start daemon #1 and launch a shell session.
    let mut daemon1 = start_daemon(&runtime);
    let started = poimen(
        &runtime,
        &[
            "start",
            "--",
            "sh",
            "-c",
            r#"stty -echo; export POC_VAR=alive; echo READY_$$; while IFS= read -r l; do eval "$l"; done"#,
        ],
    );
    assert!(
        started.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let start_out = String::from_utf8_lossy(&started.stdout);
    assert!(
        start_out.starts_with("s1 "),
        "unexpected start output: {start_out:?}"
    );

    // 2. Inspect and list show running session with real shell PID.
    let list1 = poimen(&runtime, &["list"]);
    assert!(list1.status.success());
    assert!(String::from_utf8_lossy(&list1.stdout).contains("s1"));

    let inspect1 = poimen(&runtime, &["inspect", "s1"]);
    assert!(inspect1.status.success());
    let inspect1_text = String::from_utf8_lossy(&inspect1.stdout);
    assert_eq!(parse_field(&inspect1_text, "state"), "running");
    let shell_pid: u32 = parse_field(&inspect1_text, "child_pid").parse().unwrap();
    let holder_pid: u32 = parse_field(&inspect1_text, "holder_pid").parse().unwrap();
    assert!(proc_alive(shell_pid));
    assert!(proc_alive(holder_pid));

    // 3. Attach, send command, verify output and detach cleanly.
    let expected_before = format!("BEFORE=alive:{shell_pid}");
    attach_send_and_expect(
        &runtime,
        "s1",
        "echo BEFORE=$POC_VAR:$$\n",
        &expected_before,
    );

    // 4. Kill daemon #1 with SIGKILL; shell and holder must stay alive.
    daemon1.kill().expect("SIGKILL daemon #1");
    let _ = daemon1.wait();
    assert!(proc_alive(holder_pid), "holder must survive daemon SIGKILL");
    assert!(proc_alive(shell_pid), "shell must survive daemon SIGKILL");

    // 5. Start daemon #2 on the same runtime dir; it reconciles s1 with the exact same PID.
    let mut daemon2 = start_daemon(&runtime);
    let inspect2 = poimen(&runtime, &["inspect", "s1"]);
    assert!(
        inspect2.status.success(),
        "inspect after restart failed: {}",
        String::from_utf8_lossy(&inspect2.stderr)
    );
    let inspect2_text = String::from_utf8_lossy(&inspect2.stdout);
    assert_eq!(parse_field(&inspect2_text, "state"), "running");
    assert_eq!(
        parse_field(&inspect2_text, "child_pid")
            .parse::<u32>()
            .unwrap(),
        shell_pid,
        "reattached session must keep the exact same shell PID"
    );
    assert_eq!(
        parse_field(&inspect2_text, "holder_pid")
            .parse::<u32>()
            .unwrap(),
        holder_pid
    );

    // 6. Reattach after daemon restart: shell environment and input_seq continuation both work.
    let expected_after = format!("AFTER=alive:{shell_pid}");
    attach_send_and_expect(&runtime, "s1", "echo AFTER=$POC_VAR:$$\n", &expected_after);

    // 7. Unknown session returns non-zero with clear error.
    let bad = poimen(&runtime, &["inspect", "s99"]);
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("UnknownSession"),
        "stderr: {}",
        String::from_utf8_lossy(&bad.stderr)
    );

    // 8. Stop terminates the shell cleanly.
    let stop = poimen(&runtime, &["stop", "s1"]);
    assert!(stop.status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    while proc_alive(shell_pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!proc_alive(shell_pid), "shell must exit after poimen stop");

    let _ = daemon2.kill();
    let _ = daemon2.wait();
    let _ = fs::remove_dir_all(&runtime);
}

fn spawn_tui_in_pty(
    runtime: &Path,
) -> (
    poimen_holder::pty::Pty,
    mpsc::Receiver<Vec<u8>>,
    poimen_holder::pty::Input,
) {
    let args = vec![
        "--runtime-dir".to_string(),
        runtime.display().to_string(),
        "tui".to_string(),
        "--ascii".to_string(),
    ];
    let (pty, mut reader, writer) = poimen_holder::pty::Pty::spawn(
        BIN,
        &args,
        None,
        poimen_holder::pty::Size {
            rows: 30,
            cols: 100,
        },
    )
    .expect("spawn poimen tui in PTY");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    (pty, rx, writer)
}

/// Strip ANSI CSI escape sequences so assertions match rendered text even when ratatui uses
/// cursor-position jumps between adjacent words.
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    if next == 'H' || next == 'C' {
                        out.push(' ');
                    }
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn wait_pty_contains(rx: &mpsc::Receiver<Vec<u8>>, seen: &mut String, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !strip_ansi(seen).contains(needle) {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(bytes) => seen.push_str(&String::from_utf8_lossy(&bytes)),
            Err(_) => panic!(
                "timed out waiting for {needle:?} in TUI output; stripped {:?}",
                strip_ansi(seen)
            ),
        }
    }
}

#[test]
fn interactive_tui_auto_starts_daemon_preserves_state_and_survives_detach() {
    let runtime = unique_dir();

    // 1. Run `poimen tui` with no daemon running: it auto-starts daemon and creates s1.
    let (mut tui1, rx1, mut w1) = spawn_tui_in_pty(&runtime);
    let mut seen1 = String::new();
    wait_pty_contains(&rx1, &mut seen1, "Workspaces");
    wait_pty_contains(&rx1, &mut seen1, "Agents (");

    // Send a shell command into the active PTY pane and verify output appears inside the TUI.
    w1.write_all(b"export TUI_STATE=kept; printf 'TUI_%s_OK\\n' READY\r")
        .unwrap();
    w1.flush().unwrap();
    wait_pty_contains(&rx1, &mut seen1, "TUI_READY_OK");

    // Ctrl+C must reach the shell without exiting the TUI.
    w1.write_all(&[0x03]).unwrap();
    w1.flush().unwrap();
    thread::sleep(Duration::from_millis(80));
    assert!(
        tui1.try_wait().unwrap().is_none(),
        "Ctrl+C in PTY mode must not exit the TUI"
    );

    // Ctrl-b d detaches cleanly and exits the TUI with code 0.
    w1.write_all(&[0x02, b'd']).unwrap();
    w1.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let exit1 = loop {
        if let Some(e) = tui1.try_wait().unwrap() {
            break e;
        }
        assert!(Instant::now() < deadline, "TUI did not exit after Ctrl-b d");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(exit1.code, 0);

    // Capture s1 shell PID — it must still be alive after TUI exited.
    let inspect = poimen(&runtime, &["inspect", "s1"]);
    assert!(inspect.status.success());
    let inspect_text = String::from_utf8_lossy(&inspect.stdout);
    let shell_pid: u32 = parse_field(&inspect_text, "child_pid").parse().unwrap();
    assert!(
        proc_alive(shell_pid),
        "shell must stay alive after TUI detach"
    );

    // 2. Reopen `poimen tui`: it reconnects to s1, renders the persisted screen state,
    // and keeps the shell's environment variables intact.
    let (mut tui2, rx2, mut w2) = spawn_tui_in_pty(&runtime);
    let mut seen2 = String::new();
    wait_pty_contains(&rx2, &mut seen2, "TUI_READY_OK");

    w2.write_all(b"printf 'STILL=%s\\n' \"$TUI_STATE\"\r")
        .unwrap();
    w2.flush().unwrap();
    wait_pty_contains(&rx2, &mut seen2, "STILL=kept");

    // Detach cleanly again.
    w2.write_all(&[0x02, b'd']).unwrap();
    w2.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(e) = tui2.try_wait().unwrap() {
            assert_eq!(e.code, 0);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "TUI #2 did not exit after Ctrl-b d"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Clean up s1 and auto-started daemon.
    let _ = poimen(&runtime, &["stop", "s1"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while proc_alive(shell_pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!proc_alive(shell_pid));
    // Stop the detached daemon started for this isolated test runtime dir.
    if let Ok(entries) = fs::read_dir("/proc") {
        let needle = runtime.display().to_string();
        for e in entries.flatten() {
            if let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>()
                && let Ok(cmd) = fs::read_to_string(format!("/proc/{pid}/cmdline"))
                && cmd.contains(&needle)
                && cmd.contains("daemon")
            {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        }
    }
    let _ = fs::remove_dir_all(&runtime);
}

#[test]
fn interactive_tui_splits_zooms_and_keeps_both_sessions_alive_on_detach() {
    let runtime = unique_dir();

    let (mut tui, rx, mut w) = spawn_tui_in_pty(&runtime);
    let mut seen = String::new();
    wait_pty_contains(&rx, &mut seen, "Workspaces");
    wait_pty_contains(&rx, &mut seen, "[w1]");

    // Split vertically with Ctrl-b v -> spawns sibling session s2 and renders panes:2.
    w.write_all(&[0x02, b'v']).unwrap();
    w.flush().unwrap();
    wait_pty_contains(&rx, &mut seen, "panes:2");

    // Verify focused pane (s2) accepts input live.
    w.write_all(b"printf 'SPLIT_%s_OK\\n' PANE2\r").unwrap();
    w.flush().unwrap();
    wait_pty_contains(&rx, &mut seen, "SPLIT_PANE2_OK");

    // Toggle zoom with Ctrl-b z -> [ZOOM] badge appears; unzoom with Ctrl-b z.
    w.write_all(&[0x02, b'z']).unwrap();
    w.flush().unwrap();
    wait_pty_contains(&rx, &mut seen, "[ZOOM]");
    w.write_all(&[0x02, b'z']).unwrap();
    w.flush().unwrap();

    // Detach with Ctrl-b d: both split sessions s1 and s2 must remain alive.
    w.write_all(&[0x02, b'd']).unwrap();
    w.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let exit = loop {
        if let Some(e) = tui.try_wait().unwrap() {
            break e;
        }
        assert!(Instant::now() < deadline, "TUI did not exit after Ctrl-b d");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(exit.code, 0);

    let list = poimen(&runtime, &["list"]);
    assert!(list.status.success());
    let list_text = String::from_utf8_lossy(&list.stdout);
    assert!(list_text.contains("s1"), "s1 must stay alive: {list_text}");
    assert!(list_text.contains("s2"), "s2 must stay alive: {list_text}");

    let _ = poimen(&runtime, &["stop", "s1"]);
    let _ = poimen(&runtime, &["stop", "s2"]);
    if let Ok(entries) = fs::read_dir("/proc") {
        let needle = runtime.display().to_string();
        for e in entries.flatten() {
            if let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>()
                && let Ok(cmd) = fs::read_to_string(format!("/proc/{pid}/cmdline"))
                && cmd.contains(&needle)
                && cmd.contains("daemon")
            {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        }
    }
    let _ = fs::remove_dir_all(&runtime);
}
