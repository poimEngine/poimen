use poimen_holder::pty::{Pty, Size};
use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SIZE: Size = Size { rows: 24, cols: 80 };

/// Collect output in the background so a test never blocks on the PTY.
fn collect(mut r: Box<dyn Read + Send>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut b = [0u8; 4096];
        while let Ok(n) = r.read(&mut b) {
            if n == 0 || tx.send(b[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    rx
}

fn wait_for(rx: &mpsc::Receiver<Vec<u8>>, seen: &mut String, needle: &str) {
    let end = Instant::now() + Duration::from_secs(10);
    while !seen.contains(needle) {
        let left = end.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(b) => seen.push_str(&String::from_utf8_lossy(&b)),
            Err(_) => panic!("timed out waiting for {needle:?}; saw {seen:?}"),
        }
    }
}

fn sh(script: &str, extra: &[&str]) -> Vec<String> {
    let mut v = vec!["-c".to_string(), script.to_string(), "sh".to_string()];
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

#[test]
fn runs_without_elevated_privileges_and_preserves_spaced_arguments() {
    let (mut pty, r, _w) = Pty::spawn(
        "sh",
        &sh(r#"printf '[%s]' "$@"; echo END"#, &["a b", "c  d", "e"]),
        None,
        SIZE,
    )
    .unwrap();
    let rx = collect(r);
    let mut seen = String::new();
    wait_for(&rx, &mut seen, "END");
    assert!(
        seen.contains("[a b][c  d][e]"),
        "arguments were split or merged: {seen:?}"
    );
    assert!(unsafe_euid_is_not_root());
    let end = Instant::now() + Duration::from_secs(5);
    let exit = loop {
        if let Some(e) = pty.try_wait().unwrap() {
            break e;
        }
        assert!(Instant::now() < end, "child did not exit");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(exit.code, 0);
}

fn unsafe_euid_is_not_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find(|l| l.starts_with("Uid:"))
        .and_then(|l| l.split_whitespace().nth(2))
        .is_some_and(|u| u != "0")
}

#[test]
fn the_child_sees_an_interactive_tty_with_the_requested_size() {
    let (_pty, r, _w) = Pty::spawn(
        "sh",
        &sh(
            r#"[ -t 0 ] && [ -t 1 ] && echo TTY=yes; stty size; echo DONE"#,
            &[],
        ),
        None,
        Size {
            rows: 30,
            cols: 100,
        },
    )
    .unwrap();
    let rx = collect(r);
    let mut seen = String::new();
    wait_for(&rx, &mut seen, "DONE");
    assert!(seen.contains("TTY=yes"), "{seen:?}");
    assert!(seen.contains("30 100"), "{seen:?}");
}

#[test]
fn a_resize_reaches_the_child() {
    let script = r#"trap 'stty size' WINCH; stty size; echo READY; while :; do sleep 0.05; done"#;
    let (mut pty, r, _w) = Pty::spawn("sh", &sh(script, &[]), None, SIZE).unwrap();
    let rx = collect(r);
    let mut seen = String::new();
    wait_for(&rx, &mut seen, "READY");
    assert!(seen.contains("24 80"));
    pty.resize(Size {
        rows: 40,
        cols: 132,
    })
    .unwrap();
    assert_eq!(
        pty.size().unwrap(),
        Size {
            rows: 40,
            cols: 132
        }
    );
    wait_for(&rx, &mut seen, "40 132");
    pty.kill().unwrap();
}

#[test]
fn input_written_to_the_master_reaches_the_child() {
    let (mut pty, r, mut w) =
        Pty::spawn("sh", &sh(r#"read line; echo "got:$line""#, &[]), None, SIZE).unwrap();
    let rx = collect(r);
    w.write_all(b"hello\n").unwrap();
    w.flush().unwrap();
    let mut seen = String::new();
    wait_for(&rx, &mut seen, "got:hello");
    let _ = pty.kill();
}

#[test]
fn a_missing_program_is_an_error_not_a_hang() {
    assert!(Pty::spawn("/definitely/not/a/program", &[], None, SIZE).is_err());
}
