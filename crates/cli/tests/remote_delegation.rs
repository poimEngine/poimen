//! End-to-end test for authenticated remote delegation over `poimen-net` (`poimen/delegation/v1`):
//! - Zero quota by default refuses remote delegation without launching anything on B (`zero_quota`).
//! - After B's operator grants `poimen mesh quota <A> 512 1`, an authenticated agent pane on A
//!   delegates via `poimen agent coord delegate --machine <B_prefix>`, polls `remote-status`,
//!   verifies SHA-256 `Result` evidence + idempotent `ack_result`, enforces `quota_memory` and
//!   `quota_sessions`, and cancels a long-running remote session via `remote-cancel`.
//! - An agent in another workspace on A cannot query or cancel A's remote assignment.
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

struct Sandbox(PathBuf);
impl Sandbox {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "poimen-remote-delegation-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        Self(dir)
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        use poimen_protocol::{
            holder::{HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody},
            read_frame, write_frame,
        };
        if let Ok(entries) = fs::read_dir(self.0.join("run/sessions")) {
            for entry in entries.flatten() {
                let Ok(session) = entry.file_name().to_string_lossy().parse() else {
                    continue;
                };
                let Ok(mut stream) =
                    std::os::unix::net::UnixStream::connect(entry.path().join("holder.sock"))
                else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(350)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(350)));
                let hello = HolderRequest {
                    id: 1,
                    body: HolderRequestBody::Hello {
                        versions: vec![1],
                        session,
                    },
                };
                if poimen_local::write_request(&mut stream, &hello).is_ok()
                    && matches!(
                        read_frame::<_, HolderResponse>(&mut stream),
                        Ok(HolderResponse {
                            id: 1,
                            body: HolderResponseBody::HelloOk { version: 1, .. }
                        })
                    )
                {
                    let _ = write_frame(
                        &mut stream,
                        &HolderRequest {
                            id: 2,
                            body: HolderRequestBody::Terminate,
                        },
                    );
                    let _ = read_frame::<_, HolderResponse>(&mut stream);
                }
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cmd(root: &Path) -> Command {
    assert!(
        Path::new(BIN).with_file_name("poimen-net").is_file(),
        "poimen-net must be built alongside poimen"
    );
    let mut c = Command::new(BIN);
    c.env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("HOME", root)
        .env_remove("POIMEN_RUNTIME_DIR");
    c
}

fn run(root: &Path, args: &[&str]) -> std::process::Output {
    let runtime = root.join("run");
    cmd(root)
        .args(["--runtime-dir", &runtime.display().to_string()])
        .args(args)
        .output()
        .unwrap()
}

fn write_config(root: &Path, extra: &str) {
    let dir = root.join("config").join("poimen");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let file = dir.join("config.toml");
    let body = format!("schema_version = 1\n[mesh]\nenabled = true\n{extra}");
    fs::write(&file, body).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

fn start_daemon(root: &Path, extra_bin: Option<&Path>) -> Daemon {
    let runtime = root.join("run");
    let mut c = cmd(root);
    if let Some(bin_dir) = extra_bin {
        let existing = std::env::var("PATH").unwrap_or_default();
        c.env("PATH", format!("{}:{existing}", bin_dir.display()));
    }
    let child = c
        .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let guard = Daemon(child);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !run(root, &["mesh", "members"]).status.success()
        && !run(root, &["mesh", "grants"]).status.success()
    {
        assert!(Instant::now() < deadline, "daemon did not start");
        thread::sleep(Duration::from_millis(50));
    }
    guard
}

fn wait_for_file(path: &Path, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.is_file() {
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        thread::sleep(Duration::from_millis(100));
    }
}

fn read_json(path: &Path) -> serde_json::Value {
    let raw = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {} ({raw:?}): {e}", path.display()))
}

#[test]
fn remote_delegation_enforces_quotas_verifies_result_and_cancels_cleanly() {
    let a = Sandbox::new("a");
    let b = Sandbox::new("b");

    // Destination B exposes a deterministic `claude` shim on PATH for the `tester` role so
    // `Adapter::Claude` injects `POIMEN.md` and `TASK.json` cleanly without hitting the network.
    let b_bin = b.0.join("bin");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&b_bin)
        .unwrap();
    let worker_script = b_bin.join("claude");
    fs::write(
        &worker_script,
        "#!/bin/sh\n\
         if grep -q 'SLEEP-job' \"$POIMEN_SKILLS_DIR/TASK.json\" 2>/dev/null; then\n\
           echo 'LONG_RUNNING_STARTED'\n\
           sleep 30\n\
           exit 0\n\
         fi\n\
         echo 'REMOTE_WORK_DONE:compute-42'\n\
         exit 0\n",
    )
    .unwrap();
    fs::set_permissions(&worker_script, fs::Permissions::from_mode(0o700)).unwrap();

    write_config(&a.0, "");
    write_config(&b.0, "\n[roles.tester]\nvendor = \"claude\"\n");

    let _da = start_daemon(&a.0, None);
    let _db = start_daemon(&b.0, Some(&b_bin));

    let id_a = String::from_utf8(run(&a.0, &["mesh", "id"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    let id_b = String::from_utf8(run(&b.0, &["mesh", "id"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    let b_prefix = &id_b[..12];

    assert!(run(&a.0, &["mesh", "create", "del-net"]).status.success());
    let inv = run(&a.0, &["mesh", "invite", &id_b]);
    assert!(inv.status.success());
    let invite_token = String::from_utf8(inv.stdout).unwrap().trim().to_string();
    let joined = run(&b.0, &["mesh", "join", &invite_token]);
    assert!(
        joined.status.success(),
        "join failed: {}",
        String::from_utf8_lossy(&joined.stderr)
    );

    // Wait until A sees B online in `mesh fleet --json`.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = run(&a.0, &["mesh", "fleet", "--json"]);
        let text = String::from_utf8_lossy(&out.stdout);
        if out.status.success()
            && text.lines().any(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .is_some_and(|r| r["id"] == id_b && r["state"] == "online")
            })
        {
            break;
        }
        assert!(Instant::now() < deadline, "peer B did not come online");
        thread::sleep(Duration::from_millis(200));
    }

    let runtime_a = a.0.join("run");
    let step1_done = a.0.join("step1.done");
    let gate_quota = a.0.join("quota.granted");
    let step2_done = a.0.join("step2.done");

    let zero_quota_out = a.0.join("zero_quota.json");
    let ok_launch_out = a.0.join("ok_launch.json");
    let status1_out = a.0.join("status1.json");
    let status2_out = a.0.join("status2.json");
    let over_mem_out = a.0.join("over_mem.json");
    let long_launch_out = a.0.join("long_launch.json");
    let over_sess_out = a.0.join("over_sess.json");
    let cancel1_out = a.0.join("cancel1.json");
    let cancel2_out = a.0.join("cancel2.json");

    // Authenticated brain agent pane on A executes the full remote delegation lifecycle.
    let agent_script = a.0.join("agent_driver.sh");
    let driver = format!(
        "#!/bin/sh\n\
         POIMEN=\"{BIN}\"\n\
         RT=\"{rt}\"\n\
         # Phase 1: zero quota on B -> must fail with zero_quota\n\
         \"$POIMEN\" --runtime-dir \"$RT\" agent coord delegate --machine \"{b_prefix}\" --role tester --name worker-denied --task \"check zero quota\" > \"{zero_quota}\" 2>&1\n\
         touch \"{step1_done}\"\n\
         # Wait until host grants quota on B\n\
         while [ ! -f \"{gate_quota}\" ]; do sleep 0.1; done\n\
         # Phase 2: happy-path launch + poll remote-status until finished + idempotent second poll\n\
         \"$POIMEN\" --runtime-dir \"$RT\" agent coord delegate --machine \"{b_prefix}\" --role tester --name worker-ok --task \"compute-42\" --memory-mib 256 > \"{ok_launch}\" 2>&1\n\
         UID_OK=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))[\"data\"][\"assignment_uid\"])' \"{ok_launch}\")\n\
         for i in $(seq 1 80); do\n\
           \"$POIMEN\" --runtime-dir \"$RT\" agent coord remote-status --assignment-uid \"$UID_OK\" > \"{status1}\" 2>&1\n\
           ST=$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get(\"data\",{{}}).get(\"state\",\"\"))' \"{status1}\" 2>/dev/null)\n\
           if [ \"$ST\" = \"finished\" ]; then break; fi\n\
           sleep 0.15\n\
         done\n\
         \"$POIMEN\" --runtime-dir \"$RT\" agent coord remote-status --assignment-uid \"$UID_OK\" > \"{status2}\" 2>&1\n\
         # Phase 3: memory quota exceeded (1024 > 512)\n\
         \"$POIMEN\" --runtime-dir \"$RT\" agent coord delegate --machine \"{b_prefix}\" --role tester --name worker-big --task \"too big\" --memory-mib 1024 > \"{over_mem}\" 2>&1\n\
         # Phase 4: long-running task occupies max_sessions=1, concurrent launch fails quota_sessions, then remote-cancel stops it\n\
         \"$POIMEN\" --runtime-dir \"$RT\" agent coord delegate --machine \"{b_prefix}\" --role tester --name worker-long --task \"SLEEP-job\" --memory-mib 256 > \"{long_launch}\" 2>&1\n\
         UID_LONG=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))[\"data\"][\"assignment_uid\"])' \"{long_launch}\")\n\
         \"$POIMEN\" --runtime-dir \"$RT\" agent coord delegate --machine \"{b_prefix}\" --role tester --name worker-extra --task \"overflow\" --memory-mib 128 > \"{over_sess}\" 2>&1\n\
         \"$POIMEN\" --runtime-dir \"$RT\" agent coord remote-cancel --assignment-uid \"$UID_LONG\" --reason \"operator_stop\" > \"{cancel1}\" 2>&1\n\
         \"$POIMEN\" --runtime-dir \"$RT\" agent coord remote-cancel --assignment-uid \"$UID_LONG\" --reason \"repeat\" > \"{cancel2}\" 2>&1\n\
         touch \"{step2_done}\"\n\
         sleep 2\n",
        rt = runtime_a.display(),
        zero_quota = zero_quota_out.display(),
        step1_done = step1_done.display(),
        gate_quota = gate_quota.display(),
        ok_launch = ok_launch_out.display(),
        status1 = status1_out.display(),
        status2 = status2_out.display(),
        over_mem = over_mem_out.display(),
        long_launch = long_launch_out.display(),
        over_sess = over_sess_out.display(),
        cancel1 = cancel1_out.display(),
        cancel2 = cancel2_out.display(),
        step2_done = step2_done.display(),
    );
    fs::write(&agent_script, driver).unwrap();
    fs::set_permissions(&agent_script, fs::Permissions::from_mode(0o700)).unwrap();

    let spawn_a = cmd(&a.0)
        .current_dir(&a.0)
        .args([
            "--runtime-dir",
            &runtime_a.display().to_string(),
            "spawn",
            "brain",
            "--vendor",
            "simulator",
            "--command",
            &agent_script.display().to_string(),
            "--name",
            "orchestrator",
            "--no-worktree",
        ])
        .output()
        .unwrap();
    assert!(
        spawn_a.status.success(),
        "spawn on A failed: {}",
        String::from_utf8_lossy(&spawn_a.stderr)
    );

    // Wait for Phase 1 (zero quota) and verify B launched ZERO sessions.
    wait_for_file(&step1_done, "phase 1 zero-quota probe");
    let zq_raw = fs::read_to_string(&zero_quota_out).unwrap();
    assert!(
        zq_raw.contains("zero_quota"),
        "expected zero_quota error when B offers no quota, got: {zq_raw}"
    );
    let b_list_before = run(&b.0, &["list"]);
    assert!(b_list_before.status.success());
    let b_sessions_before = String::from_utf8_lossy(&b_list_before.stdout);
    assert!(
        b_sessions_before.contains("no sessions"),
        "B must have 0 sessions after zero_quota refusal: {b_sessions_before}"
    );

    // Operator on B now grants quota: 512 MiB, 1 active session.
    let grant = run(&b.0, &["mesh", "quota", &id_a, "512", "1"]);
    assert!(
        grant.status.success(),
        "mesh quota on B failed: {}",
        String::from_utf8_lossy(&grant.stderr)
    );
    fs::write(&gate_quota, "ok\n").unwrap();

    // Wait for Phases 2-4 to complete.
    wait_for_file(&step2_done, "phases 2-4 remote delegation lifecycle");

    // Verify Phase 2: launch + verified SHA-256 Result + idempotent ack_result.
    let ok_launch = read_json(&ok_launch_out);
    assert_eq!(ok_launch["ok"], true, "{ok_launch}");
    assert_eq!(ok_launch["data"]["remote"], true, "{ok_launch}");
    assert_eq!(ok_launch["data"]["machine"], id_b, "{ok_launch}");
    assert_eq!(ok_launch["data"]["phase"], "committed", "{ok_launch}");
    let uid_ok = ok_launch["data"]["assignment_uid"]
        .as_str()
        .unwrap()
        .to_string();

    let st1 = read_json(&status1_out);
    assert_eq!(st1["ok"], true, "{st1}");
    assert_eq!(st1["data"]["state"], "finished", "{st1}");
    assert_eq!(st1["data"]["ack_confirmed"], true, "{st1}");
    let payload = st1["data"]["payload"].as_str().unwrap();
    assert!(
        payload.contains("REMOTE_WORK_DONE:compute-42"),
        "expected remote worker output in payload, got: {payload:?}"
    );
    let sha = st1["data"]["sha256"].as_str().unwrap();
    assert_eq!(
        sha,
        poimen_daemon::sha256_hex(payload.as_bytes()),
        "SHA-256 digest must match exact payload bytes"
    );
    let result_uid = st1["data"]["result_uid"].as_str().unwrap();

    // Idempotent second poll returns the same result_uid & sha256 with ack_confirmed == true.
    let st2 = read_json(&status2_out);
    assert_eq!(st2["ok"], true, "{st2}");
    assert_eq!(st2["data"]["state"], "finished", "{st2}");
    assert_eq!(st2["data"]["result_uid"], result_uid, "{st2}");
    assert_eq!(st2["data"]["sha256"], sha, "{st2}");
    assert_eq!(st2["data"]["ack_confirmed"], true, "{st2}");

    // Verify Phase 3: memory quota exceeded (`quota_memory`).
    let over_mem_raw = fs::read_to_string(&over_mem_out).unwrap();
    assert!(
        over_mem_raw.contains("quota_memory"),
        "expected quota_memory refusal, got: {over_mem_raw}"
    );

    // Verify Phase 4: long-running launch, quota_sessions refusal, and remote-cancel stopping B.
    let long_launch = read_json(&long_launch_out);
    assert_eq!(long_launch["ok"], true, "{long_launch}");
    let over_sess_raw = fs::read_to_string(&over_sess_out).unwrap();
    assert!(
        over_sess_raw.contains("quota_sessions"),
        "expected quota_sessions refusal while max_sessions=1 is occupied, got: {over_sess_raw}"
    );
    let cancel1 = read_json(&cancel1_out);
    assert_eq!(cancel1["ok"], true, "{cancel1}");
    assert_eq!(cancel1["data"]["phase"], "closed", "{cancel1}");
    assert_eq!(cancel1["data"]["stopped"], true, "{cancel1}");

    let cancel2 = read_json(&cancel2_out);
    assert_eq!(cancel2["ok"], true, "{cancel2}");
    assert_eq!(cancel2["data"]["phase"], "closed", "{cancel2}");
    assert_eq!(cancel2["data"]["stopped"], false, "{cancel2}");

    // Verify B has NO running sessions left after cancel.
    let b_list_after = run(&b.0, &["list"]);
    assert!(b_list_after.status.success());
    let b_sessions_after = String::from_utf8_lossy(&b_list_after.stdout);
    let still_running = b_sessions_after
        .lines()
        .filter(|line| line.contains("running"))
        .count();
    assert_eq!(
        still_running, 0,
        "B must have 0 running sessions after remote-cancel: {b_sessions_after}"
    );

    // Phase 5: Workspace isolation on A — an agent in a second workspace cannot read w1's remote assignment.
    let ws2_new = run(&a.0, &["workspace", "new"]);
    assert!(
        ws2_new.status.success(),
        "workspace new failed: {}",
        String::from_utf8_lossy(&ws2_new.stderr)
    );
    let ws2_val: serde_json::Value = serde_json::from_slice(&ws2_new.stdout).unwrap();
    let ws2_id = ws2_val["workspace"].as_str().unwrap().to_string();

    let ws2_rc = a.0.join("ws2.rc");
    let ws2_script = a.0.join("ws2_probe.sh");
    fs::write(
        &ws2_script,
        format!(
            "#!/bin/sh\n\"{BIN}\" --runtime-dir \"{}\" agent coord remote-status --assignment-uid \"{uid_ok}\" > /dev/null 2>&1\necho $? > \"{}\"\nsleep 1\n",
            runtime_a.display(),
            ws2_rc.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&ws2_script, fs::Permissions::from_mode(0o700)).unwrap();
    let spawn_ws2 = cmd(&a.0)
        .current_dir(&a.0)
        .args([
            "--runtime-dir",
            &runtime_a.display().to_string(),
            "spawn",
            "brain",
            "--vendor",
            "simulator",
            "--command",
            &ws2_script.display().to_string(),
            "--name",
            "outsider-ws2",
            "--workspace",
            &ws2_id,
            "--no-worktree",
        ])
        .output()
        .unwrap();
    assert!(
        spawn_ws2.status.success(),
        "spawn w2 failed: {}",
        String::from_utf8_lossy(&spawn_ws2.stderr)
    );
    wait_for_file(&ws2_rc, "ws2 isolation probe");
    assert_ne!(
        fs::read_to_string(&ws2_rc).unwrap().trim(),
        "0",
        "agent in w2 must NOT be able to query w1's remote assignment"
    );
}

#[test]
fn delegated_context_is_pinned_authorized_incremental_and_projected_once() {
    use serde_json::{Value, json};
    use std::io::Write;
    let a = Sandbox::new("ca");
    let b = Sandbox::new("cb");
    let work = a.0.join("work");
    fs::create_dir(&work).unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(&work)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", &a.0)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid"
                ])
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    };
    git(&["init", "-q"]);
    fs::write(work.join("code"), "clean").unwrap();
    git(&["add", "code"]);
    git(&["commit", "-qm", "base"]);
    fs::write(work.join("code"), "dirty").unwrap();
    fs::write(work.join("later"), "more").unwrap();
    let bind = || {
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("bind = \"127.0.0.1\"\nport = {port}\nadvertise = [\"127.0.0.1:{port}\"]\n")
    };
    let agent = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/fake-agent/acp"
    );
    write_config(
        &a.0,
        &format!(
            "{}[vendors.complete]\ncommand = {agent:?}\nargs = [\"complete\"]\nacp_mode = \"ask\"\nacp_modes = {{ ask = \"ask\" }}\n",
            bind()
        ),
    );
    let bin = b.0.join("bin");
    fs::create_dir(&bin).unwrap();
    let shim = bin.join("claude");
    fs::write(&shim,r#"#!/usr/bin/env python3
import json
import os
import time
from pathlib import Path
home=Path.home()
objective=json.loads((Path(os.environ["POIMEN_SKILLS_DIR"])/"TASK.json").read_text())["objective"]
root=Path(objective.split(" in ",1)[1].split(". Input",1)[0])
assert (root/"objective").read_text()=="check"
assert (root/"messages/3").read_text()=="selected"
assert not (root/"files/later").exists()
temp=home/"next-seen"
temp.write_bytes((root/"files/code").read_bytes())
temp.replace(home/"seen")
for _ in range(150):
    if (home/"release").exists():break
    time.sleep(.1)
if (home/"single-node").exists():
    result={"deliveries":[],"complete":"destination-owned binding"}
else:
    result={"deliveries":[{"topic":"report-1","format":"text","value":"scoped test result"}],"complete":"checks complete"}
Path("poimen-flow-result.json").write_text(json.dumps(result))
print("private-result")
"#).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
    let local_bin = a.0.join("bin");
    fs::create_dir(&local_bin).unwrap();
    let local_shell = local_bin.join("claude");
    fs::write(&local_shell, "#!/bin/sh\nexec /bin/sh -i\n").unwrap();
    fs::set_permissions(&local_shell, fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = a.0.join("config/poimen/config.toml");
    writeln!(
        fs::OpenOptions::new().append(true).open(cfg).unwrap(),
        "\n[flow]\ndemand_driven=true\n[vendors.claude]\ncommand=\"claude\"\nargs=[]\n"
    )
    .unwrap();
    let _da = start_daemon(&a.0, Some(&local_bin));
    write_config(
        &b.0,
        &format!("{}[roles.tester]\nvendor = \"claude\"\n", bind()),
    );
    let _db = start_daemon(&b.0, Some(&bin));
    let id = |root: &Path| {
        String::from_utf8(run(root, &["mesh", "id"]).stdout)
            .unwrap()
            .trim()
            .to_owned()
    };
    let (origin, machine) = (id(&a.0), id(&b.0));
    assert!(run(&a.0, &["mesh", "create", "ctxt"]).status.success());
    let inv = run(&a.0, &["mesh", "invite", &machine]);
    let token = String::from_utf8(inv.stdout).unwrap();
    assert!(run(&b.0, &["mesh", "join", token.trim()]).status.success());
    assert!(
        run(&b.0, &["mesh", "quota", &origin, "1024", "3"])
            .status
            .success()
    );
    assert!(run(&a.0, &["workspace", "new"]).status.success());
    let ok = |out: std::process::Output| -> Value {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let call = |args: &[&str]| {
        let out = run(&a.0, args);
        assert!(
            out.status.success(),
            "{}: {}",
            args.iter().take(3).cloned().collect::<Vec<_>>().join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        ok(out)
    };
    let made = call(&["thread", "create", "w1", "--cwd", work.to_str().unwrap()]);
    let t = made["thread"]["thread"].as_str().unwrap();
    let turn = uuid::Uuid::now_v7().to_string();
    call(&[
        "thread",
        "send",
        t,
        "--vendor",
        "complete",
        "--request-id",
        &turn,
        "--",
        "selected",
    ]);
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let fleet = run(&a.0, &["mesh", "fleet", "--json"]);
        if String::from_utf8_lossy(&fleet.stdout).contains("online")
            && call(&["thread", "show", t])["thread"]["phase"] == "idle"
        {
            break;
        }
        assert!(Instant::now() < until, "mesh or chat not ready");
        thread::sleep(Duration::from_millis(100));
    }
    let preview = |provider: &str| {
        let mut child = cmd(&a.0)
            .arg("--runtime-dir")
            .arg(a.0.join("run"))
            .args(["thread", "context", "preview", t])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let selection = json!({"turn":turn,"objective":"check","machine":machine,"provider":provider,"role":"tester",
            "ttl_ms":120000,"messages":[3],"files":["code","later"],"deferred":["files/later"]});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(selection.to_string().as_bytes())
            .unwrap();
        let plan = ok(child.wait_with_output().unwrap())["context"].clone();
        assert!(
            plan["manifest"]["dirty"]
                .as_array()
                .unwrap()
                .contains(&json!("code"))
        );
        assert!(plan["manifest"]["commit"].is_string());
        plan
    };
    // A role with an available default must not silently substitute for
    // the approved profile. There must be no cache, content bytes or holder.
    let denied = preview("absent-profile");
    let failed = denied["scope"]["attempt"].as_str().unwrap();
    assert!(
        !run(
            &a.0,
            &[
                "thread",
                "context",
                "approve",
                t,
                failed,
                denied["confirm"].as_str().unwrap()
            ]
        )
        .status
        .success()
    );
    assert_eq!(
        call(&["thread", "context", "status", t, failed])["context"]["transferred_bytes"],
        0
    );
    assert!(!b.0.join("run/context").join(failed).exists());
    assert!(!b.0.join("seen").exists());
    let mut attempts = vec![];
    for (expected, file) in [(18, "dirty"), (0, "dirty"), (7, "changed")] {
        fs::write(work.join("code"), file).unwrap();
        let plan = preview("claude");
        let attempt = plan["scope"]["attempt"].as_str().unwrap();
        fs::write(work.join("code"), "newer").unwrap();
        let approved = call(&[
            "thread",
            "context",
            "approve",
            t,
            attempt,
            plan["confirm"].as_str().unwrap(),
        ]);
        assert_eq!(approved["context"]["transferred_bytes"], expected);
        let seen = b.0.join("seen");
        wait_for_file(&seen, "worker read approved files");
        assert_eq!(fs::read_to_string(&seen).unwrap(), file);
        fs::remove_file(&seen).unwrap();
        assert!(
            !run(
                &a.0,
                &["thread", "context", "fetch", t, attempt, "messages/77"]
            )
            .status
            .success()
        );
        let extra = call(&["thread", "context", "fetch", t, attempt, "files/later"]);
        assert_eq!(
            extra["context"]["transferred_bytes"],
            if expected == 18 { 22 } else { expected }
        );
        attempts.push(attempt.to_owned());
    }
    let revoked = &attempts[0];
    call(&["thread", "context", "revoke", t, revoked]);
    assert!(!b.0.join("run/context").join(revoked).exists());
    assert!(
        !run(
            &a.0,
            &["thread", "context", "fetch", t, revoked, "files/later"]
        )
        .status
        .success()
    );
    fs::write(b.0.join("release"), "").unwrap();
    for id in attempts.iter().skip(1).rev() {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            let status = call(&["thread", "context", "status", t, id]);
            if let Some(result) = status["context"]["result"].as_str() {
                assert!(
                    result.contains("review required")
                        && result.contains(id)
                        && result.contains("Content withheld")
                );
                break;
            }
            assert!(Instant::now() < end, "missing receipt");
            thread::sleep(Duration::from_millis(100));
        }
        call(&["thread", "context", "status", t, id]);
    }
    let history = call(&["thread", "read", t]).to_string();
    assert_eq!(history.matches("Remote result").count(), 2);
    assert!(!history.contains("private-result"));
    // The saved tester node follows the same scoped context launch over the live mesh.
    // All account records and the provider shim live in this fixture's destination.
    assert!(run(&b.0, &["workspace", "new"]).status.success());
    let source = b.0.join("review.json");
    fs::write(
        &source,
        include_str!("../../../tests/fixtures/flows/review.json"),
    )
    .unwrap();
    let saved = ok(run(
        &b.0,
        &[
            "library",
            "w1",
            "--user",
            "save",
            "review",
            source.to_str().unwrap(),
        ],
    ));
    let revision = saved["revision"].as_str().unwrap();
    let grant = |rights: &str| {
        ok(run(
            &b.0,
            &["mesh", "library", "grant", &origin, "user", rights],
        ))
    };
    let launch = |plan: &Value| {
        run(
            &a.0,
            &[
                "thread",
                "context",
                "approve-library",
                t,
                plan["scope"]["attempt"].as_str().unwrap(),
                plan["confirm"].as_str().unwrap(),
                "user",
                revision,
                "checks",
            ],
        )
    };
    grant("read");
    assert!(!launch(&preview("claude")).status.success());
    grant("execute,remote-account");
    assert!(!launch(&preview("claude")).status.success());
    ok(run(&b.0, &["account", "add", "claude", "fixture"]));
    ok(run(
        &b.0,
        &["account", "authorize", "fixture", "--peer", &origin],
    ));
    grant("execute");
    assert!(!launch(&preview("claude")).status.success());
    grant("execute,remote-account");
    fs::remove_file(b.0.join("release")).unwrap();
    call(&["thread", "mode", t, "ask"]);
    let plan = preview("claude");
    let attempt = plan["scope"]["attempt"].as_str().unwrap();
    ok(launch(&plan));
    wait_for_file(&b.0.join("seen"), "pinned library node");
    // Disconnect a peer stream after admission, then re-deliver the exact
    // dispatch over a new authenticated connection without another start permit.
    use poimen_protocol::{
        RequestBody, ResponseBody,
        delegation::{DelegationReply, DelegationRequest},
        netd::{ClientHello, DoorKind},
        read_frame, write_frame,
    };
    let scope: poimen_protocol::v2::context::Scope =
        serde_json::from_value(plan["scope"].clone()).unwrap();
    let request = DelegationRequest::LibraryContextLaunch {
        node: poimen_protocol::library_mesh::NodeRef {
            scope: poimen_protocol::library_mesh::Scope::User,
            revision: revision.into(),
            node: "checks".into(),
        },
        request_id: scope.attempt,
        fence: 1,
        name: format!("context-{attempt}"),
        scope: Box::new(scope),
        permission_ceiling: "ask".into(),
    };
    let redeliver = || {
        let mut client =
            poimen_sdk::PoimenClient::connect(&poimen_daemon::socket_path(&a.0.join("run")))
                .unwrap();
        let ResponseBody::TerminalTicket { path, ticket } = client
            .call(RequestBody::TerminalTicket {
                peer: machine.clone(),
            })
            .unwrap()
        else {
            panic!("missing peer ticket")
        };
        let mut stream = std::os::unix::net::UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write_frame(
            &mut stream,
            &ClientHello {
                ticket,
                kind: DoorKind::Delegation,
            },
        )
        .unwrap();
        write_frame(&mut stream, &request).unwrap();
        stream
    };
    drop(redeliver());
    let receipt = read_frame::<_, DelegationReply>(&mut redeliver()).unwrap();
    assert!(
        matches!(receipt, DelegationReply::Launched { .. }),
        "{receipt:?}"
    );
    assert_eq!(
        receipt,
        read_frame::<_, DelegationReply>(&mut redeliver()).unwrap()
    );
    ok(launch(&plan));
    call(&["thread", "context", "revoke", t, attempt]);
    assert!(!launch(&plan).status.success());
    assert!(
        matches!(read_frame::<_,DelegationReply>(&mut redeliver()).unwrap(),DelegationReply::Refused{code,..} if code=="cancelled")
    );
    let final_status = call(&["thread", "context", "status", t, attempt]);
    assert_eq!(final_status["context"]["state"], "revoked");
    assert!(final_status["context"]["result"].is_null());
    let source = a.0.join("dispatch.toml");
    fs::write(
        &source,
        r#"version=3
coordinator="lead"
[[nodes]]
id="lead"
role="brain"
vendor="claude"
[[nodes]]
id="checks"
role="tester"
vendor="claude"
inputs=[{name="task",format="text"}]
[[relations]]
kind="delegates"
from="lead"
output="result"
to="checks"
input="task"
[[relations]]
kind="reports"
from="checks"
to="lead"
output="result"
"#,
    )
    .unwrap();
    call(&["account", "add", "claude", "local", "--default"]);
    let saved = call(&[
        "library",
        "w1",
        "--user",
        "save",
        "dispatch",
        source.to_str().unwrap(),
    ]);
    let revision = saved["revision"].as_str().unwrap();
    grant("read,write,execute,remote-account");
    assert!(
        run(&a.0, &["mesh", "library", "push", &machine, "user"])
            .status
            .success()
    );
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(a.0.join("config/poimen/config.toml"))
        .unwrap();
    writeln!(config, "\n[roles.tester]\nvendor=\"claude\"").unwrap();
    for (name, high, recovery) in [("high", 1, 0), ("low", 100, 99)] {
        writeln!(config,"\n[autonomy.{name}]\nenabled=true\nallowed_hosts=[\"local\",\"{machine}\"]\nallowed_providers=[\"claude\"]\nmax_transfer_bytes=1048576\n[autonomy.{name}.pressure]\nhigh_percent={high}\nrecovery_percent={recovery}").unwrap();
    }
    drop(config);
    for (cancel_case, policy) in [(true, "high"), (false, "high"), (false, "low")] {
        let run_id = uuid::Uuid::now_v7().to_string();
        call(&[
            "library",
            "w1",
            "--user",
            "start",
            saved["id"].as_str().unwrap(),
            revision,
            &run_id,
            work.to_str().unwrap(),
            "approved-input",
            "dispatch checks",
        ]);
        let status = || call(&["pattern", "status", &run_id, "--workspace", "w1"]);
        let end = Instant::now() + Duration::from_secs(20);
        let state = loop {
            let s = status();
            if !s["agents"].as_array().unwrap().is_empty() {
                break s;
            }
            assert!(Instant::now() < end, "lead was not admitted: {s}");
            thread::sleep(Duration::from_millis(100));
        };
        let ticket = state["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["node_id"] == "checks")
            .unwrap()["attempt_uid"]
            .as_str()
            .unwrap();
        let plan = preview("claude");
        let attach = |r: &str| {
            run(
                &a.0,
                &[
                    "thread",
                    "context",
                    "approve-library",
                    t,
                    plan["scope"]["attempt"].as_str().unwrap(),
                    plan["confirm"].as_str().unwrap(),
                    "user",
                    r,
                    "checks",
                    ticket,
                    "--when-busy",
                    policy,
                ],
            )
        };
        assert!(!attach(&uuid::Uuid::now_v7().to_string()).status.success());
        ok(attach(revision));
        let topic = state["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["destination"] == "checks")
            .unwrap()["topic"]
            .as_str()
            .unwrap();
        let pane = state["agents"][0]["pane"].as_str().unwrap();
        let out = a.0.join(format!("published-{run_id}"));
        let publish = format!(
            r#"{} --runtime-dir {} agent coord topic-publish --topic {} --message-uid {} --payload '{{"format":"text","value":"check"}}' >{} 2>&1"#,
            BIN,
            a.0.join("run").display(),
            topic,
            uuid::Uuid::now_v7(),
            out.display()
        );
        assert!(
            run(&b.0, &["mesh", "quota", &origin, "1", "1"])
                .status
                .success()
        );
        assert!(run(&a.0, &["pane", "run", pane, &publish]).status.success());
        wait_for_file(&out, "coordinator publication");
        if policy == "low" {
            let end = Instant::now() + Duration::from_secs(20);
            loop {
                let s = status();
                if s["remote"][ticket]["phase"] == "local"
                    && s["agents"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|a| a["node_id"] == "checks")
                {
                    break;
                }
                assert!(
                    Instant::now() < end,
                    "local candidate did not run: {s}, {:?}",
                    fs::read_to_string(&out)
                );
                thread::sleep(Duration::from_millis(100));
            }
            assert!(
                !b.0.join("run/context")
                    .join(plan["scope"]["attempt"].as_str().unwrap())
                    .exists()
            );
            call(&["pattern", "stop", &run_id, "--workspace", "w1"]);
            continue;
        }
        let end = Instant::now() + Duration::from_secs(16);
        loop {
            let s = status();
            let reason = s["tickets"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["node_id"] == "checks")
                .unwrap()["reason"]
                .as_str();
            if reason.is_some() {
                break;
            }
            assert!(
                Instant::now() < end,
                "missing queue cause: {s}, {:?}",
                fs::read_to_string(&out)
            );
            thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !b.0.join("run/context")
                .join(plan["scope"]["attempt"].as_str().unwrap())
                .exists()
        );
        assert!(
            run(&b.0, &["mesh", "quota", &origin, "1024", "3"])
                .status
                .success()
        );
        let end = Instant::now() + Duration::from_secs(25);
        loop {
            let s = status();
            if s["remote"][ticket]["phase"] == "running" {
                break;
            }
            assert!(Instant::now() < end, "remote node not launched: {s}");
            thread::sleep(Duration::from_millis(100));
        }
        assert!(
            status()["agents"]
                .as_array()
                .unwrap()
                .iter()
                .all(|n| n["node_id"] != "checks")
        );
        if !cancel_case {
            fs::write(b.0.join("release"), "").unwrap();
            let end = Instant::now() + Duration::from_secs(25);
            loop {
                let s = status();
                if s["remote"][ticket]["phase"] == "finished" {
                    assert_eq!(s["state"], "running", "{s}");
                    break;
                }
                assert!(Instant::now() < end, "missing remote output: {s}");
                thread::sleep(Duration::from_millis(100));
            }
            let complete = format!(
                "{} --runtime-dir {} agent coord report-done --summary 'checked remote output'",
                BIN,
                a.0.join("run").display()
            );
            assert!(
                run(&a.0, &["pane", "run", pane, &complete])
                    .status
                    .success()
            );
            let end = Instant::now() + Duration::from_secs(12);
            loop {
                let s = status();
                if s["state"] == "done" {
                    break;
                }
                assert!(
                    Instant::now() < end,
                    "lead could not complete remote result: {s}"
                );
                thread::sleep(Duration::from_millis(100));
            }
            continue;
        }
        call(&["pattern", "stop", &run_id, "--workspace", "w1"]);
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let s = status();
            if s["remote"][ticket]["phase"] == "cancelled" {
                break;
            }
            assert!(
                Instant::now() < end,
                "remote cancellation not acknowledged: {s}"
            );
            thread::sleep(Duration::from_millis(100));
        }
        assert!(!attach(revision).status.success());
    }
    assert!(
        run(&b.0, &["mesh", "quota", &origin, "1024", "3"])
            .status
            .success()
    );
    call(&["account", "unlink", "local", "--yes"]);
    let grants = a.0.join("config/poimen/canvas-bindings.toml");
    fs::write(
        &grants,
        format!("[workspace.w1]\ncwd={work:?}\nceiling=\"ask\"\nremote_nodes=[\"checks\"]\n"),
    )
    .unwrap();
    fs::set_permissions(&grants, fs::Permissions::from_mode(0o600)).unwrap();
    let src = a.0.join("remote-only.toml");
    fs::write(
        &src,
        r#"version=3
coordinator="checks"
[[nodes]]
id="checks"
role="tester"
vendor="claude"
model="fixture"
requires={billing="api_key",skills=["poimen-events"]}
"#,
    )
    .unwrap();
    let saved = call(&[
        "library",
        "w1",
        "--user",
        "save",
        "remote-only",
        src.to_str().unwrap(),
    ]);
    assert!(
        run(&a.0, &["mesh", "library", "push", &machine, "user"])
            .status
            .success()
    );
    let run_id = uuid::Uuid::now_v7().to_string();
    let args = [
        "library",
        "w1",
        "--user",
        "start",
        saved["id"].as_str().unwrap(),
        saved["revision"].as_str().unwrap(),
        &run_id,
        work.to_str().unwrap(),
        "input",
        "execute remotely",
    ];
    let review = call(&args);
    let plan = &review["plan"];
    assert_eq!(
        plan["nodes"]["checks"]["placement"], "awaiting_remote_approval",
        "{review}"
    );
    let mut confirmed = args.to_vec();
    confirmed.extend(["--review", plan["review"].as_str().unwrap()]);
    call(&confirmed);
    let status = || call(&["pattern", "status", &run_id, "--workspace", "w1"]);
    let state = status();
    let ticket = state["tickets"][0]["attempt_uid"].as_str().unwrap();
    assert!(
        state["agents"].as_array().unwrap().is_empty()
            && state["threads"].as_object().unwrap().is_empty()
    );
    let rejected = preview("claude");
    let approve = |requested: &Value, extra: &[&str]| {
        let mut args = vec![
            "thread",
            "context",
            "approve-library",
            t,
            requested["scope"]["attempt"].as_str().unwrap(),
            requested["confirm"].as_str().unwrap(),
            "user",
            saved["revision"].as_str().unwrap(),
            "checks",
        ];
        args.extend_from_slice(extra);
        run(&a.0, &args)
    };
    let denied = approve(&rejected, &[]);
    assert!(
        !denied.status.success()
            && String::from_utf8_lossy(&denied.stderr).contains("billing_mismatch"),
        "{}",
        String::from_utf8_lossy(&denied.stderr)
    );
    assert!(
        !b.0.join("run/context")
            .join(rejected["scope"]["attempt"].as_str().unwrap())
            .exists()
    );
    assert!(
        run(&b.0, &["account", "unlink", "fixture", "--yes"])
            .status
            .success()
    );
    let profile = b.0.join("isolated-claude");
    fs::DirBuilder::new().mode(0o700).create(&profile).unwrap();
    ok(run(
        &b.0,
        &[
            "account",
            "add",
            "claude",
            "api",
            "--access",
            "api_key",
            "--profile",
            profile.to_str().unwrap(),
        ],
    ));
    ok(run(
        &b.0,
        &["account", "authorize", "api", "--peer", &origin],
    ));
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(b.0.join("config/poimen/config.toml"))
            .unwrap(),
        "\n[vendors.claude-api-acp]\ncommand={agent:?}\nargs=[\"flow_claude\"]"
    )
    .unwrap();
    fs::write(b.0.join("single-node"), "").unwrap();
    fs::write(b.0.join("release"), "").unwrap();
    let authorized = preview("claude");
    let conditional = approve(&authorized, &[ticket, "--when-busy", "prefer-local"]);
    assert!(
        !conditional.status.success()
            && String::from_utf8_lossy(&conditional.stderr).contains("invalid_request"),
        "remote-only tickets cannot fall back to local execution: {}",
        String::from_utf8_lossy(&conditional.stderr)
    );
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        let outcome = approve(&authorized, &[ticket]);
        if outcome.status.success() {
            break;
        }
        assert!(
            Instant::now() < end,
            "grant failed: {}",
            String::from_utf8_lossy(&outcome.stderr)
        );
        thread::sleep(Duration::from_millis(100));
    }
    let end = Instant::now() + Duration::from_secs(35);
    loop {
        let s = status();
        if s["state"] == "done" {
            assert!(s["agents"].as_array().unwrap().is_empty());
            break;
        }
        assert!(
            s["state"] != "stalled" && Instant::now() < end,
            "missing bound remote completion: {s}"
        );
        thread::sleep(Duration::from_millis(150));
    }
    call(&["thread", "close", t]);
}

#[test]
fn mesh_library_keyboard_review_merges_the_previewed_bytes_and_restores_history() {
    use poimen_sdk::{PoimenClient, library_mesh::*};
    use uuid::Uuid;
    let a = Sandbox::new("review");
    let _daemon = start_daemon(&a.0, None);
    let src = include_str!("../../../tests/fixtures/flows/review.json");
    let scope = Scope::User;
    let mut client = PoimenClient::connect(&poimen_daemon::socket_path(&a.0.join("run"))).unwrap();
    let first = Uuid::now_v7().to_string();
    let mut revision = Revision {
        pattern: Uuid::now_v7(),
        name: "review".into(),
        parents: vec![],
        blob: source_digest(src.as_bytes()),
        format: Format::Json,
        deleted: false,
        tags: vec![],
        size: src.len() as u32,
    };
    client
        .save_mesh_revision(&scope, &first, revision.clone(), src.as_bytes())
        .unwrap();
    let left = Uuid::now_v7().to_string();
    revision.parents = vec![first];
    revision.name = "renamed".into();
    client
        .save_mesh_revision(&scope, &left, revision.clone(), src.as_bytes())
        .unwrap();
    let right = Uuid::now_v7().to_string();
    revision.name = "review".into();
    revision.deleted = true;
    client
        .library_mesh(poimen_sdk::library_mesh::Command::Local {
            request: PeerRequest::Transfer {
                scope: scope.clone(),
                action: Transfer::Offer {
                    id: right.clone(),
                    revision,
                },
            },
        })
        .unwrap();
    let merged = src.replace("\"x\":0", "\"x\":9");
    let file = a.0.join("merged.json");
    fs::write(&file, &merged).unwrap();

    // A real controlling PTY drives Crossterm and inspects the rendered choices.
    let script = r#"
import os, pty, sys, fcntl, termios, struct, select, time
pid, fd=pty.fork()
if pid==0:
    fcntl.ioctl(0,termios.TIOCSWINSZ,struct.pack('HHHH',25,120,0,0))
    os.execv(sys.argv[1],sys.argv[1:])
def see(needle):
    data=b''
    deadline=time.monotonic()+10
    while needle not in data:
        if time.monotonic()>=deadline: raise RuntimeError((needle,data[-1000:]))
        if select.select([fd],[],[],0.1)[0]: data+=os.read(fd,65536)
try:
    see(b'merge')
    os.write(fd,b'm')
    see(b'confirms')
    os.write(fd,b'\r')
    deadline=time.monotonic()+10
    while True:
        done,status=os.waitpid(pid,os.WNOHANG)
        if done: break
        if time.monotonic()>=deadline: raise TimeoutError("merge confirmation")
        time.sleep(.02)
    pid=0
    assert os.waitstatus_to_exitcode(status)==0
finally:
    if pid:
        os.kill(pid,9)
        os.waitpid(pid,0)
    os.close(fd)
"#;
    let out = std::process::Command::new("python3")
        .args([
            "-c",
            script,
            BIN,
            "--runtime-dir",
            a.0.join("run").to_str().unwrap(),
            "mesh",
            "library",
            "review",
            "user",
            &left,
            &right,
            file.to_str().unwrap(),
        ])
        .env("XDG_CONFIG_HOME", a.0.join("config"))
        .env("XDG_STATE_HOME", a.0.join("state"))
        .env("HOME", &a.0)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let heads = client.library_heads(&scope).unwrap();
    assert_eq!(heads.len(), 1);
    let mut parents = vec![left, right.clone()];
    parents.sort();
    assert_eq!(heads[0].revision.parents, parents);
    assert_eq!(heads[0].revision.name, "renamed");
    assert_eq!(
        client.library_source(&scope, &heads[0]).unwrap(),
        merged.as_bytes()
    );
    let restored = run(
        &a.0,
        &["mesh", "library", "restore", "user", &heads[0].id, &right],
    );
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    let heads = client.library_heads(&scope).unwrap();
    assert!(!heads[0].revision.deleted);
    assert_eq!(
        client.library_source(&scope, &heads[0]).unwrap(),
        src.as_bytes()
    );
}
