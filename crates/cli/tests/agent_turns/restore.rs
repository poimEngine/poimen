use super::*;
use poimen_protocol::v2::threads::{RestoreEdge, RestorePlan};

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}");
    output.stdout
}

fn setup(name: &str, vendor: &str) -> (Daemon, PathBuf, Uuid, Uuid) {
    let d = Daemon::start(name);
    let root = d.root.join("project");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q"]);
    fs::write(root.join("a"), "before\n").unwrap();
    fs::write(root.join("b"), "other\n").unwrap();
    git(&root, &["add", "--", "a", "b"]);
    let thread = Uuid::now_v7();
    d.call(Operation::ThreadCreate {
        workspace: "w1".into(),
        request_id: thread,
        title: "restore".into(),
        cwd: GitPath::new(root.as_os_str().as_encoded_bytes()),
        role: None,
        mode: None,
        account: None,
    });
    let turn = Uuid::now_v7();
    assert_eq!(d.send_as(thread, turn, Some(vendor), "wait"), "working");
    until("start checkpoint missing", || {
        !points(&d, thread).checkpoints.is_empty()
    });
    if vendor == "writes" {
        until("end checkpoint missing", || {
            points(&d, thread).checkpoints.len() == 2
        });
    }
    (d, root, thread, turn)
}

fn points(d: &Daemon, thread: Uuid) -> poimen_protocol::v2::threads::ThreadCheckpoints {
    let Reply::ThreadCheckpoints { checkpoints } = d.call(Operation::ThreadCheckpoints { thread })
    else {
        panic!()
    };
    checkpoints
}

fn restore(
    d: &Daemon,
    thread: Uuid,
    source: Uuid,
    edge: RestoreEdge,
    token: Option<&str>,
) -> Result<RestorePlan, String> {
    let Reply::ThreadRestore { restore } = d.try_call(Operation::ThreadRestore {
        thread,
        source,
        edge,
        path: None,
        confirm: token.map(str::to_owned),
    })?
    else {
        panic!()
    };
    Ok(restore)
}

#[test]
fn preview_binds_worktree_and_index_and_undo_preserves_unrelated_files() {
    let (d, root, t, turn) = setup("restore-preview", "writes");
    let file = root.join("a");
    fs::write(&file, "staged\n").unwrap();
    git(&root, &["add", "--", "a"]);
    fs::write(&file, "unsaved\n").unwrap();
    fs::remove_file(root.join("b")).unwrap();
    fs::write(root.join("mine"), "mine").unwrap();
    let preview = || restore(&d, t, turn, RestoreEdge::Start, None).unwrap();
    let apply = |p: &RestorePlan| restore(&d, t, turn, RestoreEdge::Start, Some(&p.confirm));
    let p = preview();
    assert_eq!(p.write, ["a", "b"]);
    assert!(
        p.skipped.is_empty(),
        "unrelated paths are outside the restore"
    );
    assert!(p.remove.is_empty() && p.warning.contains("fork"));
    assert!(p.staged.iter().any(|name| name == "a"));
    assert_eq!(fs::read(&file).unwrap(), b"unsaved\n");
    assert!(points(&d, t).backups.is_empty());
    fs::write(root.join("mine"), "new edit").unwrap();
    assert_eq!(apply(&p).unwrap_err(), "conflict");
    let p = preview();
    git(&root, &["add", "--", "mine"]);
    assert_eq!(apply(&p).unwrap_err(), "conflict");
    let index = git(&root, &["ls-files", "--stage"]);
    let p = preview();
    let backup = apply(&p).unwrap().backup.unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"before\n");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"other\n");
    assert_eq!(fs::read(root.join("agent.txt")).unwrap(), b"wait\n");
    assert_eq!(fs::read(root.join("mine")).unwrap(), b"new edit");
    assert_eq!(git(&root, &["ls-files", "--stage"]), index);
    assert_eq!(points(&d, t).backups, [backup]);
    let undo = restore(&d, t, backup, RestoreEdge::Undo, None).unwrap();
    assert_eq!(undo.remove, ["b"]);
    restore(&d, t, backup, RestoreEdge::Undo, Some(&undo.confirm)).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"unsaved\n");
    assert!(!root.join("b").exists());
    assert_eq!(git(&root, &["ls-files", "--stage"]), index);
}

