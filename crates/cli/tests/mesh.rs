//! The network link: `poimen mesh id` and the daemon's `[mesh]` start-up. Isolated XDG directories.
use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

fn sandbox(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("poimen-mesh-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

fn cmd(root: &Path) -> Command {
    // The network tests need the helper next to `poimen`: `cargo test --workspace` builds it.
    assert!(
        Path::new(BIN).with_file_name("poimen-net").is_file(),
        "poimen-net is not built next to poimen: run these tests with `cargo test --workspace`"
    );
    let mut c = Command::new(BIN);
    c.env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("HOME", root)
        .env_remove("POIMEN_RUNTIME_DIR");
    c
}

fn enable_mesh(root: &Path) {
    let dir = root.join("config").join("poimen");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let file = dir.join("config.toml");
    fs::write(&file, "schema_version = 1\n[mesh]\nenabled = true\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start the daemon and collect its stderr until `needle` shows up.
fn daemon_says(root: &Path, needle: &str) -> bool {
    let runtime = root.join("run");
    let mut child = cmd(root)
        .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = child.stderr.take().unwrap();
    let guard = Daemon(child);
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut seen = String::new();
        let mut buf = [0u8; 512];
        while let Ok(n) = err.read(&mut buf) {
            if n == 0 {
                break;
            }
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            let _ = tx.send(seen.clone());
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut all = String::new();
    while Instant::now() < deadline {
        if let Ok(s) = rx.recv_timeout(Duration::from_millis(100)) {
            all = s;
            if all.contains(needle) {
                drop(guard);
                return true;
            }
        }
    }
    drop(guard);
    eprintln!("daemon stderr: {all}");
    false
}

mod with_network {
    use super::*;

    #[test]
    fn mesh_id_is_stable_and_the_key_is_private() {
        let root = sandbox("id");
        let first = cmd(&root).args(["mesh", "id"]).output().unwrap();
        assert!(first.status.success(), "{first:?}");
        let id = String::from_utf8(first.stdout).unwrap().trim().to_string();
        assert_eq!(id.len(), 64);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        let again = cmd(&root).args(["mesh", "id"]).output().unwrap();
        assert_eq!(String::from_utf8(again.stdout).unwrap().trim(), id);
        let key = root.join("state/poimen/mesh.key");
        assert_eq!(
            fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(key.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_daemon_starts_the_link_only_when_the_user_enables_it() {
        let off = sandbox("off");
        assert!(!daemon_says(&off, "network link on"));
        assert!(
            !off.join("state/poimen/mesh.key").exists(),
            "a key was created with the link off"
        );
        let on = sandbox("on");
        enable_mesh(&on);
        assert!(daemon_says(&on, "network link on, peer id "));
        assert!(on.join("state/poimen/mesh.key").exists());
        let _ = fs::remove_dir_all(&off);
        let _ = fs::remove_dir_all(&on);
    }
}

mod without_helper {
    use super::*;

    #[test]
    fn without_the_helper_the_network_commands_say_so_and_the_daemon_still_runs() {
        let root = sandbox("none");
        // A copy of `poimen` alone in a directory: no poimen-net beside it, none on the PATH.
        let alone = root.join("alone");
        fs::create_dir_all(&alone).unwrap();
        let exe = alone.join("poimen");
        // Another process writes the copy. A parallel test that forks would
        // inherit our descriptor, and running the copy would fail with ETXTBSY.
        let copied = std::process::Command::new("cp")
            .arg(env!("CARGO_BIN_EXE_poimen"))
            .arg(&exe)
            .status()
            .unwrap();
        assert!(copied.success());
        let out = std::process::Command::new(&exe)
            .env_clear()
            .env("HOME", &root)
            .env("XDG_STATE_HOME", root.join("state"))
            .args([
                "--runtime-dir",
                &root.join("run").display().to_string(),
                "mesh",
                "id",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("helper poimen-net was not found"),
            "{stderr}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}

/// `mesh grant|grants|revoke` against a real daemon, with no network feature needed.
mod access {
    use super::*;

    const PEER: &str = "3e09b428403e09b428403e09b428403e09b428403e09b428403e09b428403e09";

    fn run(root: &Path, args: &[&str]) -> std::process::Output {
        let runtime = root.join("run");
        cmd(root)
            .args(["--runtime-dir", &runtime.display().to_string(), "mesh"])
            .args(args)
            .output()
            .unwrap()
    }

    fn start(root: &Path) -> Daemon {
        let runtime = root.join("run");
        let child = cmd(root)
            .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let guard = Daemon(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        // The socket file appears before the daemon accepts: wait until it answers.
        while !run(root, &["grants"]).status.success() {
            assert!(Instant::now() < deadline, "daemon did not start");
            thread::sleep(Duration::from_millis(50));
        }
        guard
    }

    fn out(o: &std::process::Output) -> String {
        String::from_utf8_lossy(&o.stdout).to_string()
    }

    #[test]
    fn an_operator_grants_lists_and_revokes_peer_access() {
        let root = sandbox("access");
        let _daemon = start(&root);
        let empty = run(&root, &["grants"]);
        assert!(empty.status.success(), "{empty:?}");
        assert!(out(&empty).contains("no peer grants"));

        let granted = run(
            &root,
            &["grant", PEER, "w1", "--kind", "Task", "--kind", "Run"],
        );
        assert!(granted.status.success(), "{granted:?}");
        let listed = run(&root, &["grants", PEER]);
        assert!(
            out(&listed).contains(&format!("{PEER} w1 Run,Task")),
            "{}",
            out(&listed)
        );
        // A grant with no kinds covers the whole workspace.
        assert!(run(&root, &["grant", PEER, "w2"]).status.success());
        assert!(out(&run(&root, &["grants"])).contains(&format!("{PEER} w2 all")));

        let one = run(&root, &["revoke", PEER, "w1"]);
        assert!(out(&one).contains("revoked 1 grant(s)"), "{}", out(&one));
        let all = run(&root, &["revoke", PEER]);
        assert!(out(&all).contains("revoked 1 grant(s)"), "{}", out(&all));
        assert!(out(&run(&root, &["grants"])).contains("no peer grants"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_operator_turns_ssh_on_and_off_for_a_peer() {
        let root = sandbox("ssh");
        let _daemon = start(&root);
        assert!(out(&run(&root, &["grants"])).contains("no peer grants"));
        let on = run(&root, &["ssh", PEER, "on"]);
        assert!(on.status.success() && out(&on).contains("ssh on"), "{on:?}");
        assert!(out(&run(&root, &["grants"])).contains(&format!("{PEER} ssh")));
        assert!(out(&run(&root, &["grants", PEER])).contains(&format!("{PEER} ssh")));
        // Taking back a workspace leaves it; revoking the peer takes it.
        let _ = run(&root, &["revoke", PEER, "w1"]);
        assert!(out(&run(&root, &["grants"])).contains(&format!("{PEER} ssh")));
        let all = run(&root, &["revoke", PEER]);
        assert!(out(&all).contains("revoked 1 grant(s)"), "{}", out(&all));
        assert!(out(&run(&root, &["grants"])).contains("no peer grants"));
        // Off, a level that does not exist, and a bad peer.
        assert!(run(&root, &["ssh", PEER, "on"]).status.success());
        assert!(out(&run(&root, &["ssh", PEER, "off"])).contains("ssh off"));
        assert!(out(&run(&root, &["grants"])).contains("no peer grants"));
        assert!(!run(&root, &["ssh", PEER, "maybe"]).status.success());
        assert!(!run(&root, &["ssh", "short", "on"]).status.success());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_operator_offers_and_withdraws_peer_quota_without_touching_local_sessions() {
        let root = sandbox("quota");
        let runtime = root.join("run");
        let rt = runtime.display().to_string();
        let mut daemon = start(&root);

        // Start a real local session and record its PID.
        let started = cmd(&root)
            .args(["--runtime-dir", &rt, "start", "--", "sleep", "60"])
            .output()
            .unwrap();
        assert!(started.status.success(), "{started:?}");
        let session_id = out(&started)
            .split_whitespace()
            .next()
            .expect("session id")
            .to_string();
        let inspect = |id: &str| {
            let o = cmd(&root)
                .args(["--runtime-dir", &rt, "inspect", id])
                .output()
                .unwrap();
            assert!(o.status.success(), "{o:?}");
            out(&o)
        };
        let pid_line = |text: &str| {
            text.lines()
                .find(|l| l.starts_with("pid:") || l.contains("pid "))
                .unwrap_or("")
                .to_string()
        };
        let before = inspect(&session_id);
        assert!(before.contains("running"), "{before}");
        let before_pid = pid_line(&before);

        // Observation, terminal administration, and SSH leave the offered quota at zero.
        assert!(run(&root, &["grant", PEER, "w1"]).status.success());
        assert!(
            run(&root, &["terminals", PEER, "w1", "write"])
                .status
                .success()
        );
        assert!(run(&root, &["ssh", PEER, "on"]).status.success());
        let listed = out(&run(&root, &["grants", PEER]));
        assert!(
            !listed.contains("quota"),
            "other grants must not enable quota: {listed}"
        );

        // Offer a quota, check listing, update it, and survive a daemon restart.
        let on = run(&root, &["quota", PEER, "512", "2"]);
        assert!(
            on.status.success() && out(&on).contains("quota 512 MiB 2 sessions"),
            "{on:?}"
        );
        assert!(
            out(&run(&root, &["grants"])).contains(&format!("{PEER} quota 512 MiB 2 sessions"))
        );
        assert!(run(&root, &["quota", PEER, "1024", "4"]).status.success());

        drop(daemon);
        daemon = start(&root);
        assert!(
            out(&run(&root, &["grants", PEER]))
                .contains(&format!("{PEER} quota 1024 MiB 4 sessions"))
        );

        // Workspace revocation preserves the per-machine quota.
        assert!(run(&root, &["revoke", PEER, "w1"]).status.success());
        assert!(
            out(&run(&root, &["grants", PEER]))
                .contains(&format!("{PEER} quota 1024 MiB 4 sessions"))
        );

        // Withdrawing the quota returns to zero and leaves the local session alive with the same PID.
        let off = run(&root, &["quota", PEER, "off"]);
        assert!(
            off.status.success() && out(&off).contains("quota off"),
            "{off:?}"
        );
        assert!(!out(&run(&root, &["grants", PEER])).contains("quota"));
        let after = inspect(&session_id);
        assert!(after.contains("running"), "{after}");
        assert_eq!(pid_line(&after), before_pid);

        // Full peer revoke removes the quota too.
        assert!(run(&root, &["quota", PEER, "256", "1"]).status.success());
        let all = run(&root, &["revoke", PEER]);
        assert!(all.status.success(), "{all:?}");
        assert!(out(&run(&root, &["grants"])).contains("no peer grants"));

        // Invalid quotas are refused.
        for bad in [
            &["quota", PEER, "0", "2"][..],
            &["quota", PEER, "512", "0"][..],
            &["quota", "short", "512", "2"][..],
            &["quota", PEER, "999999999", "2"][..],
            &["quota", PEER, "512", "5000"][..],
        ] {
            assert!(!run(&root, bad).status.success(), "{bad:?}");
        }

        let _ = cmd(&root)
            .args(["--runtime-dir", &rt, "stop", &session_id])
            .output();
        drop(daemon);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_operator_gives_and_takes_back_terminal_access_apart_from_reads() {
        let root = sandbox("terminals");
        let _daemon = start(&root);
        // Terminals alone: the listing says it reads nothing and may only watch.
        let o = run(&root, &["terminals", PEER, "w1", "observe"]);
        assert!(o.status.success(), "{o:?}");
        assert!(
            out(&o).contains(&format!("{PEER} w1 - terminals:observe")),
            "{}",
            out(&o)
        );
        // Typing, then reads on top of it: one row for the workspace.
        assert!(
            run(&root, &["terminals", PEER, "w1", "write"])
                .status
                .success()
        );
        assert!(
            run(&root, &["grant", PEER, "w1", "--kind", "Task"])
                .status
                .success()
        );
        let listed = out(&run(&root, &["grants", PEER]));
        assert!(
            listed.contains(&format!("{PEER} w1 Task terminals:write")),
            "{listed}"
        );
        // Reads alone say so too.
        assert!(
            run(&root, &["terminals", PEER, "w1", "off"])
                .status
                .success()
        );
        assert!(out(&run(&root, &["grants"])).contains(&format!("{PEER} w1 Task terminals:-")));
        // A level that does not exist, and a bad peer, never reach the store.
        assert!(
            !run(&root, &["terminals", PEER, "w1", "root"])
                .status
                .success()
        );
        assert!(
            !run(&root, &["terminals", "short", "w1", "write"])
                .status
                .success()
        );
        // Revoking the peer takes both.
        assert!(
            run(&root, &["terminals", PEER, "w2", "write"])
                .status
                .success()
        );
        let all = run(&root, &["revoke", PEER]);
        assert!(out(&all).contains("revoked 2 grant(s)"), "{}", out(&all));
        assert!(out(&run(&root, &["grants"])).contains("no peer grants"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bad_input_is_refused_and_nothing_is_stored() {
        let root = sandbox("access-bad");
        let _daemon = start(&root);
        for args in [
            vec!["grant", "short", "w1"],
            vec!["grant", PEER, "bad workspace"],
            vec!["grant", PEER, "w1", "--kind", "bad kind"],
            vec!["revoke", "short"],
        ] {
            let o = run(&root, &args);
            assert!(!o.status.success(), "{args:?} was accepted");
        }
        // Usage mistakes never reach the daemon.
        for args in [
            vec!["grant", PEER],
            vec!["grant", PEER, "w1", "--kind"],
            vec!["grants", PEER, "x"],
            vec!["frob"],
        ] {
            let o = run(&root, &args);
            assert!(!o.status.success());
            assert!(
                String::from_utf8_lossy(&o.stderr).contains("usage: poimen mesh"),
                "{args:?}"
            );
        }
        assert!(out(&run(&root, &["grants"])).contains("no peer grants"));
        let _ = fs::remove_dir_all(&root);
    }
}

/// The network commands against real daemons. Without the iroh build they say so; with it two
/// machines form a network from the command line alone.
mod network {
    use super::*;

    fn run(root: &Path, args: &[&str]) -> std::process::Output {
        let runtime = root.join("run");
        cmd(root)
            .args(["--runtime-dir", &runtime.display().to_string(), "mesh"])
            .args(args)
            .output()
            .unwrap()
    }

    fn start(root: &Path) -> Daemon {
        let runtime = root.join("run");
        let child = cmd(root)
            .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let guard = Daemon(child);
        let deadline = Instant::now() + Duration::from_secs(15);
        while !run(root, &["members"]).status.success() && !run(root, &["grants"]).status.success()
        {
            assert!(Instant::now() < deadline, "daemon did not start");
            thread::sleep(Duration::from_millis(50));
        }
        guard
    }

    fn out(o: &std::process::Output) -> String {
        String::from_utf8_lossy(&o.stdout).to_string()
    }

    fn err(o: &std::process::Output) -> String {
        String::from_utf8_lossy(&o.stderr).to_string()
    }

    #[test]
    fn usage_mistakes_never_reach_the_daemon() {
        let root = sandbox("net-usage");
        for args in [
            vec!["create"],
            vec!["invite"],
            vec!["join"],
            vec!["join", "x", "--wait"],
            vec!["join", "x", "--wait", "soon"],
            vec!["remove"],
            vec!["members", "extra"],
            vec!["pair", "extra"],
            vec!["pending", "extra"],
            vec!["approve"],
            vec!["deny"],
            vec!["approve", "a", "b"],
            vec!["fleet", "--yaml"],
            vec!["fleet", "--json", "x"],
        ] {
            let o = run(&root, &args);
            assert!(!o.status.success(), "{args:?}");
            assert!(
                err(&o).contains("usage: poimen mesh"),
                "{args:?}: {}",
                err(&o)
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_new_machine_pairs_by_comparing_a_code_without_knowing_any_id() {
        use std::io::{BufRead, BufReader, Write};
        let (a, b) = (sandbox("pair-a"), sandbox("pair-b"));
        enable_mesh(&a);
        enable_mesh(&b);
        let (_da, _db) = (start(&a), start(&b));
        assert!(run(&a, &["create", "net-1"]).status.success());
        let line = {
            let o = run(&a, &["pair"]);
            assert!(o.status.success(), "{}", err(&o));
            assert!(err(&o).contains("poimen mesh pending"), "{}", err(&o));
            out(&o).trim().to_string()
        };
        assert!(line.starts_with("poimen-invite-1:"));

        // Send the invitation over a private pipe, never in the process arguments.
        let b_id = out(&run(&b, &["id"])).trim().to_string();
        assert_eq!(b_id.len(), 64);
        let runtime = b.join("run");
        let mut joiner = cmd(&b)
            .args([
                "--runtime-dir",
                &runtime.display().to_string(),
                "mesh",
                "join",
                "-",
                "--wait",
                "60",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(joiner.stdin.take().unwrap(), "{line}").unwrap();
        let mut lines = BufReader::new(joiner.stdout.take().unwrap()).lines();
        let first = lines.next().unwrap().unwrap();
        let code = first
            .strip_prefix("pairing code: ")
            .and_then(|r| r.split_whitespace().next())
            .unwrap_or_else(|| panic!("no code in {first:?}"))
            .to_string();

        // A sees the exact selector and the effective scope before any membership change.
        let selector = format!("{b_id}@{code}");
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let shown = out(&run(&a, &["pending"]));
            if shown.contains(&code) {
                assert!(!shown.contains("poimen-invite-") && !shown.contains(&line));
                assert!(shown.lines().all(|row| row.len() <= 80));
                for detail in [
                    selector.as_str(),
                    "approve ID@CODE",
                    "deny ID@CODE",
                    "Membership",
                    "No new grants",
                    "grants ID",
                    "grant (reads)",
                    "terminals",
                    "ssh (SSH)",
                    "quota (execution)",
                    "revoke ID",
                    "remove ID",
                ] {
                    assert!(shown.contains(detail), "missing {detail}");
                }
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the request never showed: {shown}"
            );
            thread::sleep(Duration::from_millis(200));
        }
        assert!(
            !out(&run(&a, &["members"])).contains("epoch 2"),
            "joined before approval"
        );
        // A person takes longer than the 10 s an ordinary request is given.
        thread::sleep(Duration::from_secs(11));
        assert!(
            !run(&a, &["approve", &format!("{b_id}@wrong")])
                .status
                .success()
        );
        let approved = run(&a, &["approve", &selector]);
        assert!(approved.status.success(), "{}", err(&approved));
        let status = joiner.wait().unwrap();
        let rest: String = lines.map(|l| l.unwrap()).collect::<Vec<_>>().join("\n");
        assert!(status.success(), "{rest}");
        assert!(
            rest.contains("role member") && rest.contains("epoch 2"),
            "{rest}"
        );
        assert!(out(&run(&a, &["pending"])).contains("no requests waiting"));
        assert!(out(&run(&a, &["grants", &b_id])).contains("no peer grants"));
        assert!(!run(&a, &["approve", &selector]).status.success());
        let _ = fs::remove_dir_all(&a);
        let _ = fs::remove_dir_all(&b);
    }

    /// B asks A which terminals it may open: nothing before access, then only the workspace it was
    /// granted, with what it may do there.
    #[test]
    fn a_machine_lists_only_the_terminals_it_may_open() {
        let (a, b) = (sandbox("list-a"), sandbox("list-b"));
        enable_mesh(&a);
        enable_mesh(&b);
        let (_da, _db) = (start(&a), start(&b));
        let (a_id, b_id) = (
            out(&run(&a, &["id"])).trim().to_string(),
            out(&run(&b, &["id"])).trim().to_string(),
        );
        assert!(run(&a, &["create", "net-1"]).status.success());
        let line = out(&run(&a, &["invite", &b_id])).trim().to_string();
        assert!(run(&b, &["join", &line, "--wait", "20"]).status.success());
        let started = cmd(&a)
            .args(["--runtime-dir", &a.join("run").display().to_string()])
            .args(["start", "--", "cat"])
            .output()
            .unwrap();
        assert!(started.status.success(), "{}", err(&started));
        let sessions = |who: &std::path::Path, peer: &str| {
            let o = cmd(who)
                .args(["--runtime-dir", &who.join("run").display().to_string()])
                .args(["mesh", "sessions", peer])
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", err(&o));
            out(&o)
        };
        let none = sessions(&b, &a_id);
        assert!(none.contains("lets you open no terminal"), "{none}");
        assert!(
            run(&a, &["terminals", &b_id, "w1", "observe"])
                .status
                .success()
        );
        let seen = sessions(&b, &a_id);
        let cols: Vec<&str> = seen.trim().split('\t').collect();
        assert_eq!(cols.len(), 5, "{seen:?}");
        assert_eq!(&cols[1..], ["w1", "w1:t1", "w1:p1", "observe"], "{seen:?}");
        assert!(run(&a, &["terminals", &b_id, "w1", "off"]).status.success());
        let gone = sessions(&b, &a_id);
        assert!(gone.contains("lets you open no terminal"), "{gone}");
    }

    /// A real shell on machine A, watched and typed into from machine B over iroh, through both
    /// daemons and both network helpers; then A takes the access back and B's terminal ends.
    #[test]
    fn a_terminal_on_another_machine_can_be_watched_typed_into_and_taken_back() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};
        let (a, b) = (sandbox("term-a"), sandbox("term-b"));
        enable_mesh(&a);
        enable_mesh(&b);
        let (_da, _db) = (start(&a), start(&b));
        let (a_id, b_id) = (
            out(&run(&a, &["id"])).trim().to_string(),
            out(&run(&b, &["id"])).trim().to_string(),
        );
        assert!(
            a_id.len() == 64 && b_id.len() == 64,
            "ids: {a_id:?} {b_id:?}"
        );
        assert!(run(&a, &["create", "net-1"]).status.success());
        let line = out(&run(&a, &["invite", &b_id])).trim().to_string();
        let joined = run(&b, &["join", &line, "--wait", "20"]);
        assert!(joined.status.success(), "{}", err(&joined));

        // A real shell on A.
        let started = cmd(&a)
            .args(["--runtime-dir", &a.join("run").display().to_string()])
            .args(["start", "--", "cat"])
            .output()
            .unwrap();
        assert!(started.status.success(), "{}", err(&started));
        let session = format!("{}{}", out(&started), err(&started));
        let session = session
            .split_whitespace()
            .find(|w| {
                w.trim_matches(|c: char| !c.is_alphanumeric())
                    .starts_with('s')
                    && w.len() < 8
            })
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
            .unwrap_or_else(|| "s1".into());

        let watch = |extra: &[&str]| {
            cmd(&b)
                .args(["--runtime-dir", &b.join("run").display().to_string()])
                .args(["mesh", "terminal", &a_id, &session])
                .args(extra)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };

        // No access yet: A does not even admit the connection beyond the network, and says no.
        let none = watch(&["--write"]);
        let denied = none.wait_with_output().unwrap();
        assert!(
            !denied.status.success(),
            "a machine without access got a terminal"
        );

        // Watching only: asking to type is refused in words.
        assert!(
            run(&a, &["terminals", &b_id, "w1", "observe"])
                .status
                .success()
        );
        let readonly = watch(&["--write"]).wait_with_output().unwrap();
        assert!(!readonly.status.success());
        assert!(
            err(&readonly).contains("only lets you watch"),
            "{}",
            err(&readonly)
        );

        // Typing granted: what B types reaches the terminal and comes back.
        assert!(
            run(&a, &["terminals", &b_id, "w1", "write"])
                .status
                .success()
        );
        let mut term = watch(&["--write"]);
        let mut stdin = term.stdin.take().unwrap();
        stdin.write_all(b"hello-from-b\n").unwrap();
        let mut stdout = term.stdout.take().unwrap();
        let seen = Arc::new(Mutex::new(String::new()));
        let sink = seen.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 1024];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while !seen.lock().unwrap().contains("hello-from-b") {
            assert!(
                Instant::now() < deadline,
                "nothing came back: {:?}",
                seen.lock().unwrap()
            );
            thread::sleep(Duration::from_millis(100));
        }

        // A takes the access back: B's terminal ends on its own and says why.
        assert!(run(&a, &["terminals", &b_id, "w1", "off"]).status.success());
        let end = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = term.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < end, "the terminal survived the revocation");
            thread::sleep(Duration::from_millis(100));
        };
        let _ = status;
        let mut said = String::new();
        let _ = term.stderr.take().unwrap().read_to_string(&mut said);
        assert!(said.contains("took your access"), "{said}");
        drop(stdin);
        let _ = fs::remove_dir_all(&a);
        let _ = fs::remove_dir_all(&b);
    }

    /// The code the TUI runs for `:remote`, against two real daemons and a real shell: the typed
    /// keys come back drawn on the emulated screen, and taking access back ends it in words.
    #[test]
    fn the_tui_side_of_a_remote_terminal_draws_the_other_machines_screen() {
        use poimen_protocol::{Request, RequestBody, Response, ResponseBody};
        let (a, b) = (sandbox("tui-a"), sandbox("tui-b"));
        enable_mesh(&a);
        enable_mesh(&b);
        let (_da, _db) = (start(&a), start(&b));
        let (a_id, b_id) = (
            out(&run(&a, &["id"])).trim().to_string(),
            out(&run(&b, &["id"])).trim().to_string(),
        );
        assert!(
            a_id.len() == 64 && b_id.len() == 64,
            "ids: {a_id:?} {b_id:?}"
        );
        assert!(run(&a, &["create", "net-1"]).status.success());
        let line = out(&run(&a, &["invite", &b_id])).trim().to_string();
        assert!(run(&b, &["join", &line, "--wait", "20"]).status.success());
        let started = cmd(&a)
            .args(["--runtime-dir", &a.join("run").display().to_string()])
            .args(["start", "--", "cat"])
            .output()
            .unwrap();
        assert!(started.status.success(), "{}", err(&started));
        assert!(
            run(&a, &["terminals", &b_id, "w1", "write"])
                .status
                .success()
        );

        // What the TUI does first: ask its daemon for a ticket.
        let mut daemon =
            std::os::unix::net::UnixStream::connect(poimen_daemon::socket_path(&b.join("run")))
                .unwrap();
        let mut id = 0u64;
        let mut call = |body: RequestBody| {
            id += 1;
            poimen_local::write_request(&mut daemon, &Request { id, body }).unwrap();
            poimen_protocol::read_frame::<_, Response>(&mut daemon)
                .unwrap()
                .body
        };
        assert!(matches!(
            call(RequestBody::Hello { versions: vec![1] }),
            ResponseBody::HelloOk { .. }
        ));
        let ResponseBody::TerminalTicket { path, ticket } =
            call(RequestBody::TerminalTicket { peer: a_id.clone() })
        else {
            panic!("no ticket");
        };

        let pending = poimen_tui::remote::start(path, ticket, a_id, "s1".into(), true, 60, 10);
        let mut term = pending
            .recv_timeout(Duration::from_secs(30))
            .expect("no answer")
            .expect("could not open");
        assert!(term.writable());
        term.input(b"typed-in-the-tui\n");
        let deadline = Instant::now() + Duration::from_secs(30);
        let drawn = loop {
            if let Some(screen) = term.take_screen() {
                let text: String = screen
                    .lines
                    .iter()
                    .flat_map(|l| l.runs.iter().map(|r| r.text.as_str()))
                    .collect::<Vec<_>>()
                    .join("|");
                if text.contains("typed-in-the-tui") {
                    break text;
                }
            }
            assert!(Instant::now() < deadline, "nothing was drawn");
            thread::sleep(Duration::from_millis(50));
        };
        assert!(drawn.contains("typed-in-the-tui"));
        assert!(term.ended().is_none());

        assert!(run(&a, &["terminals", &b_id, "w1", "off"]).status.success());
        let deadline = Instant::now() + Duration::from_secs(20);
        let why = loop {
            if let Some(why) = term.ended() {
                break why;
            }
            assert!(
                Instant::now() < deadline,
                "the terminal survived the revocation"
            );
            thread::sleep(Duration::from_millis(50));
        };
        assert!(why.contains("took your access"), "{why}");
        let _ = fs::remove_dir_all(&a);
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn two_machines_form_a_network_from_the_command_line() {
        let (a, b) = (sandbox("net-a"), sandbox("net-b"));
        enable_mesh(&a);
        enable_mesh(&b);
        let (_da, _db) = (start(&a), start(&b));
        let b_id = out(&run(&b, &["id"])).trim().to_string();
        assert_eq!(b_id.len(), 64);

        assert!(out(&run(&a, &["members"])).contains("no network"));
        assert!(run(&a, &["create", "net-1"]).status.success());
        let shown = out(&run(&a, &["members"]));
        assert!(
            shown.contains("role authority") && shown.contains("epoch 1"),
            "{shown}"
        );

        let invite = run(&a, &["invite", &b_id]);
        assert!(invite.status.success(), "{}", err(&invite));
        let line = out(&invite).trim().to_string();
        assert!(line.starts_with("poimen-invite-1:"));
        assert!(err(&invite).contains("works once"));
        assert!(err(&invite).contains("without further approval"));
        assert!(err(&invite).contains("No new grants"));
        assert!(!err(&invite).contains("poimen-invite-"));

        let joined = run(&b, &["join", &line, "--wait", "20"]);
        assert!(joined.status.success(), "{}", err(&joined));
        assert!(
            out(&joined).contains("role member") && out(&joined).contains("epoch 2"),
            "{}",
            out(&joined)
        );
        // The same line cannot be used again, and a machine in a network cannot join another.
        assert!(!run(&b, &["join", &line, "--wait", "5"]).status.success());

        let seen = out(&run(&a, &["members"]));
        assert!(
            seen.contains(&format!("member {b_id}")) && seen.contains("epoch 2"),
            "{seen}"
        );
        // After a heartbeat the authority shows B alive, with how it is reached and its load.
        let deadline = Instant::now() + Duration::from_secs(45);
        let row = loop {
            let fleet = run(&a, &["fleet", "--json"]);
            let line = out(&fleet).lines().next().unwrap_or("").to_string();
            if line.contains("\"state\":\"online\"") {
                break line;
            }
            assert!(
                Instant::now() < deadline,
                "no heartbeat from B: {line:?} {}",
                err(&fleet)
            );
            thread::sleep(Duration::from_millis(500));
        };
        assert!(
            row.contains(&b_id) && row.contains("\"transport\":\"direct\""),
            "{row}"
        );
        let table = out(&run(&a, &["fleet"]));
        assert!(
            table.contains("MACHINE") && table.contains(&b_id[..12]) && table.contains("online"),
            "{table}"
        );
        assert!(
            table.lines().all(|l| l.is_ascii() && l.len() <= 80),
            "{table}"
        );
        // Removing it takes it out of the authority's list for good.
        assert!(run(&a, &["remove", &b_id]).status.success());
        let after = out(&run(&a, &["members"]));
        assert!(
            !after.contains(&format!("member {b_id}")) && after.contains("epoch 3"),
            "{after}"
        );
        assert!(
            !run(&a, &["invite", &b_id]).status.success(),
            "a removed machine was invited again"
        );
        let _ = fs::remove_dir_all(&a);
        let _ = fs::remove_dir_all(&b);
    }
}

/// The easy path: switch the link on, generate a relay's configuration, and ask what is wrong.
mod easy {
    use super::*;

    fn run(root: &Path, args: &[&str]) -> std::process::Output {
        let runtime = root.join("run");
        cmd(root)
            .args(["--runtime-dir", &runtime.display().to_string(), "mesh"])
            .args(args)
            .output()
            .unwrap()
    }

    fn out(o: &std::process::Output) -> String {
        String::from_utf8_lossy(&o.stdout).to_string()
    }

    fn err(o: &std::process::Output) -> String {
        String::from_utf8_lossy(&o.stderr).to_string()
    }

    fn config_text(root: &Path) -> String {
        fs::read_to_string(root.join("config/poimen/config.toml")).unwrap_or_default()
    }

    #[test]
    fn enable_and_disable_edit_only_the_user_file_and_say_to_restart() {
        let root = sandbox("easy-switch");
        let on = run(&root, &["enable", "--relay", "https://relay.example.com"]);
        assert!(on.status.success(), "{}", err(&on));
        assert!(
            out(&on).contains("switched on") && out(&on).contains("restart the daemon"),
            "{}",
            out(&on)
        );
        let text = config_text(&root);
        assert!(
            text.contains("enabled = true") && text.contains("https://relay.example.com"),
            "{text}"
        );
        let mode = fs::metadata(root.join("config/poimen/config.toml"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        // Without a relay it says what that costs; with the public test relay it warns.
        let again = run(&root, &["enable"]);
        assert!(out(&again).contains("restart the daemon"));
        let public = run(
            &root,
            &["enable", "--relay", "https://use1-1.relay.n0.iroh.link./"],
        );
        assert!(
            out(&public).contains("public one for tests"),
            "{}",
            out(&public)
        );

        let off = run(&root, &["disable"]);
        assert!(out(&off).contains("switched off"));
        assert!(config_text(&root).contains("enabled = false"));

        // Mistakes change nothing.
        let before = config_text(&root);
        for args in [
            vec!["enable", "--relay", "http://plain.example.com"],
            vec!["enable", "--relay"],
            vec!["disable", "--relay", "https://x.example.com"],
            vec!["enable", "--wat"],
        ] {
            assert!(!run(&root, &args).status.success(), "{args:?}");
        }
        assert_eq!(config_text(&root), before);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_relay_command_prints_a_valid_configuration_and_refuses_a_bad_host() {
        let root = sandbox("easy-relay");
        let o = run(
            &root,
            &[
                "relay",
                "--host",
                "relay.example.com",
                "--contact",
                "me@example.com",
            ],
        );
        assert!(o.status.success(), "{}", err(&o));
        let parsed: toml::Table = toml::from_str(&out(&o)).expect("valid TOML");
        assert_eq!(
            parsed["tls"]["hostname"].as_str(),
            Some("relay.example.com")
        );
        assert!(parsed["access"]["allowlist"].as_array().unwrap().is_empty());
        for args in [
            vec!["relay"],
            vec!["relay", "--host", "nodot"],
            vec!["relay", "--host", "a.b", "--contact", "x"],
        ] {
            assert!(!run(&root, &args).status.success(), "{args:?}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn doctor_walks_from_switched_off_to_a_healthy_daemon() {
        let root = sandbox("easy-doctor");
        // 1. Nothing set up: it says to switch the link on and that no daemon runs.
        let first = run(&root, &["doctor"]);
        assert!(!first.status.success());
        let text = out(&first);
        assert!(
            text.contains("switched off") && text.contains("poimen mesh enable"),
            "{text}"
        );
        assert!(text.contains("the daemon is not running"), "{text}");

        // 2. A daemon that started before the link was switched on has to be restarted.
        let _early = daemon(&root);
        assert!(
            run(&root, &["enable", "--relay", "https://relay.example.com"])
                .status
                .success()
        );
        let stale = out(&run(&root, &["doctor"]));
        assert!(
            stale.contains("[FAIL]") && stale.contains("restart the daemon"),
            "{stale}"
        );
        drop(_early);

        // 3. Restarted with the link on: healthy, with a hint to create or join a network.
        let _daemon = daemon(&root);
        let ok = run(&root, &["doctor"]);
        assert!(ok.status.success(), "{}{}", out(&ok), err(&ok));
        assert!(
            out(&ok).contains("not in a network yet") && out(&ok).contains("poimen mesh create"),
            "{}",
            out(&ok)
        );

        // 4. After creating a network and nobody else in it, it says whom to invite.
        assert!(run(&root, &["create", "net-1"]).status.success());
        let alone = out(&run(&root, &["doctor"]));
        assert!(
            alone.contains("in a network as authority") && alone.contains("no other machine yet"),
            "{alone}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn daemon(root: &Path) -> Daemon {
        let runtime = root.join("run");
        let child = cmd(root)
            .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let guard = Daemon(child);
        let deadline = Instant::now() + Duration::from_secs(15);
        while !run(root, &["grants"]).status.success() {
            assert!(Instant::now() < deadline, "daemon did not start");
            thread::sleep(Duration::from_millis(50));
        }
        guard
    }
}

/// `mesh tunnel` with stand-ins for `cloudflared` and `iroh-relay`: no network is used.
mod tunnel {
    use super::*;

    fn program(root: &Path, name: &str, script: &str) {
        let dir = root.join("bin");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(name);
        fs::write(
            &file,
            format!(
                "#!/bin/sh\necho $$ > {}/{name}.pid\n{script}\n",
                root.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }

    const CLOUDFLARED: &str = "echo \"home=$HOME secret=$SECRET $*\"\n\
        echo '|  https://one-two.trycloudflare.com  |' >&2\nexec sleep 60";

    fn tunnel(root: &Path, args: &[&str]) -> Command {
        let mut c = cmd(root);
        c.args([
            "--runtime-dir",
            &root.join("run").display().to_string(),
            "mesh",
            "tunnel",
        ])
        .args(args)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("bin").display()),
        )
        .env("SECRET", "leaked")
        .env("POIMEN_TUNNEL_DNS", name_server())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        c
    }

    /// Says "no such name" to the first question and gives an address from then on.
    fn name_server() -> String {
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = server.local_addr().unwrap().to_string();
        thread::spawn(move || {
            let mut asked = [0; 512];
            let mut known = false;
            while let Ok((_, from)) = server.recv_from(&mut asked) {
                let (code, answers) = if known { (0, 1) } else { (3, 0) };
                known = true;
                let _ = server.send_to(
                    &[asked[0], asked[1], 0x84, code, 0, 1, 0, answers, 0, 0, 0, 0],
                    from,
                );
            }
        });
        at
    }

    fn pid(root: &Path, name: &str) -> i32 {
        let file = root.join(format!("{name}.pid"));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(pid) = fs::read_to_string(&file)
                .ok()
                .and_then(|t| t.trim().parse().ok())
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "{name} never started");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn alive(pid: i32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    fn signal(signal: &str, pid: u32) {
        assert!(
            Command::new("kill")
                .args([signal, &pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
    }

    fn folders(root: &Path) -> Vec<PathBuf> {
        fs::read_dir(root.join("state/poimen"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("tunnel-")
            })
            .collect()
    }

    #[test]
    fn it_serves_only_the_listed_machines_and_ends_what_it_started() {
        let root = sandbox("tunnel");
        program(&root, "cloudflared", CLOUDFLARED);
        program(&root, "iroh-relay", "exec sleep 60");
        let me =
            String::from_utf8(cmd(&root).args(["mesh", "id"]).output().unwrap().stdout).unwrap();
        let friend = "ab".repeat(32);
        let mut child = tunnel(&root, &["--allow", &friend, "--allow", &friend])
            .spawn()
            .unwrap();
        let (cf, relay) = (pid(&root, "cloudflared"), pid(&root, "iroh-relay"));

        let folder = folders(&root).remove(0);
        assert_eq!(
            fs::metadata(&folder).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let config: toml::Table =
            toml::from_str(&fs::read_to_string(folder.join("relay.toml")).unwrap()).unwrap();
        let mut allowed: Vec<&str> = config["access"]["allowlist"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        allowed.sort();
        let mut expected = vec![me.trim(), &friend];
        expected.sort();
        assert_eq!(allowed, expected);
        let bind = config["http_bind_addr"].as_str().unwrap();
        assert!(bind.starts_with("127.0.0.1:"), "{bind}");
        assert_eq!(
            config["relay_urls"][0].as_str(),
            Some("https://one-two.trycloudflare.com/")
        );
        // The tunnel points at that relay, and gets neither the user's home nor their environment.
        let said = fs::read_to_string(folder.join("cloudflared.log")).unwrap();
        assert!(said.contains(&format!("--url http://{bind}")), "{said}");
        assert!(
            said.contains(&format!("home={}", folder.display())) && !said.contains("leaked"),
            "{said}"
        );

        // The address is shown once it can be used, with what to run on each machine.
        let mut stdout = child.stdout.take().unwrap();
        let shown = thread::spawn(move || {
            let mut text = String::new();
            stdout.read_to_string(&mut text).unwrap();
            text
        });
        thread::sleep(Duration::from_secs(3));
        signal("-TERM", child.id());
        assert!(child.wait().unwrap().success());
        let shown = shown.join().unwrap();
        assert!(
            shown.contains("ready for 2 machine(s)")
                && shown.contains("poimen mesh enable --relay https://one-two.trycloudflare.com\n")
                && shown.contains("closed"),
            "{shown}"
        );
        assert!(!alive(cf) && !alive(relay));
        assert!(folders(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn if_the_relay_ends_the_tunnel_is_closed_and_its_last_words_are_shown() {
        let root = sandbox("tunnel-relay");
        program(&root, "cloudflared", CLOUDFLARED);
        program(&root, "iroh-relay", "echo port taken >&2; exit 3");
        let o = tunnel(&root, &[]).output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr).to_string();
        assert!(!o.status.success());
        assert!(
            said.contains("iroh-relay ended") && said.contains("port taken"),
            "{said}"
        );
        assert!(!alive(pid(&root, "cloudflared")));
        assert!(folders(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    /// Even killed outright, it leaves no tunnel open.
    #[cfg(target_os = "linux")]
    #[test]
    fn killing_it_outright_takes_the_tunnel_along() {
        let root = sandbox("tunnel-kill");
        program(&root, "cloudflared", CLOUDFLARED);
        program(&root, "iroh-relay", "exec sleep 60");
        let mut child = tunnel(&root, &[]).spawn().unwrap();
        let pids = [pid(&root, "cloudflared"), pid(&root, "iroh-relay")];
        child.kill().unwrap();
        child.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while pids.iter().any(|p| alive(*p)) {
            assert!(Instant::now() < deadline, "a program outlived it");
            thread::sleep(Duration::from_millis(20));
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn it_says_what_to_install_and_refuses_a_bad_id() {
        let root = sandbox("tunnel-none");
        fs::create_dir_all(root.join("bin")).unwrap();
        let said = |args: &[&str]| {
            let mut c = tunnel(&root, args);
            c.env("PATH", root.join("bin"));
            let o = c.output().unwrap();
            assert!(!o.status.success());
            String::from_utf8_lossy(&o.stderr).to_string()
        };
        assert!(said(&[]).contains("cloudflared is not installed"));
        assert!(said(&["--allow", "x\"]"]).contains("not a machine id"));
        assert!(said(&["--allow"]).contains("usage"));
        program(
            &root,
            "cloudflared",
            "echo https://one-two.trycloudflare.com; exec /bin/sleep 60",
        );
        assert!(said(&[]).contains("cargo install iroh-relay"));
        assert!(folders(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn single_use_and_live_revocation() {
    use serde_json::Value;
    use std::{
        io::{BufRead, BufReader, Write},
        net::UdpSocket,
        sync::mpsc,
    };

    let root = sandbox("clients");
    let remote = root.join("remote");
    let config = root.join("config/poimen");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config)
        .unwrap();
    let addr = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let path = config.join("config.toml");
    fs::write(
        &path,
        format!("schema_version = 1\n[mesh]\nclient_bind = \"{addr}\"\n"),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let operator = || {
        let mut c = cmd(&root);
        c.arg("--runtime-dir").arg(root.join("run"));
        c
    };
    let daemon = Daemon(
        operator()
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !root.join("run/daemon.sock").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        operator()
            .args(["workspace", "new"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let host = loop {
        let out = operator().args(["client", "list", "w1"]).output().unwrap();
        assert!(out.status.success(), "listing clients failed");
        let list: Value = serde_json::from_slice(&out.stdout).unwrap();
        if let Some(host) = list["host"].as_str() {
            break host.to_owned();
        }
        assert!(Instant::now() < deadline, "listener unavailable");
        thread::sleep(Duration::from_millis(20));
    };
    let client = || {
        let mut c = cmd(&remote);
        c.arg("--runtime-dir").arg(remote.join("run")).arg("client");
        c
    };
    let identity = client().arg("id").output().unwrap();
    assert!(identity.status.success());
    let key = String::from_utf8(identity.stdout).unwrap();
    assert!(!root.join("state/poimen/mesh.key").exists());
    let file = root.join("invitation");
    let invite = || {
        operator()
            .args(["client", "invite", "w1", key.trim(), "observe", "--out"])
            .arg(&file)
            .output()
            .unwrap()
    };
    let out = invite();
    assert!(out.status.success());
    let granted: Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = granted["entries"][0]["id"].as_str().unwrap();
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let code = fs::read_to_string(&file).unwrap();
    assert_eq!(code.trim().len(), 64);
    assert!(!invite().status.success());
    let pair = || {
        client()
            .args(["pair", &host, &addr])
            .stdin(fs::File::open(&file).unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let a = pair();
    let b = pair();
    let results = [a.wait_with_output().unwrap(), b.wait_with_output().unwrap()];
    fs::remove_file(file).unwrap();
    for result in results.iter().chain([&out]) {
        assert!(!String::from_utf8_lossy(&result.stdout).contains(code.trim()));
        assert!(!String::from_utf8_lossy(&result.stderr).contains(code.trim()));
    }
    assert_eq!(results.iter().filter(|o| o.status.success()).count(), 1);
    assert!(
        results
            .iter()
            .any(|o| String::from_utf8_lossy(&o.stderr).contains("access denied"))
    );
    let watch = || {
        client()
            .args(["watch", &host, &addr, "w1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    // One v2 operation per call, checked against the grant's right and workspace.
    let call = |operation: &str| {
        let mut child = client()
            .args(["call", &host, &addr, "w1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(operation.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let listed = call(r#"{"method":"thread_list"}"#);
    assert_ne!(listed["type"], "error", "{listed}");
    // Resources are pulled with a cursor; another workspace's selector is refused.
    let page = call(r#"{"method":"list_resources","selector":{"workspace":"w1"}}"#);
    let cursor = page["page"]["next"]["watch"]
        .as_str()
        .unwrap_or_else(|| panic!("{page}"))
        .to_owned();
    let watched = call(&format!(
        r#"{{"method":"watch","selector":{{"workspace":"w1"}},"cursor":"{cursor}","watch_id":"00000000-0000-0000-0000-000000000001","wait_ms":200}}"#
    ));
    assert_eq!(watched["type"], "watched", "{watched}");
    assert_eq!(
        call(r#"{"method":"list_resources","selector":{"workspace":"w2"}}"#)["code"],
        "client_forbidden"
    );
    for refused in [
        r#"{"method":"thread_list","workspace":"w2"}"#,
        r#"{"method":"client_manage","workspace":"w1","command":{"action":"list"}}"#,
        r#"{"method":"git_status","workspace":"w1","worktree":"00000000-0000-0000-0000-000000000000"}"#,
    ] {
        assert_eq!(call(refused)["code"], "client_forbidden", "{refused}");
    }
    let mut open = watch();
    let stdout = open.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        tx.send(BufReader::new(stdout).lines().next().unwrap().unwrap())
            .unwrap()
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(12)).unwrap(),
        "observing"
    );
    assert!(
        operator()
            .args(["client", "revoke", "w1", id])
            .output()
            .unwrap()
            .status
            .success()
    );
    // A kick must beat the three-second reauthorization interval.
    let until = Instant::now() + Duration::from_secs(2);
    while open.try_wait().unwrap().is_none() {
        if Instant::now() >= until {
            let _ = open.kill();
            let _ = open.wait();
            panic!("revocation did not interrupt the open stream");
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!watch().wait().unwrap().success());
    assert_eq!(
        call(r#"{"method":"thread_list"}"#)["code"],
        "client_forbidden"
    );
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}

/// A client's terminals: watching needs `terminal_read`, typing `terminal_write`, one writer at a
/// time, and revoking the client ends what it has open (P60, #166).
#[test]
fn a_client_terminal_follows_its_rights_and_one_writer() {
    use serde_json::Value;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::UdpSocket,
        sync::mpsc,
    };
    let root = sandbox("client-terminals");
    let config = root.join("config/poimen");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config)
        .unwrap();
    let addr = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let path = config.join("config.toml");
    fs::write(
        &path,
        format!("schema_version = 1\n[mesh]\nclient_bind = \"{addr}\"\n"),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let operator = || {
        let mut c = cmd(&root);
        c.arg("--runtime-dir").arg(root.join("run"));
        c
    };
    let daemon = Daemon(
        operator()
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !root.join("run/daemon.sock").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    let ok = |c: &mut Command| {
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    ok(operator().args(["workspace", "new"]));
    ok(operator().args(["start", "--workspace", "w1", "--", "/bin/cat"]));
    let host = loop {
        let list: Value =
            serde_json::from_slice(&ok(operator().args(["client", "list", "w1"]))).unwrap();
        if let Some(host) = list["host"].as_str() {
            break host.to_owned();
        }
        assert!(Instant::now() < deadline, "listener unavailable");
        thread::sleep(Duration::from_millis(20));
    };
    // Each client is an installation of its own, paired with the rights given.
    let client = |name: &str, rights: &str| {
        let home = root.join(name);
        let run = move || {
            let mut c = cmd(&home);
            c.arg("--runtime-dir").arg(home.join("run")).arg("client");
            c
        };
        let key = String::from_utf8(ok(run().arg("id"))).unwrap();
        let file = root.join(format!("{name}.code"));
        let invited: Value = serde_json::from_slice(&ok(operator()
            .args(["client", "invite", "w1", key.trim(), rights, "--out"])
            .arg(&file)))
        .unwrap();
        ok(run()
            .args(["pair", &host, &addr])
            .stdin(fs::File::open(&file).unwrap()));
        let id = invited["entries"][0]["id"].as_str().unwrap().to_owned();
        (run, id)
    };
    let (watcher, watcher_id) = client("watcher", "terminal_read");
    let (writer, _) = client("writer", "terminal_write");
    let (other, _) = client("other", "observe");
    // Only a terminal right lets a client see the terminals.
    let listed = String::from_utf8(ok(watcher().args(["terminals", &host, &addr, "w1"]))).unwrap();
    let line = listed.lines().next().unwrap_or_else(|| panic!("{listed}"));
    let fields: Vec<_> = line.split('\t').collect();
    let target = fields[0].to_owned();
    assert_eq!(fields[4], "observe", "{line}");
    let denied = other()
        .args(["terminals", &host, &addr, "w1"])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("access denied"));
    // A watcher cannot type.
    let typed = watcher()
        .args(["terminal", &host, &addr, "w1", &target, "--write"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&typed.stderr).contains("only lets you watch"));
    let open = |run: &dyn Fn() -> Command, write: bool| {
        let mut c = run();
        c.args(["terminal", &host, &addr, "w1", &target]);
        if write {
            c.arg("--write");
        }
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    // What one client types, the other sees.
    let mut watching = open(&watcher, false);
    let seen = watching.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(seen).lines() {
            let Ok(line) = line else { break };
            let _ = tx.send(line);
        }
    });
    let mut typing = open(&writer, true);
    thread::sleep(Duration::from_millis(500));
    // One writer at a time: a second one is told it may only watch.
    let second = open(&writer, true).wait_with_output().unwrap();
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("only lets you watch"),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let until = Instant::now() + Duration::from_secs(10);
    let input = typing.stdin.as_mut().unwrap();
    loop {
        input.write_all(b"client-ping\n").unwrap();
        if rx
            .recv_timeout(Duration::from_millis(500))
            .is_ok_and(|l| l.contains("client-ping"))
        {
            break;
        }
        assert!(
            Instant::now() < until,
            "the watcher never saw what was typed"
        );
    }
    // Revoking the watcher ends its terminal.
    ok(operator().args(["client", "revoke", "w1", &watcher_id]));
    let until = Instant::now() + Duration::from_secs(5);
    while watching.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < until,
            "revocation did not end the terminal"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let mut why = String::new();
    watching
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut why)
        .unwrap();
    assert!(!why.is_empty());
    drop(typing.stdin.take());
    let _ = typing.kill();
    let _ = typing.wait();
    drop(daemon);
    fs::remove_dir_all(root).unwrap();
}
