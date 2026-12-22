use poimen_domain::session::SessionId;
use poimen_holder::process_scope::{ProcessScope, ScopeMode};
use poimen_holder::pty::{Pty, Size};
use poimen_holder::{Config, serve};
use poimen_local::write_request;
use poimen_protocol::holder::{
    HolderCleanupCapability, HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody,
    HolderStatus,
};
use poimen_protocol::read_frame;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(name: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("poimen-cleanup-{name}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn is_pid_alive(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    !matches!(rest.split_whitespace().next(), Some("Z" | "X"))
}

fn wait_for_pid_file(path: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<u32>()
            && pid > 1
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    !is_pid_alive(pid)
}

fn connect_holder(dir: &Path, session: SessionId) -> (UnixStream, u32) {
    let sock = dir.join("holder.sock");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match UnixStream::connect(&sock) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("failed to connect to {}: {e}", sock.display()),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write_request(
        &mut stream,
        &HolderRequest {
            id: 1,
            body: HolderRequestBody::Hello {
                versions: vec![1],
                session,
            },
        },
    )
    .unwrap();
    let res: HolderResponse = read_frame(&mut stream).unwrap();
    match res.body {
        HolderResponseBody::HelloOk { child_pid, .. } => (stream, child_pid),
        other => panic!("unexpected hello reply: {other:?}"),
    }
}

fn holder_status(stream: &mut UnixStream, id: u64) -> HolderStatus {
    write_request(
        stream,
        &HolderRequest {
            id,
            body: HolderRequestBody::Status,
        },
    )
    .unwrap();
    let res: HolderResponse = read_frame(stream).unwrap();
    match res.body {
        HolderResponseBody::Status { status } => status,
        other => panic!("unexpected status reply: {other:?}"),
    }
}

fn holder_terminate(stream: &mut UnixStream, id: u64) {
    write_request(
        stream,
        &HolderRequest {
            id,
            body: HolderRequestBody::Terminate,
        },
    )
    .unwrap();
    let res: HolderResponse = read_frame(stream).unwrap();
    assert!(
        matches!(res.body, HolderResponseBody::Done),
        "unexpected terminate reply: {res:?}"
    );
}

#[test]
fn detach_preserves_tree_and_terminate_cleans_only_target_session() {
    let dir1 = temp_dir("s1");
    let dir2 = temp_dir("s2");
    let child1_file = dir1.join("child1.pid");
    let child2_file = dir2.join("child2.pid");

    let script = |pid_file: &Path| {
        format!(
            "(sleep 60 & echo $! > '{}' ; wait) & wait",
            pid_file.display()
        )
    };

    let s1 = SessionId::new(101);
    let s2 = SessionId::new(102);

    let d1 = dir1.clone();
    let cmd1 = script(&child1_file);
    let t1 = thread::spawn(move || {
        serve(Config {
            session: s1,
            dir: d1,
            program: "sh".to_string(),
            args: vec!["-c".to_string(), cmd1],
            cwd: None,
            size: Size { rows: 24, cols: 80 },
            linger: Duration::from_millis(100),
            context: None,
            extra_env: Default::default(),
        })
    });

    let d2 = dir2.clone();
    let cmd2 = script(&child2_file);
    let t2 = thread::spawn(move || {
        serve(Config {
            session: s2,
            dir: d2,
            program: "sh".to_string(),
            args: vec!["-c".to_string(), cmd2],
            cwd: None,
            size: Size { rows: 24, cols: 80 },
            linger: Duration::from_millis(100),
            context: None,
            extra_env: Default::default(),
        })
    });

    let (mut conn1, root1) = connect_holder(&dir1, s1);
    let (mut conn2, root2) = connect_holder(&dir2, s2);

    let child1 = wait_for_pid_file(&child1_file, Duration::from_secs(5));
    let child2 = wait_for_pid_file(&child2_file, Duration::from_secs(5));
    assert!(is_pid_alive(root1) && is_pid_alive(child1));
    assert!(is_pid_alive(root2) && is_pid_alive(child2));

    // Verify live memory and descendant telemetry reported via HolderStatus.
    let st1 = holder_status(&mut conn1, 2);
    assert!(
        st1.rss_bytes.unwrap_or(0) > 0,
        "expected positive RSS telemetry: {st1:?}"
    );
    assert!(
        st1.descendant_count.unwrap_or(0) >= 1,
        "expected at least 1 descendant in status: {st1:?}"
    );
    assert!(
        st1.cleanup_capability.is_some(),
        "expected explicit cleanup capability: {st1:?}"
    );

    // Ordinary detach (closing the client socket) MUST preserve session 1's entire process tree.
    drop(conn1);
    thread::sleep(Duration::from_millis(150));
    assert!(
        is_pid_alive(root1) && is_pid_alive(child1),
        "detach must keep session 1 processes alive"
    );
    assert!(
        is_pid_alive(root2) && is_pid_alive(child2),
        "sibling session 2 must remain alive"
    );

    // Explicit termination of session 1 must collect its attributable tree and leave session 2 untouched.
    let (mut conn1_again, _) = connect_holder(&dir1, s1);
    holder_terminate(&mut conn1_again, 3);
    t1.join().unwrap().unwrap();

    assert!(
        wait_for_dead(root1, Duration::from_secs(2)),
        "root1 {root1} survived terminate"
    );
    assert!(
        wait_for_dead(child1, Duration::from_secs(2)),
        "child1 {child1} survived terminate"
    );
    assert!(
        is_pid_alive(root2) && is_pid_alive(child2),
        "terminating session 1 must never touch sibling session 2"
    );

    // Clean up session 2.
    holder_terminate(&mut conn2, 3);
    t2.join().unwrap().unwrap();
    assert!(wait_for_dead(root2, Duration::from_secs(2)));
    assert!(wait_for_dead(child2, Duration::from_secs(2)));

    let _ = fs::remove_dir_all(&dir1);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn forced_fallback_reports_process_group_limited_and_cleans_only_owned_tree() {
    let dir = temp_dir("fallback");
    let child1_file = dir.join("fb1.pid");
    let child2_file = dir.join("fb2.pid");

    let (pty1, _r1, _w1) = Pty::spawn(
        "sh",
        &[
            "-c".to_string(),
            format!("sleep 60 & echo $! > '{}' ; wait", child1_file.display()),
        ],
        None,
        Size { rows: 24, cols: 80 },
    )
    .unwrap();
    let (pty2, _r2, _w2) = Pty::spawn(
        "sh",
        &[
            "-c".to_string(),
            format!("sleep 60 & echo $! > '{}' ; wait", child2_file.display()),
        ],
        None,
        Size { rows: 24, cols: 80 },
    )
    .unwrap();

    let root1 = pty1.pid();
    let root2 = pty2.pid();
    let scope1 = ProcessScope::attach(
        SessionId::new(201),
        root1,
        ScopeMode::ForceFallback {
            reason: "delegated cgroup v2 unavailable in fallback test".to_string(),
        },
    );
    let scope2 = ProcessScope::attach(
        SessionId::new(202),
        root2,
        ScopeMode::ForceFallback {
            reason: "delegated cgroup v2 unavailable in fallback test".to_string(),
        },
    );

    assert!(matches!(
        scope1.capability(),
        HolderCleanupCapability::ProcessGroupLimited { reason }
            if reason.contains("unavailable")
    ));
    assert!(scope1.cgroup_dir().is_none());

    let child1 = wait_for_pid_file(&child1_file, Duration::from_secs(5));
    let child2 = wait_for_pid_file(&child2_file, Duration::from_secs(5));

    let tel1 = scope1.telemetry(4096);
    assert!(tel1.rss_bytes.is_some_and(|rss| rss > 0));
    assert_eq!(tel1.cgroup_memory_bytes, None);
    assert!(tel1.descendant_count >= 1);

    let pty1 = Mutex::new(pty1);
    let pty2 = Mutex::new(pty2);

    let (outcome, exit) = scope1.cleanup(&pty1, Duration::from_secs(2));
    assert!(exit.is_some());
    assert!(outcome.surviving_pids.is_empty(), "{outcome:?}");
    assert!(!outcome.reaped_pids.is_empty(), "{outcome:?}");
    assert!(
        outcome
            .note
            .as_deref()
            .is_some_and(|n| n.contains("fallback")),
        "expected honest fallback limitation note: {outcome:?}"
    );
    assert!(wait_for_dead(root1, Duration::from_secs(2)));
    assert!(wait_for_dead(child1, Duration::from_secs(2)));

    // Sibling must remain alive.
    assert!(is_pid_alive(root2) && is_pid_alive(child2));

    let (outcome2, _) = scope2.cleanup(&pty2, Duration::from_secs(2));
    assert!(outcome2.surviving_pids.is_empty(), "{outcome2:?}");
    assert!(wait_for_dead(root2, Duration::from_secs(2)));
    assert!(wait_for_dead(child2, Duration::from_secs(2)));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn delegated_cgroup_reaps_setsid_descendant_or_honestly_reports_fallback() {
    let dir = temp_dir("setsid");
    let pid_file = dir.join("setsid.pid");

    let (pty, _r, _w) = Pty::spawn(
        "sh",
        &[
            "-c".to_string(),
            format!(
                "setsid sh -c 'echo $$ > \"{}\"; exec sleep 60' >/dev/null 2>&1 </dev/null & sleep 60",
                pid_file.display()
            ),
        ],
        None,
        Size { rows: 24, cols: 80 },
    )
    .unwrap();

    let scope = ProcessScope::attach(SessionId::new(301), pty.pid(), ScopeMode::Auto);
    let escaped_pid = wait_for_pid_file(&pid_file, Duration::from_secs(5));
    assert!(is_pid_alive(escaped_pid));

    let cgroup_dir = scope.cgroup_dir().map(Path::to_path_buf);
    let cap = scope.capability().clone();

    let pty = Mutex::new(pty);
    let (outcome, _) = scope.cleanup(&pty, Duration::from_secs(2));

    match cap {
        HolderCleanupCapability::CgroupV2Delegated => {
            assert!(
                wait_for_dead(escaped_pid, Duration::from_secs(2)),
                "delegated cgroup v2 must reap setsid descendant {escaped_pid}; outcome={outcome:?}"
            );
            if let Some(cg) = cgroup_dir {
                assert!(
                    !cg.exists(),
                    "leaf cgroup directory {} should be removed after cleanup",
                    cg.display()
                );
            }
        }
        HolderCleanupCapability::ProcessGroupLimited { ref reason } => {
            assert!(!reason.is_empty());
            assert!(outcome.note.is_some());
            // Clean up the test setsid child manually on non-delegated hosts so CI never leaks.
            let _ = Command::new("kill")
                .args(["-KILL", &escaped_pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    let _ = fs::remove_dir_all(&dir);
}
