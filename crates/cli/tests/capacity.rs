//! Real daemon, holder and authenticated loopback mesh. No external provider.
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn binary() -> PathBuf {
    std::env::var_os("POIMEN_CAPACITY_TEST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_poimen")))
}

struct Host {
    dir: PathBuf,
    daemon: Option<Child>,
}

fn until(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(45), "timed out");
        thread::sleep(Duration::from_millis(150));
    }
}

impl Host {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("cap-{}", Uuid::now_v7().simple()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        for name in ["config", "config/poimen", "bin"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir.join(name))
                .unwrap();
        }
        let worker = dir.join("bin/claude");
        fs::write(&worker,format!("#!/bin/sh\necho started >> '{0}/starts'\nwhile [ ! -f '{0}/done' ]; do sleep 0.1; done\necho done\n",dir.display())).unwrap();
        fs::set_permissions(worker, fs::Permissions::from_mode(0o700)).unwrap();
        Self { dir, daemon: None }
    }
    fn configure(&self, mesh: bool, hosts: &[&str]) {
        let file = self.dir.join("config/poimen/config.toml");
        fs::write(
            &file,
            format!(
                r#"schema_version = 1
[mesh]
enabled = {mesh}
bind = "127.0.0.1"
[roles.tester]
vendor = "claude"
[autonomy.workers]
enabled = true
allowed_hosts = {hosts:?}
allowed_providers = ["claude"]
max_transfer_bytes = 1024
[autonomy.workers.pressure]
high_percent = 100
recovery_percent = 80
"#
            ),
        )
        .unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fn cmd(&self) -> Command {
        let mut c = Command::new(binary());
        c.env_clear()
            .env("HOME", &self.dir)
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("XDG_STATE_HOME", self.dir.join("state"))
            .env(
                "PATH",
                format!(
                    "{}/bin:{}",
                    self.dir.display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .arg("--runtime-dir")
            .arg(self.dir.join("run"))
            .stdin(Stdio::null());
        c
    }
    fn start(&mut self, budget: &str) {
        self.daemon = Some(
            self.cmd()
                .env("POIMEN_MEMORY_BUDGET_MIB", budget)
                .arg("daemon")
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        until(|| self.run(&["mesh", "grants"]).status.success());
    }
    fn crash(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().into()
    }
    fn submit(&self, id: &str) -> Value {
        serde_json::from_str(&self.ok(&[
            "mesh",
            "capacity",
            "submit",
            "w1",
            "--request-id",
            id,
            "--policy",
            "workers",
            "--provider",
            "claude",
            "--role",
            "tester",
            "--name",
            &format!("work-{id}"),
            "--task",
            "test",
            "--memory-mib",
            "256",
            "--json",
        ]))
        .unwrap()
    }
    fn show(&self, id: &str) -> Value {
        serde_json::from_str(&self.ok(&["mesh", "capacity", "show", "w1", id, "--json"])).unwrap()
    }
    fn wait(&self, id: &str, state: &str) {
        let mut last = Value::Null;
        let start = Instant::now();
        while last["state"] != state {
            assert!(
                start.elapsed() < Duration::from_secs(45),
                "expected {state}, got {last}"
            );
            thread::sleep(Duration::from_millis(200));
            last = self.show(id);
        }
    }
    fn starts(&self) -> usize {
        fs::read_to_string(self.dir.join("starts"))
            .unwrap_or_default()
            .lines()
            .count()
    }
    fn count(&self, table: &str, condition: &str) -> u32 {
        let mut dirs = fs::read_dir(self.dir.join("state/poimen/instances")).unwrap();
        let path = dirs.next().unwrap().unwrap().path().join("state.db");
        let db =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        db.query_row(
            &format!("SELECT count(*) FROM {table} WHERE {condition}"),
            [],
            |r| r.get(0),
        )
        .unwrap()
    }
    fn release(&self) {
        fs::write(self.dir.join("done"), "").unwrap();
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        self.release();
        self.crash();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn quota_wait_cancel_restart_and_one_real_holder() {
    let mut a = Host::new();
    a.configure(false, &["local"]);
    a.start("64");
    a.ok(&["workspace", "new"]);
    let id = Uuid::now_v7().to_string();
    thread::scope(|s| {
        let one = s.spawn(|| a.submit(&id));
        let two = s.spawn(|| a.submit(&id));
        assert_eq!(
            one.join().unwrap()["request_id"],
            two.join().unwrap()["request_id"]
        );
    });
    until(|| a.show(&id)["decision"]["candidates"][0]["exclusion"] == "insufficient_margin");
    assert_eq!(a.count("capacity_tasks", "1"), 1);
    assert_eq!(a.starts(), 0);
    assert!(
        !a.run(&["mesh", "capacity", "show", "w2", &id])
            .status
            .success()
    );
    let cancel = Uuid::now_v7().to_string();
    a.submit(&cancel);
    a.ok(&["mesh", "capacity", "cancel", "w1", &cancel]);
    a.crash();
    a.start("1024");
    a.wait(&id, "running");
    until(|| a.starts() == 1);
    assert_eq!(a.count("remote_reservations", "phase='consumed'"), 1);
    let launch = a.show(&id)["launch"].clone();
    a.crash();
    a.start("1024");
    assert_eq!(a.submit(&id)["launch"], launch);
    assert_eq!(a.show(&cancel)["state"], "cancelled");
    a.release();
    a.wait(&id, "finished");
    assert_eq!(a.count("remote_reservations", "phase!='released'"), 0);
    assert_eq!(a.starts(), 1);
    let final_task = a.show(&id);
    for state in ["waiting", "reserved", "running", "finished"] {
        assert!(
            final_task["transitions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s == state)
        );
    }
    let task = serde_json::from_value(final_task).unwrap();
    assert!(
        poimen_tui::capacity::lines(&task, false)
            .iter()
            .all(|s| s.len() <= 80)
    );
}

#[test]
fn two_origins_race_for_one_worker_and_resume_after_release() {
    assert!(binary().with_file_name("poimen-net").is_file());
    let mut b = Host::new();
    b.configure(true, &[]);
    let b_id = b.ok(&["mesh", "id"]);
    b.start("430");
    b.ok(&["mesh", "create", "capacity-test"]);
    let mut a = Host::new();
    let mut c = Host::new();
    for origin in [&mut a, &mut c] {
        origin.configure(true, &[&b_id]);
        origin.start("64");
        let id = origin.ok(&["mesh", "id"]);
        let invite = b.ok(&["mesh", "invite", &id]);
        origin.ok(&["mesh", "join", &invite]);
        b.ok(&["mesh", "quota", &id, "512", "1"]);
        until(|| {
            origin.ok(&["mesh", "fleet", "--json"]).lines().any(|line| {
                serde_json::from_str::<Value>(line)
                    .is_ok_and(|v| v["id"] == b_id && v["state"] == "online")
            })
        });
    }
    let x = Uuid::now_v7().to_string();
    let y = Uuid::now_v7().to_string();
    thread::scope(|s| {
        s.spawn(|| a.submit(&x));
        s.spawn(|| c.submit(&y));
    });
    until(|| b.starts() > 0);
    until(|| a.show(&x)["state"] == "running" || c.show(&y)["state"] == "running");
    thread::sleep(Duration::from_secs(2));
    assert_eq!(b.starts(), 1);
    assert_eq!(b.count("remote_reservations", "phase!='released'"), 1);
    let (winner, id) = if a.show(&x)["state"] == "running" {
        (&mut a, &x)
    } else {
        (&mut c, &y)
    };
    winner.crash();
    winner.start("64");
    assert_eq!(winner.show(id)["decision"]["selected"], b_id);
    b.release();
    a.wait(&x, "finished");
    c.wait(&y, "finished");
    assert_eq!(b.starts(), 2);
    assert_eq!(b.count("remote_reservations", "phase!='released'"), 0);
    assert_eq!(b.count("remote_attempts", "phase='finished'"), 2);
}

#[path = "capacity/scoped.rs"]
mod scoped;
#[path = "capacity/three_hosts.rs"]
mod three_hosts;
