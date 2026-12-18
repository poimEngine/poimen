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
