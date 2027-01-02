//! #493: three daemon identities on loopback plus one outsider. A places, B is too small, C runs.
//! `cargo build --locked -p poimen-netd --bin poimen-net`
//! `cargo test --locked -p poimen-cli --test capacity -- three_hosts:: --nocapture`
//! Simulated evidence only: the 2 GiB demand is accounted against `POIMEN_MEMORY_BUDGET_MIB`.
use super::*;
use serde_json::json;

const DEMAND_MIB: &str = "2048";

/// Origin policy with the 80% pressure threshold from the manual's three-machine example.
fn origin_config(host: &Host, hosts: &[&str]) {
    let file = host.dir.join("config/poimen/config.toml");
    fs::write(
        &file,
        format!(
            r#"schema_version = 1
[mesh]
enabled = true
bind = "127.0.0.1"
[roles.tester]
vendor = "claude"
[autonomy.workers]
enabled = true
allowed_hosts = {hosts:?}
allowed_providers = ["claude"]
max_transfer_bytes = 1024
max_concurrent = 2
[autonomy.workers.pressure]
high_percent = 80
recovery_percent = 70
"#
        ),
    )
    .unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
}

fn task<'a>(verb: &'a str, provider: &'a str, name: &'a str) -> Vec<&'a str> {
    vec![
        "mesh",
        "capacity",
        verb,
        "w1",
        "--policy",
        "workers",
        "--provider",
        provider,
        "--role",
        "tester",
        "--name",
        name,
        "--task",
        "test",
        "--memory-mib",
        DEMAND_MIB,
        "--json",
    ]
}

fn submit(host: &Host, id: &str) -> Value {
    let mut args = task("submit", "claude", id);
    args.extend(["--request-id", id]);
    serde_json::from_str(&host.ok(&args)).unwrap()
}

fn candidate<'a>(task: &'a Value, machine: &str) -> &'a Value {
    task["decision"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["machine"] == machine)
        .unwrap_or_else(|| panic!("no candidate {machine} in {task}"))
}

fn online(origin: &Host, peer: &str) -> Option<Value> {
    origin
        .ok(&["mesh", "fleet", "--json"])
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["id"] == peer && v["state"] == "online")
}