#[test]
fn active_turn_cannot_restore() {
    let (d, root, t, turn) = setup("restore-active", "steps");
    fs::write(root.join("a"), "active").unwrap();
    let result = restore(&d, t, turn, RestoreEdge::Start, None);
    fs::write(root.join("wait"), "").unwrap();
    assert_eq!(result.unwrap_err(), "turn_active");
    assert_eq!(fs::read(root.join("a")).unwrap(), b"active");
}

#[test]
fn restore_one_path_recovers_after_sigkill_before_ack() {
    let (mut d, root, t, turn) = setup("restore-kill", "writes");
    d.call(Operation::ThreadClose { thread: t });
    until("agent stayed", || !d.info(t).agent);
    fs::write(root.join("a"), "uncommitted").unwrap();
    fs::write(root.join("b"), "unrelated").unwrap();
    // Hold the real Git child after applying the patch, before the daemon
    // receives its exit status. Only this fixture's daemon sees this PATH.
    let bin = d.root.join("test-bin");
    fs::create_dir(&bin).unwrap();
    let shim = bin.join("git");
    fs::write(
        &shim,
        r#"#!/bin/sh
real_git=$(PATH=/usr/bin:/bin:/run/current-system/sw/bin command -v git) || exit 127
case " $* " in
  *" apply "*" --check "*) exec "$real_git" "$@" ;;
  *" apply "*) "$real_git" "$@" || exit 1
      touch "$HOME/applied"
      sleep 3 ;;
  *) exec "$real_git" "$@" ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    d.child = Daemon::spawn_with_path(&d.root, &format!("{}:{TOOL_PATH}", bin.display()));
    let (tid, id) = (t.to_string(), turn.to_string());
    let args = ["thread", "restore", &tid, &id, "start", "--path", "a"];
    let preview = d.run(&args);
    assert!(preview.status.success(), "{preview:?}");
    let out: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(out["restore"]["write"], serde_json::json!(["a"]));
    let token = out["restore"]["confirm"].as_str().unwrap();
    let mut client = Daemon::isolate(&d.root, &mut Command::new(BIN))
        .arg("--runtime-dir")
        .arg(d.root.join("run"))
        .args(args)
        .args(["--confirm", token])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("Git never applied the patch", || {
        d.root.join("applied").exists()
    });
    d.crash(Duration::ZERO);
    assert!(!client.wait().unwrap().success());
    fs::remove_file(shim).unwrap();
    assert_eq!(fs::read(root.join("a")).unwrap(), b"before\n");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"unrelated");
    let backup = *points(&d, t)
        .backups
        .first()
        .expect("backup missing after SIGKILL");
    let undo = restore(&d, t, backup, RestoreEdge::Undo, None).unwrap();
    assert_eq!(undo.write, ["a"]);
    restore(&d, t, backup, RestoreEdge::Undo, Some(&undo.confirm)).unwrap();
    assert_eq!(fs::read(root.join("a")).unwrap(), b"uncommitted");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"unrelated");
}

#[test]
fn restore_skips_ignored_files_and_never_replaces_a_directory_with_a_file() {
    let (d, root, t, turn) = setup("restore-scope", "writes");
    fs::remove_file(root.join("a")).unwrap();
    fs::create_dir(root.join("a")).unwrap();
    fs::write(root.join("a/mine"), "keep").unwrap();
    git(&root, &["rm", "--cached", "--", "b"]);
    fs::write(root.join(".git/info/exclude"), "b\n").unwrap();
    fs::write(root.join("b"), "ignored").unwrap();
    let preview = restore(&d, t, turn, RestoreEdge::Start, None).unwrap();
    assert!(preview.write.is_empty() && preview.remove.is_empty());
    assert!(preview.skipped.iter().any(|n| n == "a") && preview.skipped.iter().any(|n| n == "b"));
    assert_eq!(
        restore(&d, t, turn, RestoreEdge::Start, Some(&preview.confirm)).unwrap_err(),
        "nothing_to_restore"
    );
    assert_eq!(fs::read(root.join("a/mine")).unwrap(), b"keep");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"ignored");
}
