//! End-to-end integration tests for P70 (#343): operator-approved project worktree scripts,
//! fingerprint invalidation on edit, managed-session memory admission & process cleanup, failure
//! preservation of the worktree, and safe cleanup refusing unsaved changes or unpublished commits.

use poimen_daemon::adapters::{
    WorktreeCleanupBlocked, check_worktree_cleanup_safety, maybe_create_git_worktree,
};
use poimen_daemon::{Config as DaemonConfig, current_uid, serve_until_with_governor};
use poimen_local::write_request;
use poimen_protocol::{ErrorCode, Request, RequestBody, Response, ResponseBody, read_frame};
use poimen_sdk::policy::{
    AdmissionDecision, AdmissionRequest, CleanupReport, CommunityGovernor, HostMemorySnapshot,
    ReclaimAction, ResourceGovernor, SessionResourceSnapshot,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("poimen-p70-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(repo.join(".poimen")).unwrap();
    fs::create_dir_all(repo.join("scripts")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    repo
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Client {
    stream: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(runtime_dir: &Path) -> Self {
        let sock = runtime_dir.join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Err(e) => panic!("connect daemon {}: {e}", sock.display()),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write_request(
            &mut stream,
            &Request {
                id: 1,
                body: RequestBody::Hello { versions: vec![1] },
            },
        )
        .unwrap();
        let resp: Response = read_frame(&mut stream).unwrap();
        assert!(
            matches!(resp.body, ResponseBody::HelloOk { .. }),
            "{resp:?}"
        );
        Self { stream, next_id: 2 }
    }

    fn call(&mut self, body: RequestBody) -> ResponseBody {
        let id = self.next_id;
        self.next_id += 1;
        write_request(&mut self.stream, &Request { id, body }).unwrap();
        let resp: Response = read_frame(&mut self.stream).unwrap();
        resp.body
    }
}

fn holder_bin() -> PathBuf {
    let cur = std::env::current_exe().unwrap();
    let target_dir = cur.parent().unwrap().parent().unwrap();
    for cand in [
        target_dir.join("poimen"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/poimen"),
    ] {
        if cand.exists() {
            return cand;
        }
    }
    // Fall back to prebuilt binary if available; test helper skips holder-backed cases only if absent.
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/bin/poimen")
}

struct TestDaemon {
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestDaemon {
    fn start(runtime_dir: PathBuf, bin: PathBuf, governor: Box<dyn ResourceGovernor>) -> Self {
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let cfg = DaemonConfig {
            runtime_dir,
            holder_program: bin,
            holder_args: vec!["holder".into()],
            owner_uid: current_uid().unwrap(),
        };
        let handle = thread::spawn(move || {
            let _ = serve_until_with_governor(cfg, flag, governor);
        });
        Self {
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct DenyAllGovernor;

impl ResourceGovernor for DenyAllGovernor {
    fn name(&self) -> &'static str {
        "deny-all-test"
    }

    fn admit_unmeasured(
        &self,
        _request: &AdmissionRequest,
        _budget: Option<u64>,
        _available: Option<u64>,
    ) -> AdmissionDecision {
        AdmissionDecision::Deny {
            reason: "test memory budget exhausted".into(),
        }
    }

    fn admit(
        &self,
        _req: &AdmissionRequest,
        _host: &HostMemorySnapshot,
        _sessions: &[SessionResourceSnapshot],
    ) -> AdmissionDecision {
        AdmissionDecision::Deny {
            reason: "test memory budget exhausted".into(),
        }
    }

    fn plan_reclaim(
        &self,
        _host: &HostMemorySnapshot,
        _sessions: &[SessionResourceSnapshot],
    ) -> Vec<ReclaimAction> {
        Vec::new()
    }

    fn record_cleanup(&self, _report: &CleanupReport) {}
}

fn is_pid_alive(pid: u32) -> bool {
    let Ok(stat) = fs::read(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(close) = stat.iter().rposition(|b| *b == b')') else {
        return false;
    };
    let state = stat[close + 1..]
        .split(|b| b.is_ascii_whitespace())
        .find(|s| !s.is_empty());
    !matches!(state, Some(b"Z" | b"X"))
}

#[test]
fn cleanup_safety_blocks_unsaved_changes_and_unpublished_commits_but_allows_clean_worktree() {
    let root = temp_dir("cleanup-safety");
    let repo = init_repo(&root);
    let (wt, branch) = maybe_create_git_worktree(&repo, "clean-check")
        .unwrap()
        .unwrap();

    // Clean worktree at main HEAD -> allowed.
    let guard = check_worktree_cleanup_safety(&wt).expect("clean worktree is safe");
    assert_eq!(guard.branch.as_deref(), Some(branch.as_str()));

    // 1. Untracked file -> blocked as UnsavedChanges.
    fs::write(wt.join("draft.txt"), "unsaved\n").unwrap();
    let blocked = check_worktree_cleanup_safety(&wt).unwrap_err();
    assert!(
        matches!(blocked, WorktreeCleanupBlocked::UnsavedChanges { .. }),
        "expected UnsavedChanges, got {blocked:?}"
    );
    fs::remove_file(wt.join("draft.txt")).unwrap();

    // 2. Local unpublished commit (local-only repo) -> blocked as UnpublishedCommits.
    fs::write(wt.join("feature.txt"), "committed\n").unwrap();
    git(&wt, &["add", "feature.txt"]);
    git(&wt, &["commit", "-q", "-m", "local work"]);
    let blocked = check_worktree_cleanup_safety(&wt).unwrap_err();
    assert!(
        matches!(
            blocked,
            WorktreeCleanupBlocked::UnpublishedCommits { count: 1, .. }
        ),
        "expected UnpublishedCommits(1), got {blocked:?}"
    );

    // 3. Push to a bare remote -> commit is published -> allowed!
    let bare = root.join("origin.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "-q"]);
    git(
        &repo,
        &["remote", "add", "origin", &bare.display().to_string()],
    );
    git(&wt, &["push", "-q", "-u", "origin", &branch]);
    check_worktree_cleanup_safety(&wt).expect("pushed clean worktree is safe");

    // 4. Another local commit ahead of upstream -> blocked again!
    fs::write(wt.join("feature2.txt"), "ahead\n").unwrap();
    git(&wt, &["add", "feature2.txt"]);
    git(&wt, &["commit", "-q", "-m", "ahead of upstream"]);
    let blocked = check_worktree_cleanup_safety(&wt).unwrap_err();
    assert!(
        matches!(
            blocked,
            WorktreeCleanupBlocked::UnpublishedCommits { count: 1, .. }
        ),
        "expected UnpublishedCommits ahead of upstream, got {blocked:?}"
    );

    // 5. Main repository working tree itself is NEVER removable as a worktree.
    let main_blocked = check_worktree_cleanup_safety(&repo).unwrap_err();
    assert!(matches!(
        main_blocked,
        WorktreeCleanupBlocked::MainRepository(_)
    ));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn worktree_scripts_require_approval_invalidate_on_edit_clean_processes_and_respect_admission() {
    let bin = holder_bin();
    assert!(
        bin.exists(),
        "poimen binary must exist for live holder worktree script test: {}",
        bin.display()
    );

    let root = temp_dir("e2e");
    let runtime_dir = root.join("runtime");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let repo = init_repo(&root);
    let bg_pid_file = root.join("bg_child.pid");
    let setup_marker = root.join("setup_ran.flag");
    let cleanup_marker = root.join("cleanup_ran.flag");

    let setup_script = repo.join("scripts/setup.sh");
    write_exec(
        &setup_script,
        &format!(
            "#!/bin/sh\nnohup sleep 120 </dev/null >/dev/null 2>&1 &\necho $! > '{}'\necho SETUP_VISIBLE_OK\ntouch '{}'\nexit 0\n",
            bg_pid_file.display(),
            setup_marker.display()
        ),
    );
    let cleanup_script = repo.join("scripts/cleanup.sh");
    write_exec(
        &cleanup_script,
        &format!(
            "#!/bin/sh\necho CLEANUP_VISIBLE_OK\ntouch '{}'\nexit 0\n",
            cleanup_marker.display()
        ),
    );
    let hang_pid_file = root.join("hang_run.pid");
    let run_script = repo.join("scripts/run_hang.sh");
    write_exec(
        &run_script,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
            hang_pid_file.display()
        ),
    );
    fs::write(
        repo.join(".poimen/config.toml"),
        "schema_version = 1\n\
         [worktree]\n\
         timeout_secs = 30\n\
         [worktree.setup]\n\
         program = \"./scripts/setup.sh\"\n\
         [worktree.run]\n\
         program = \"./scripts/run_hang.sh\"\n\
         timeout_secs = 1\n\
         [worktree.cleanup]\n\
         program = \"./scripts/cleanup.sh\"\n",
    )
    .unwrap();
    git(
        &repo,
        &[
            "add",
            ".poimen/config.toml",
            "scripts/setup.sh",
            "scripts/run_hang.sh",
            "scripts/cleanup.sh",
        ],
    );
    git(&repo, &["commit", "-q", "-m", "add worktree scripts"]);

    let (wt, _branch) = maybe_create_git_worktree(&repo, "p70-agent")
        .unwrap()
        .unwrap();

    let daemon = TestDaemon::start(
        runtime_dir.clone(),
        bin.clone(),
        Box::<CommunityGovernor>::default(),
    );
    let mut client = Client::connect(&runtime_dir);

    // 1. Unapproved script MUST NOT execute.
    let resp = client.call(RequestBody::WorktreeScriptRun {
        cwd: repo.display().to_string(),
        worktree: wt.display().to_string(),
        kind: "setup".into(),
        workspace: None,
        tab: None,
    });
    assert!(
        matches!(
            resp,
            ResponseBody::Error {
                code: ErrorCode::PermissionDenied,
                ..
            }
        ),
        "unapproved script must be denied: {resp:?}"
    );
    assert!(!setup_marker.exists(), "unapproved script must never run");

    // 2. List scripts -> shows unapproved + fingerprint.
    let list_resp = client.call(RequestBody::WorktreeScriptsList {
        cwd: repo.display().to_string(),
    });
    let setup_fp = match list_resp {
        ResponseBody::WorktreeScripts { scripts, .. } => {
            let s = scripts.iter().find(|s| s.kind == "setup").unwrap();
            assert!(!s.approved);
            assert!(!s.approval_stale);
            s.fingerprint.clone().unwrap()
        }
        other => panic!("unexpected list: {other:?}"),
    };

    // 3. Approve exact fingerprint and run -> runs in normal session, captures output, kills bg child!
    let approve_resp = client.call(RequestBody::WorktreeScriptApprove {
        cwd: repo.display().to_string(),
        kind: "setup".into(),
        fingerprint: Some(setup_fp),
    });
    assert!(
        matches!(approve_resp, ResponseBody::WorktreeScriptApproved { .. }),
        "{approve_resp:?}"
    );

    let run_resp = client.call(RequestBody::WorktreeScriptRun {
        cwd: repo.display().to_string(),
        worktree: wt.display().to_string(),
        kind: "setup".into(),
        workspace: None,
        tab: None,
    });
    match run_resp {
        ResponseBody::WorktreeScriptResult {
            exit_code,
            timed_out,
            output_tail,
            ..
        } => {
            assert_eq!(exit_code, Some(0));
            assert!(!timed_out);
            assert!(
                output_tail.contains("SETUP_VISIBLE_OK"),
                "expected visible script output in tail, got: {output_tail:?}"
            );
        }
        other => panic!("unexpected run result: {other:?}"),
    }
    assert!(setup_marker.exists());

    // Background child spawned by the script MUST have been cleaned up on session close.
    let bg_pid: u32 = fs::read_to_string(&bg_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && is_pid_alive(bg_pid) {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !is_pid_alive(bg_pid),
        "background script child pid {bg_pid} survived session close"
    );

    // 4. Editing the script file in the worktree (e.g. a modified branch) invalidates approval!
    let failing_script = "#!/bin/sh\necho SETUP_FAILED_REASON\nexit 7\n";
    let wt_setup_script = wt.join("scripts/setup.sh");
    write_exec(&wt_setup_script, failing_script);
    let stale_resp = client.call(RequestBody::WorktreeScriptRun {
        cwd: repo.display().to_string(),
        worktree: wt.display().to_string(),
        kind: "setup".into(),
        workspace: None,
        tab: None,
    });
    assert!(
        matches!(
            stale_resp,
            ResponseBody::Error {
                code: ErrorCode::PermissionDenied,
                ..
            }
        ),
        "edited script must invalidate approval: {stale_resp:?}"
    );

    // Re-approve the modified failing script -> runs, fails with exit 7, and keeps worktree intact!
    let reapprove = client.call(RequestBody::WorktreeScriptApprove {
        cwd: wt.display().to_string(),
        kind: "setup".into(),
        fingerprint: None,
    });
    assert!(matches!(
        reapprove,
        ResponseBody::WorktreeScriptApproved { .. }
    ));
    let fail_resp = client.call(RequestBody::WorktreeScriptRun {
        cwd: repo.display().to_string(),
        worktree: wt.display().to_string(),
        kind: "setup".into(),
        workspace: None,
        tab: None,
    });
    match fail_resp {
        ResponseBody::WorktreeScriptResult {
            exit_code,
            timed_out,
            worktree_removed,
            ..
        } => {
            assert_eq!(exit_code, Some(7));
            assert!(!timed_out);
            assert!(!worktree_removed);
        }
        other => panic!("unexpected failing setup result: {other:?}"),
    }
    assert!(
        wt.exists(),
        "failed setup must leave worktree available for inspection"
    );

    // Restore wt/scripts/setup.sh so wt is clean before cleanup tests.
    git(&wt, &["checkout", "--", "scripts/setup.sh"]);

    // 4b. Timeout enforcement + session close cleans up hung script process.
    assert!(matches!(
        client.call(RequestBody::WorktreeScriptApprove {
            cwd: wt.display().to_string(),
            kind: "run".into(),
            fingerprint: None,
        }),
        ResponseBody::WorktreeScriptApproved { .. }
    ));
    let timeout_resp = client.call(RequestBody::WorktreeScriptRun {
        cwd: repo.display().to_string(),
        worktree: wt.display().to_string(),
        kind: "run".into(),
        workspace: None,
        tab: None,
    });
    assert!(
        matches!(
            timeout_resp,
            ResponseBody::WorktreeScriptResult {
                timed_out: true,
                worktree_removed: false,
                ..
            }
        ),
        "expected timed_out=true for hung run script: {timeout_resp:?}"
    );
    let hang_pid: u32 = fs::read_to_string(&hang_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && is_pid_alive(hang_pid) {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !is_pid_alive(hang_pid),
        "timed-out script pid {hang_pid} survived session close"
    );

    // 5. Approve cleanup script; dirty worktree MUST be refused without removing worktree.
    let approve_clean = client.call(RequestBody::WorktreeScriptApprove {
        cwd: repo.display().to_string(),
        kind: "cleanup".into(),
        fingerprint: None,
    });
    assert!(matches!(
        approve_clean,
        ResponseBody::WorktreeScriptApproved { .. }
    ));
    fs::write(wt.join("dirty.txt"), "do not lose me\n").unwrap();
    let dirty_cleanup = client.call(RequestBody::WorktreeScriptRun {
        cwd: repo.display().to_string(),
        worktree: wt.display().to_string(),
        kind: "cleanup".into(),
        workspace: None,
        tab: None,
    });
    assert!(
        matches!(
            dirty_cleanup,
            ResponseBody::Error {
                code: ErrorCode::InvalidState,
                ..
            }
        ),
        "cleanup must refuse dirty worktree: {dirty_cleanup:?}"
    );
    assert!(wt.join("dirty.txt").exists());
    assert!(!cleanup_marker.exists());

    // Remove dirty file -> clean worktree at main HEAD -> cleanup runs and removes worktree!
    fs::remove_file(wt.join("dirty.txt")).unwrap();
    let clean_resp = client.call(RequestBody::WorktreeScriptRun {
        cwd: repo.display().to_string(),
        worktree: wt.display().to_string(),
        kind: "cleanup".into(),
        workspace: None,
        tab: None,
    });
    match clean_resp {
        ResponseBody::WorktreeScriptResult {
            exit_code,
            worktree_removed,
            ..
        } => {
            assert_eq!(exit_code, Some(0));
            assert!(worktree_removed);
        }
        other => panic!("unexpected clean cleanup result: {other:?}"),
    }
    assert!(cleanup_marker.exists());
    assert!(
        !wt.exists(),
        "clean worktree should be removed after cleanup"
    );

    drop(client);
    drop(daemon);

    // 6. Memory admission check: a governor denying admission MUST prevent worktree scripts from running.
    let runtime_deny = root.join("runtime-deny");
    fs::create_dir_all(&runtime_deny).unwrap();
    fs::set_permissions(&runtime_deny, fs::Permissions::from_mode(0o700)).unwrap();
    let (wt2, _branch2) = maybe_create_git_worktree(&repo, "p70-deny")
        .unwrap()
        .unwrap();
    let deny_daemon =
        TestDaemon::start(runtime_deny.clone(), bin.clone(), Box::new(DenyAllGovernor));
    let mut deny_client = Client::connect(&runtime_deny);
    assert!(matches!(
        deny_client.call(RequestBody::WorktreeScriptApprove {
            cwd: repo.display().to_string(),
            kind: "setup".into(),
            fingerprint: None,
        }),
        ResponseBody::WorktreeScriptApproved { .. }
    ));
    let admitted_resp = deny_client.call(RequestBody::WorktreeScriptRun {
        cwd: repo.display().to_string(),
        worktree: wt2.display().to_string(),
        kind: "setup".into(),
        workspace: None,
        tab: None,
    });
    assert!(
        matches!(
            admitted_resp,
            ResponseBody::Error {
                code: ErrorCode::ResourceDenied | ErrorCode::ResourceCapacity,
                ..
            }
        ),
        "memory admission must gate worktree script execution: {admitted_resp:?}"
    );
    assert!(wt2.exists());

    drop(deny_client);
    drop(deny_daemon);

    // 7. End-to-end `poimen spawn`: when setup fails, the agent MUST NOT start and the newly
    // created worktree MUST stay intact on disk for operator inspection.
    write_exec(&setup_script, failing_script);
    git(&repo, &["add", "scripts/setup.sh"]);
    git(
        &repo,
        &["commit", "-q", "-m", "make setup fail for spawn test"],
    );
    let runtime_spawn = root.join("runtime-spawn");
    let home_spawn = root.join("home-spawn");
    let cfg_spawn = root.join("cfg-spawn");
    let state_spawn = root.join("state-spawn");
    for d in [&runtime_spawn, &home_spawn, &cfg_spawn, &state_spawn] {
        fs::create_dir_all(d).unwrap();
        fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let spawn_daemon = TestDaemon::start(
        runtime_spawn.clone(),
        bin.clone(),
        Box::<CommunityGovernor>::default(),
    );
    let mut spawn_client = Client::connect(&runtime_spawn);
    assert!(matches!(
        spawn_client.call(RequestBody::WorktreeScriptApprove {
            cwd: repo.display().to_string(),
            kind: "setup".into(),
            fingerprint: None,
        }),
        ResponseBody::WorktreeScriptApproved { .. }
    ));

    let spawn_out = Command::new(&bin)
        .current_dir(&repo)
        .args([
            "--runtime-dir",
            &runtime_spawn.display().to_string(),
            "spawn",
            "coder",
            "--vendor",
            "simulator",
            "--name",
            "setup-fail-coder",
            "hello",
        ])
        .env("HOME", &home_spawn)
        .env("XDG_CONFIG_HOME", &cfg_spawn)
        .env("XDG_STATE_HOME", &state_spawn)
        .output()
        .expect("run poimen spawn");
    assert!(
        !spawn_out.status.success(),
        "spawn must fail when setup script exits non-zero: stdout={} stderr={}",
        String::from_utf8_lossy(&spawn_out.stdout),
        String::from_utf8_lossy(&spawn_out.stderr)
    );
    let kept_wt = root.join("_worktrees/poimen-setup-fail-coder");
    assert!(
        kept_wt.is_dir(),
        "failed setup must keep worktree intact at {} for inspection",
        kept_wt.display()
    );
    match spawn_client.call(RequestBody::ListAgents { workspace: None }) {
        ResponseBody::Agents { agents } => {
            assert!(
                !agents.iter().any(|a| a.name == "setup-fail-coder"),
                "agent must NOT be registered or started when setup fails: {agents:?}"
            );
        }
        other => panic!("unexpected list agents: {other:?}"),
    }

    drop(spawn_client);
    drop(spawn_daemon);
    let _ = fs::remove_dir_all(&root);
}