fn db(host: &Host) -> rusqlite::Connection {
    let mut dirs = fs::read_dir(host.dir.join("state/poimen/instances")).unwrap();
    let path = dirs.next().unwrap().unwrap().path().join("state.db");
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

fn signal(host: &Host, sig: &str) {
    let pid = host.daemon.as_ref().unwrap().id().to_string();
    assert!(
        Command::new("kill")
            .args([sig, &pid])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn three_machines_deny_outsiders_place_once_and_survive_a_cut_acknowledgement() {
    let mut a = Host::new();
    let mut b = Host::new();
    let mut c = Host::new();
    let mut x = Host::new();
    for worker in [&b, &c] {
        worker.configure(true, &[]);
    }
    let (b_id, c_id) = (b.ok(&["mesh", "id"]), c.ok(&["mesh", "id"]));
    origin_config(&a, &["local", &b_id, &c_id]);
    // X knows every public id and allows them, but nobody approved it.
    origin_config(&x, &[&b_id, &c_id]);
    b.start("1024");
    c.start("4096");
    a.start("64");
    x.start("64");
    let a_id = a.ok(&["mesh", "id"]);
    a.ok(&["mesh", "create", "three-hosts"]);
    for (worker, mib) in [(&b, "1024"), (&c, "3072")] {
        let invite = a.ok(&["mesh", "invite", &worker.ok(&["mesh", "id"])]);
        worker.ok(&["mesh", "join", &invite, "--wait", "20"]);
        worker.ok(&["mesh", "quota", &a_id, mib, "1"]);
    }
    let mut route = Value::Null;
    until(|| {
        route = json!([online(&a, &b_id), online(&a, &c_id)]);
        route.as_array().unwrap().iter().all(|r| r.is_object())
    });

    // Unapproved machine: protected reads and launch never reach B or C.
    let mut unauthorized_bytes = 0;
    for peer in [&b_id, &c_id] {
        let read = x.run(&["mesh", "sessions", peer]);
        assert!(!read.status.success(), "outsider read {peer}");
        unauthorized_bytes += read.stdout.len();
    }
    let outsider: Value = serde_json::from_str(&x.ok(&task("preview", "claude", "x"))).unwrap();
    assert!(outsider["decision"]["selected"].is_null(), "{outsider}");
    for peer in [&b_id, &c_id] {
        assert!(
            outsider["decision"]["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["machine"] != *peer),
            "{outsider}"
        );
    }
    // Members with execution quota but no read grant see nothing of each other.
    assert!(
        a.ok(&["mesh", "sessions", &b_id])
            .contains("lets you open no terminal")
    );
    assert!(
        c.ok(&["mesh", "sessions", &a_id])
            .contains("lets you open no terminal")
    );
    // A provider outside the approved policy is not placed anywhere.
    let codex: Value = serde_json::from_str(&a.ok(&task("preview", "codex", "codex"))).unwrap();
    assert!(codex["decision"]["selected"].is_null(), "{codex}");
    assert_eq!(
        candidate(&codex, &c_id)["exclusion"],
        "provider_not_allowed"
    );

    // 2 GiB: A is under its budget or pressure, B offers 1 GiB, C is eligible.
    let first = Uuid::now_v7().to_string();
    let submitted = Instant::now();
    submit(&a, &first);
    a.wait(&first, "running");
    let placed = a.show(&first);
    assert_eq!(placed["decision"]["selected"], c_id);
    assert!(
        matches!(
            candidate(&placed, "local")["exclusion"].as_str(),
            Some("insufficient_margin" | "local_pressure")
        ),
        "{placed}"
    );
    assert_eq!(
        candidate(&placed, &b_id)["exclusion"],
        "insufficient_margin"
    );
    until(|| c.starts() == 1);
    let first_wait_ms = submitted.elapsed().as_millis();

    // Every destination is full: the second task waits, also across an origin restart.
    let second = Uuid::now_v7().to_string();
    submit(&a, &second);
    let mut row = Value::Null;
    let start = Instant::now();
    while !(row["state"] == "waiting"
        && row["decision"]["candidates"].as_array().is_some_and(|all| {
            all.iter()
                .any(|c| c["machine"] == c_id && c["exclusion"] == "slots_full")
        }))
    {
        assert!(start.elapsed() < Duration::from_secs(45), "{row}");
        thread::sleep(Duration::from_millis(200));
        row = a.show(&second);
    }
    a.crash();
    a.start("64");
    assert_eq!(a.show(&second)["state"], "waiting");
    assert_eq!(a.count("capacity_tasks", "1"), 2);

    // Free C's slot, then freeze A after its durable commit and before the acknowledgement.
    let first_attempt = placed["launch"]["attempt_uid"].as_str().unwrap().to_owned();
    let origin_db = db(&a);
    let released = Instant::now();
    c.release();
    let committed = |db: &rusqlite::Connection| -> u32 {
        db.query_row(
            "SELECT count(*) FROM assignment_claims WHERE phase='committed' AND attempt_uid!=?1",
            [&first_attempt],
            |r| r.get(0),
        )
        .unwrap_or(0)
    };
    while committed(&origin_db) == 0 {
        assert!(released.elapsed() < Duration::from_secs(45), "no commit");
        thread::sleep(Duration::from_millis(1));
    }
    signal(&a, "-STOP");
    let cut_state = a_state(&origin_db, &second);
    assert_eq!(
        cut_state, "reconciling",
        "the cut missed the window before the ack"
    );
    until(|| c.starts() == 2);
    let release_to_start_ms = released.elapsed().as_millis();
    signal(&a, "-CONT");
    a.crash();
    drop(origin_db);
    a.start("64");
    let resumed = submit(&a, &second);
    a.wait(&second, "finished");
    a.wait(&first, "finished");
    let done = a.show(&second);
    assert_eq!(done["decision"]["selected"], c_id);
    assert_eq!(
        done["launch"], resumed["launch"],
        "launch changed after the cut"
    );
    assert_eq!(c.starts(), 2, "duplicate start");
    assert_eq!(b.starts(), 0);
    assert_eq!(x.starts(), 0);
    assert_eq!(c.count("remote_attempts", "phase='finished'"), 2);
    assert_eq!(c.count("remote_reservations", "phase!='released'"), 0);
    assert_eq!(a.count("assignment_claims", "1"), 2);
    assert_eq!(unauthorized_bytes, 0);

    eprintln!(
        "evidence {}",
        json!({
            "issue": 493,
            "mode": "simulated-loopback",
            "revision": std::env::var("POIMEN_TEST_REVISION").ok(),
            "topology": {"origin": "A budget 64 MiB, pressure 80/70",
                "B": "quota 1024 MiB, 1 slot", "C": "quota 3072 MiB, 1 slot",
                "X": "mesh on, not a member"},
            "route": route,
            "controls": {"demand_mib": 2048, "allowed_providers": ["claude"]},
            "commands": ["mesh capacity submit", "mesh capacity show", "mesh sessions", "kill -STOP"],
            "first_wait_ms": first_wait_ms,
            "release_to_start_ms": release_to_start_ms,
            "state_at_cut": cut_state,
            "starts": {"B": b.starts(), "C": c.starts(), "X": x.starts()},
            "duplicate_starts": c.starts() - 2,
            "unauthorized_bytes": unauthorized_bytes,
            "cold_warm_bytes": "n/a: plain tasks carry no context; see scoped::",
        })
    );
}

fn a_state(db: &rusqlite::Connection, id: &str) -> String {
    let mut stmt = db.prepare("SELECT body FROM capacity_tasks").unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.filter_map(Result::ok)
        .filter_map(|body| serde_json::from_str::<Value>(&body).ok())
        .find(|v| v["task"]["request_id"] == id)
        .map(|v| v["task"]["state"].as_str().unwrap_or_default().to_owned())
        .unwrap_or_default()
}
