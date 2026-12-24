//! Plugins in the real daemon: approval, events from real shells, notices and recovery (#178).
use poimen_domain::session::SessionId;
use poimen_protocol::{PluginInfo, PluginNotice, RequestBody, ResponseBody};
use poimen_sdk::PoimenClient;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

mod lab;
use lab::{Lab, until};

const AVISO: &str = include_str!("../../../tests/fixtures/plugins/aviso/main.lua");
const LOOP: &str = "poimen.on('session.exited', function() while true do end end)";

fn dir(root: &Path) -> PathBuf {
    root.join(".config/poimen")
}

fn write(root: &Path, id: &str, code: &str) {
    let plugin = dir(root).join("plugins").join(id);
    fs::create_dir_all(&plugin).unwrap();
    let manifest = format!(
        "id = \"{id}\"\nversion = \"1.0.0\"\napi = 1\nentry = \"main.lua\"\n\
         permissions = [\"sessions.read\", \"ui.notify\"]\n"
    );
    fs::write(plugin.join("plugin.toml"), manifest).unwrap();
    fs::write(plugin.join("main.lua"), code).unwrap();
    let mut path = plugin.clone();
    // The rules of the configuration: nothing that others can write.
    while path != root {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path.pop();
    }
    for file in ["plugin.toml", "main.lua"] {
        fs::set_permissions(plugin.join(file), fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn call(lab: &Lab, body: RequestBody) -> Result<ResponseBody, String> {
    let mut client = PoimenClient::connect(&lab.socket()).map_err(|e| e.to_string())?;
    client.call(body).map_err(|e| e.to_string())
}

fn rows(lab: &Lab, body: RequestBody) -> Result<Vec<PluginInfo>, String> {
    match call(lab, body)? {
        ResponseBody::Plugins { rows } => Ok(rows),
        ResponseBody::Error { message, .. } => Err(message),
        other => panic!("{other:?}"),
    }
}

fn row(lab: &Lab, id: &str) -> PluginInfo {
    let all = rows(lab, RequestBody::PluginList).unwrap();
    all.into_iter().find(|r| r.id == id).expect("a row")
}

fn enable(lab: &Lab, id: &str) -> Result<Vec<PluginInfo>, String> {
    let fingerprint = row(lab, id).fingerprint.unwrap();
    let plugin = id.into();
    rows(
        lab,
        RequestBody::PluginEnable {
            plugin,
            fingerprint,
        },
    )
}

fn notices(lab: &Lab) -> Vec<PluginNotice> {
    match call(lab, RequestBody::PluginNotices { after: 0 }).unwrap() {
        ResponseBody::PluginNotices { notices, .. } => notices,
        other => panic!("{other:?}"),
    }
}

/// The pid and command line of each child process of this daemon.
fn children(lab: &Lab) -> Vec<(u32, String)> {
    let out = Command::new("ps")
        .args(["-axo", "pid=,ppid=,args="])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let daemon = lab.child.id().to_string();
    text.lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            (words.next()? == daemon).then(|| (pid, l.to_owned()))
        })
        .collect()
}

/// The pids of the plugin processes of this daemon.
fn hosts(lab: &Lab) -> Vec<u32> {
    let all = children(lab).into_iter();
    all.filter(|(_, args)| args.contains("plugin-host"))
        .map(|(pid, _)| pid)
        .collect()
}

/// The processes of session `s1` and what its terminal shows.
fn screen(lab: &Lab) -> String {
    let read = |args: &[&str]| {
        let out = Lab::command(&lab.root).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let pids = read(&["inspect", "s1"]);
    let pids: Vec<_> = pids.lines().filter(|l| l.contains("_pid")).collect();
    assert_eq!(pids.len(), 2, "{pids:?}");
    pids.join(" ") + &read(&["pane", "read", "w1:p1"])
}

fn shell(lab: &Lab, script: &str) {
    lab.cli(&["start", "--workspace", "w1", "--", "/bin/sh", "-c", script]);
}

fn settle() {
    std::thread::sleep(Duration::from_millis(2500));
}

fn restart(lab: &mut Lab) {
    lab.child.kill().unwrap();
    lab.child.wait().unwrap();
    lab.child = Lab::daemon(&lab.root);
    until("daemon did not come back", || {
        call(lab, RequestBody::PluginList).is_ok()
    });
}

#[test]
fn an_approved_plugin_announces_a_real_exit_once_even_after_a_restart() {
    let mut lab = Lab::start();
    write(&lab.root, "aviso", AVISO);
    // Files alone, and even the preference alone, start nothing.
    assert_eq!(row(&lab, "aviso").state(), "off");
    fs::write(
        dir(&lab.root).join("config.toml"),
        "schema_version = 1\n[plugins.aviso]\nenabled = true\n",
    )
    .unwrap();
    fs::set_permissions(
        dir(&lab.root).join("config.toml"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    restart(&mut lab);
    assert_eq!(row(&lab, "aviso").state(), "needs-approval");
    assert!(hosts(&lab).is_empty());

    enable(&lab, "aviso").unwrap();
    assert_eq!(row(&lab, "aviso").state(), "running");
    assert_eq!(hosts(&lab).len(), 1);
    shell(&lab, "sleep 1");
    until("no notice", || !notices(&lab).is_empty());
    settle();
    let all = notices(&lab);
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].plugin, "aviso");
    assert_eq!(all[0].session, SessionId::new(1));
    assert!(all[0].text.starts_with("Terminó la sesión "));

    // The approval survives, the plugin starts by itself and the old exit is not news.
    restart(&mut lab);
    until("not started again", || {
        row(&lab, "aviso").state() == "running"
    });
    settle();
    assert_eq!(notices(&lab), []);

    // A shell that outlives the daemon is announced, once, by the next one.
    shell(&lab, "sleep 3");
    restart(&mut lab);
    until("no notice after the restart", || !notices(&lab).is_empty());
    settle();
    let seen: Vec<_> = notices(&lab).iter().map(|n| n.session).collect();
    assert_eq!(seen, [SessionId::new(2)]);
}

#[test]
fn changed_files_need_a_new_approval_and_revoking_removes_everything() {
    let mut lab = Lab::start();
    write(&lab.root, "aviso", AVISO);
    enable(&lab, "aviso").unwrap();
    let first = row(&lab, "aviso").running.unwrap();
    shell(&lab, "true");
    until("no notice", || !notices(&lab).is_empty());

    // Other bytes: the approved process goes on, and a reload does not run them.
    write(&lab.root, "aviso", LOOP);
    let changed = row(&lab, "aviso");
    assert_eq!((changed.state(), changed.approved), ("running-old", false));
    let reload = || {
        let plugin = "aviso".into();
        rows(&lab, RequestBody::PluginReload { plugin })
    };
    assert!(reload().unwrap_err().contains("not approved"));
    assert_eq!(row(&lab, "aviso").running.as_ref(), Some(&first));
    // Approving what was reviewed before is refused too.
    let stale = RequestBody::PluginEnable {
        plugin: "aviso".into(),
        fingerprint: first.clone(),
    };
    assert!(rows(&lab, stale).unwrap_err().contains("changed"));
    // A version that does not start leaves the approved one in place.
    write(&lab.root, "aviso", "error('no')");
    assert!(enable(&lab, "aviso").is_err());
    assert_eq!(row(&lab, "aviso").running.as_ref(), Some(&first));
    // The first version is still approved, so it can be reloaded.
    write(&lab.root, "aviso", AVISO);
    reload().unwrap();
    assert_eq!(hosts(&lab).len(), 1);

    let plugin = "aviso".into();
    rows(&lab, RequestBody::PluginDisable { plugin }).unwrap();
    assert_eq!(notices(&lab), []);
    assert!(hosts(&lab).is_empty());
    let off = row(&lab, "aviso");
    assert_eq!((off.state(), off.approved), ("off", false));
    restart(&mut lab);
    settle();
    assert!(hosts(&lab).is_empty());
}

#[test]
fn a_lua_failure_and_a_lost_daemon_keep_the_session_with_and_without_plugins() {
    let mut lab = Lab::start();
    write(&lab.root, "aviso", AVISO);
    write(&lab.root, "bucle", LOOP);
    enable(&lab, "aviso").unwrap();
    enable(&lab, "bucle").unwrap();
    assert_eq!(hosts(&lab).len(), 2);
    shell(&lab, "echo ready; exec sleep 60");
    until("no output", || screen(&lab).contains("ready"));
    let before = screen(&lab);
    shell(&lab, "true");
    until("the loop was not stopped", || {
        row(&lab, "bucle").state() == "stopped"
    });
    let error = row(&lab, "bucle").error.unwrap();
    assert!(error.contains("too long"), "{error}");
    until("the other one missed it", || notices(&lab).len() == 1);
    assert_eq!(hosts(&lab).len(), 1);
    assert_eq!(screen(&lab), before);
    settle();
    assert_eq!(row(&lab, "bucle").state(), "stopped", "started by itself");

    // The daemon dies too. No network process takes part in the recovery.
    restart(&mut lab);
    assert_eq!(screen(&lab), before);
    assert!(
        !children(&lab)
            .iter()
            .any(|(_, args)| args.contains("poimen-net"))
    );

    for id in ["aviso", "bucle"] {
        let plugin = id.into();
        rows(&lab, RequestBody::PluginDisable { plugin }).unwrap();
    }
    assert!(hosts(&lab).is_empty() && notices(&lab).is_empty());
    restart(&mut lab);
    assert_eq!(screen(&lab), before);
    shell(&lab, "true");
    settle();
    assert!(hosts(&lab).is_empty() && notices(&lab).is_empty());
}

#[test]
fn only_the_operator_decides_and_two_machines_are_independent() {
    let (one, two) = (Lab::start(), Lab::start());
    for lab in [&one, &two] {
        write(&lab.root, "aviso", AVISO);
    }
    enable(&one, "aviso").unwrap();
    assert_eq!(row(&two, "aviso").state(), "off");
    assert!(hosts(&two).is_empty());
    assert!(!dir(&two.root).join("config.toml").exists());

    // From inside a pane the same request is refused.
    let out = two.root.join("answer");
    let test = std::env::current_exe().unwrap();
    shell(
        &two,
        &format!(
            "POIMEN_TEST_SOCKET={} {} from_a_pane --exact --nocapture > {} 2>&1; mv {} {}.done",
            two.socket().display(),
            test.display(),
            out.display(),
            out.display(),
            out.display()
        ),
    );
    let done = two.root.join("answer.done");
    until("no answer from the pane", || done.exists());
    let text = fs::read_to_string(done).unwrap();
    assert!(text.contains("outside the calling pane"), "{text}");
}

/// Not a test by itself: what the previous test runs inside a pane.
#[test]
fn from_a_pane() {
    let Some(socket) = std::env::var_os("POIMEN_TEST_SOCKET") else {
        return;
    };
    let mut client = PoimenClient::connect(Path::new(&socket)).unwrap();
    println!("{:?}", client.call(RequestBody::PluginList));
}

#[test]
fn a_broken_user_file_does_not_stop_a_revocation() {
    let lab = Lab::start();
    write(&lab.root, "aviso", AVISO);
    enable(&lab, "aviso").unwrap();
    let file = dir(&lab.root).join("config.toml");
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    fs::write(&file, "not toml").unwrap();
    let plugin = "aviso".into();
    let at = Instant::now();
    rows(&lab, RequestBody::PluginDisable { plugin }).unwrap();
    assert!(at.elapsed() < Duration::from_secs(2));
    let row = row(&lab, "aviso");
    assert_eq!((row.running, row.approved), (None, false));
    assert!(row.error.unwrap().contains("user file was not changed"));
    assert_eq!(fs::read_to_string(file).unwrap(), "not toml");
}

fn plugin(lab: &Lab, args: &[&str]) -> (bool, String) {
    let out = Lab::command(&lab.root)
        .arg("plugin")
        .args(args)
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8(text).unwrap())
}

#[test]
fn the_command_reviews_approves_reloads_and_revokes() {
    let lab = Lab::start();
    assert_eq!(plugin(&lab, &["list"]), (true, "no plugins\n".into()));
    write(&lab.root, "aviso", AVISO);
    let (ok, text) = plugin(&lab, &["check", "aviso"]);
    assert!(ok && text.contains("sessions.read, ui.notify"), "{text}");
    let fingerprint = row(&lab, "aviso").fingerprint.unwrap();
    assert!(text.contains(&fingerprint), "{text}");

    // Without a terminal to answer, nothing is approved.
    let (ok, text) = plugin(&lab, &["enable", "aviso"]);
    assert!(ok && text.contains("Nothing was approved") && text.contains(&fingerprint));
    assert!(hosts(&lab).is_empty());
    let (ok, text) = plugin(&lab, &["enable", "aviso", "--yes", "0000"]);
    assert!(!ok && text.contains("review them again"), "{text}");
    let (ok, text) = plugin(&lab, &["enable", "aviso", "--yes", &fingerprint]);
    assert!(ok && text.contains("aviso  running  1.0.0"), "{text}");
    assert_eq!(hosts(&lab).len(), 1);

    let (ok, text) = plugin(&lab, &["list", "--json"]);
    let rows: Vec<PluginInfo> = serde_json::from_str(&text).unwrap();
    assert!(ok && rows == [row(&lab, "aviso")]);
    write(&lab.root, "aviso", LOOP);
    let (ok, text) = plugin(&lab, &["reload", "aviso"]);
    assert!(!ok && text.contains("not approved"), "{text}");
    let (_, text) = plugin(&lab, &["list"]);
    assert!(text.contains("running-old"), "{text}");

    assert!(plugin(&lab, &["disable", "aviso"]).0);
    assert!(hosts(&lab).is_empty());
    for bad in [
        &["enable", "../x"][..],
        &["disable", "../x"],
        &["what"],
        &[],
    ] {
        assert!(!plugin(&lab, bad).0, "{bad:?}");
    }
}

#[test]
fn safe_mode_starts_no_plugins_and_can_still_revoke() {
    let mut lab = Lab::start();
    write(&lab.root, "aviso", AVISO);
    enable(&lab, "aviso").unwrap();
    shell(&lab, "exec sleep 60");
    let init = dir(&lab.root).join("init.lua");
    fs::write(&init, "error('broken')").unwrap();
    fs::set_permissions(&init, fs::Permissions::from_mode(0o600)).unwrap();
    lab.child.kill().unwrap();
    lab.child.wait().unwrap();
    let (ok, text) = plugin(&lab, &["disable", "aviso"]);
    assert!(!ok && text.contains("--safe-mode daemon"), "{text}");

    let mut safe = Command::new(env!("CARGO_BIN_EXE_poimen"));
    safe.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &lab.root)
        .env("XDG_STATE_HOME", lab.root.join("state"))
        .current_dir(&lab.root)
        .arg("--safe-mode")
        .arg("--runtime-dir")
        .arg(lab.root.join("run"))
        .arg("daemon")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    lab.child = safe.spawn().unwrap();
    until("the safe daemon did not start", || {
        call(&lab, RequestBody::PluginList).is_ok()
    });
    settle();
    assert!(hosts(&lab).is_empty());
    // init.lua is not read, so the preference is known; and starting is refused.
    assert_eq!(row(&lab, "aviso").state(), "stopped");
    assert!(enable(&lab, "aviso").unwrap_err().contains("safe mode"));
    let (ok, text) = plugin(&lab, &["disable", "aviso"]);
    assert!(ok && !text.contains("warning"), "{text}");
    assert_eq!(row(&lab, "aviso").state(), "off");
    let out = Lab::command(&lab.root).arg("list").output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("s1") && text.contains("running"), "{text}");
}
