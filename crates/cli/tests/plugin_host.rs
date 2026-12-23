//! Plugins run by the real binary, one process each, and stopped from outside (#176).
use poimen_config::plugins::{Permission, Plugin};
use poimen_daemon::plugins::{Failure, Host, Limits};
use serde_json::json;
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

mod lab;
use lab::Lab;

const EVENT: &str = "session.exited";

fn exe() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_poimen"))
}

fn plugin(code: &str) -> Plugin {
    Plugin {
        id: "aviso".into(),
        version: "1.0.0".into(),
        permissions: [Permission::SessionsRead].into(),
        manifest: String::new(),
        code: code.into(),
    }
}

/// Room for a loaded machine, for the tests that are not about time.
const RELAXED: Limits = Limits {
    start: Duration::from_secs(10),
    call: Duration::from_secs(10),
};

fn start(code: &str) -> Result<Host, Failure> {
    Host::start(exe(), &plugin(code), RELAXED)
}

/// Start a plugin whose handler for the event has this body.
fn handler(body: &str) -> Host {
    start(&on_event(body)).unwrap()
}

fn on_event(body: &str) -> String {
    format!("poimen.on('{EVENT}', function(event) {body} end)")
}

/// The documented time for a call, with a relaxed start.
fn strict_call(body: &str) -> Host {
    let limits = Limits {
        start: RELAXED.start,
        ..Limits::default()
    };
    Host::start(exe(), &plugin(&on_event(body)), limits).unwrap()
}

fn alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn gone(pid: u32) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while alive(pid) {
        if Instant::now() > until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[test]
fn a_plugin_keeps_its_state_between_events() {
    let mut h = start(&format!(
        "local n = 0
         poimen.on('{EVENT}', function(event)
           n = n + 1
           assert(event.uid == 's' .. n)
         end)"
    ))
    .unwrap();
    for uid in ["s1", "s2", "s3"] {
        h.call(EVENT, &json!({ "uid": uid })).unwrap();
    }
    assert!(alive(h.pid()));
    let pid = h.pid();
    drop(h);
    assert!(gone(pid));
}

#[test]
fn an_event_without_a_handler_does_nothing() {
    let mut h = start("local x = 1").unwrap();
    h.call(EVENT, &json!({})).unwrap();
}

#[test]
fn the_largest_source_that_validation_accepts_can_start() {
    // Newlines double in JSON, so this would not fit in one protocol frame.
    let mut h = start(&"\n".repeat(64 * 1024)).unwrap();
    h.call(EVENT, &json!({})).unwrap();
}

#[test]
fn a_handler_over_its_time_is_killed_and_stays_stopped() {
    let slow = "string.find(string.rep('a', 40), string.rep('a*', 40) .. 'b')";
    for body in ["while true do end", slow] {
        let mut h = strict_call(body);
        let (pid, at) = (h.pid(), Instant::now());
        assert_eq!(
            h.call(EVENT, &json!({})),
            Err(Failure::CallTimeout),
            "{body}"
        );
        assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
        assert!(!alive(pid));
        // The cause is kept, and nothing starts it again.
        assert_eq!(h.call(EVENT, &json!({})), Err(Failure::CallTimeout));
        assert_eq!(h.failure(), Some(&Failure::CallTimeout));
    }
}

#[test]
fn a_start_over_its_time_is_killed() {
    let at = Instant::now();
    let looping = Host::start(exe(), &plugin("while true do end"), Limits::default());
    assert_eq!(looping.err(), Some(Failure::StartTimeout));
    assert!(at.elapsed() < Duration::from_secs(3));
}

#[test]
fn memory_over_the_limit_stops_the_plugin() {
    let grow = "local t = {} for i = 1, 1e9 do t[i] = string.rep('x', 1024) .. i end";
    for code in [grow, "local s = string.rep('x', 64 * 1024 * 1024)"] {
        assert_eq!(start(code).err(), Some(Failure::Memory), "{code}");
        let mut h = handler(code);
        let pid = h.pid();
        assert_eq!(h.call(EVENT, &json!({})), Err(Failure::Memory), "{code}");
        assert!(!alive(pid));
    }
}

#[test]
fn nothing_outside_the_plugin_is_reachable() {
    for name in [
        "io",
        "os",
        "debug",
        "package",
        "require",
        "load",
        "loadfile",
        "dofile",
        "pcall",
        "xpcall",
        "coroutine",
        "collectgarbage",
        "print",
        "getmetatable",
        "setmetatable",
        "rawset",
        "_G",
    ] {
        start(&format!("assert({name} == nil)")).unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    for code in [
        "io.open('/etc/passwd')",
        "os.execute('true')",
        "os.getenv('HOME')",
        "require('socket')",
        "package.loadlib('libc.so.6', '*')",
    ] {
        assert!(
            matches!(start(code).err(), Some(Failure::Plugin(_))),
            "{code}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_process_gets_no_environment_terminal_or_extra_files() {
    let h = start("local x = 1").unwrap();
    let proc = PathBuf::from(format!("/proc/{}", h.pid()));
    assert!(fs::read(proc.join("environ")).unwrap().is_empty());
    assert_eq!(fs::read_link(proc.join("cwd")).unwrap(), Path::new("/"));
    for fd in fs::read_dir(proc.join("fd")).unwrap() {
        let target = fs::read_link(fd.unwrap().path()).unwrap();
        let target = target.to_string_lossy().into_owned();
        assert!(
            target == "/dev/null" || target.starts_with("socket:"),
            "{target}"
        );
    }
}

#[test]
fn errors_are_short_plain_text() {
    let Some(Failure::Plugin(text)) = start("error('\\27[31m' .. string.rep('x', 5000))").err()
    else {
        panic!("expected a plugin error");
    };
    assert!(text.chars().count() <= 256 && !text.contains(char::is_control));
    for (code, cause) in [
        ("this is not lua", "syntax"),
        (
            "poimen.on('session.unknown', function() end)",
            "unknown event",
        ),
        ("poimen.on('session.exited', 1)", "function"),
        (
            "local f = function() end poimen.on('session.exited', f) poimen.on('session.exited', f)",
            "already",
        ),
    ] {
        let e = start(code).expect_err(code).to_string();
        assert!(e.contains(cause), "{code}: {e}");
    }
    let mut h = handler("local x = event.missing.field");
    assert!(matches!(h.call(EVENT, &json!({})), Err(Failure::Plugin(_))));
}

#[test]
fn a_failing_plugin_leaves_the_others_and_a_real_shell_alone() {
    let lab = Lab::start();
    lab.cli(&["start", "--workspace", "w1", "--", "/bin/sh"]);
    let shell = || -> u32 {
        let out = Lab::command(&lab.root)
            .args(["inspect", "s1"])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let line = text.lines().find_map(|l| l.strip_prefix("child_pid: "));
        line.unwrap().trim().parse().unwrap()
    };
    let before = shell();
    let mut good = handler("local x = 1");
    let mut bad = strict_call("while true do end");
    assert!(bad.call(EVENT, &json!({})).is_err());
    assert!(start("error('no')").is_err());
    good.call(EVENT, &json!({})).unwrap();
    assert_eq!(shell(), before);
    assert!(alive(before));
}

#[test]
fn a_looping_plugin_ends_when_its_channel_closes() {
    // What the kernel does to the channel when the daemon dies without cleaning up.
    let (ours, theirs) = UnixStream::pair().unwrap();
    let mut child = Command::new(exe())
        .arg("plugin-host")
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(theirs)))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    poimen_daemon::plugins::send_start(&mut &ours, &plugin("while true do end")).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none(), "it should be looping");
    drop(ours);
    let ended = ends(&mut child);
    let _ = child.kill();
    assert!(ended);
}

fn ends(child: &mut Child) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Not a test by itself: the process that the next test kills.
#[test]
fn supervisor_to_kill() {
    if std::env::var_os("POIMEN_TEST_SUPERVISOR").is_none() {
        return;
    }
    let h = start("local x = 1").unwrap();
    println!("plugin-pid {}", h.pid());
    std::thread::sleep(Duration::from_secs(30));
}

#[test]
fn killing_the_supervisor_leaves_no_plugin_behind() {
    let mut supervisor = Command::new(std::env::current_exe().unwrap())
        .args(["supervisor_to_kill", "--exact", "--nocapture"])
        .env("POIMEN_TEST_SUPERVISOR", "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = BufReader::new(supervisor.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find_map(|l| l.split("plugin-pid ").nth(1)?.trim().parse().ok())
        .expect("the supervisor prints the plugin's pid");
    assert!(alive(pid));
    supervisor.kill().unwrap();
    supervisor.wait().unwrap();
    assert!(gone(pid));
}

/// `cargo test --release -p poimen-cli --test plugin_host -- --ignored --nocapture cost`
#[cfg(target_os = "linux")]
#[test]
#[ignore = "measurement"]
fn cost_of_one_plugin() {
    let mut starts = Vec::new();
    let mut calls = Vec::new();
    let mut memory = Vec::new();
    for _ in 0..50 {
        let at = Instant::now();
        let mut h = handler("local x = event.uid");
        starts.push(at.elapsed().as_micros() as u64);
        for _ in 0..100 {
            let at = Instant::now();
            h.call(EVENT, &json!({ "uid": "s1" })).unwrap();
            calls.push(at.elapsed().as_micros() as u64);
        }
        let rollup = fs::read_to_string(format!("/proc/{}/smaps_rollup", h.pid())).unwrap();
        let kib = |key: &str| -> u64 {
            let line = rollup.lines().find(|l| l.starts_with(key)).unwrap();
            line.split_whitespace().nth(1).unwrap().parse().unwrap()
        };
        memory.push((kib("Rss:"), kib("Pss:"), kib("Private_Dirty:")));
    }
    for (name, v) in [("start", &mut starts), ("call", &mut calls)] {
        v.sort();
        let at = |p: usize| v[(v.len() - 1) * p / 100];
        println!("{name} us: p50 {} p95 {} max {}", at(50), at(95), at(100));
    }
    memory.sort();
    println!("memory KiB (rss, pss, private dirty): {:?}", memory[25]);
}
