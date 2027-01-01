use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{KeymapConfig, ThemeConfig, TuiConfig};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::StateInfo;
use poimen_tui::activity::AgentActivity;
use poimen_tui::commands::{PaletteCommand, parse_command};
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::git_changes::{
    ChangeSection, GitChangeItem, WorktreeChangesGroup, change_file, collect_worktree_changes,
    commit_worktree, flatten_change_items, load_file_diff,
};
use poimen_tui::layout::{
    HitAction, LayoutMetrics, OverlayMode, SessionSummary, ViewState, render_with_layout,
};
use poimen_tui::split::PaneLayout;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "poimen-tui-changes-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .current_dir(dir)
        .args(args)
        .status()
        .expect("run git");
    assert!(st.success(), "git {args:?} failed in {}", dir.display());
}

fn render_metrics(state: &ViewState, width: u16, height: u16) -> (LayoutMetrics, String) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut metrics = LayoutMetrics::default();
    terminal
        .draw(|f| {
            metrics = render_with_layout(f, state);
        })
        .unwrap();
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    (metrics, out)
}

/// The view reads Git through a real daemon, so these tests do too.
struct Daemon {
    root: PathBuf,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Daemon {
    fn start() -> Self {
        use poimen_protocol::{Request, RequestBody, Response, ResponseBody, read_frame};
        let root = temp_dir("daemon");
        let stop = Arc::new(AtomicBool::new(false));
        let cfg = poimen_daemon::Config {
            runtime_dir: root.join("run"),
            holder_program: "/bin/false".into(),
            holder_args: Vec::new(),
            owner_uid: poimen_daemon::current_uid().unwrap(),
        };
        let socket = poimen_daemon::socket_path(&cfg.runtime_dir);
        let flag = stop.clone();
        let thread = std::thread::spawn(move || poimen_daemon::serve_until(cfg, flag).unwrap());
        let end = Instant::now() + Duration::from_secs(5);
        let mut conn = loop {
            if let Ok(conn) = std::os::unix::net::UnixStream::connect(&socket) {
                break conn;
            }
            assert!(Instant::now() < end, "daemon did not start");
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut call = |id, body| {
            poimen_local::write_request(&mut conn, &Request { id, body }).unwrap();
            read_frame::<_, Response>(&mut conn).unwrap().body
        };
        call(1, RequestBody::Hello { versions: vec![1] });
        assert!(matches!(
            call(2, RequestBody::CreateWorkspace),
            ResponseBody::WorkspaceCreated { .. }
        ));
        Self {
            root,
            socket,
            stop,
            thread: Some(thread),
        }
    }
    fn collect(&self, dir: &Path) -> Vec<WorktreeChangesGroup> {
        collect_worktree_changes(&self.socket, "w1", dir).unwrap()
    }
    /// Act on a fresh status, as the view does after every change.
    fn change(&self, item: &GitChangeItem, stage: bool) -> Result<(), String> {
        let groups = self.collect(&item.worktree_path);
        change_file(&self.socket, "w1", &groups, item, stage)
    }
    fn load(&self, item: &GitChangeItem) -> Vec<String> {
        load_file_diff(&self.socket, "w1", item)
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.thread.take().unwrap().join();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn git_changes_groups_by_worktree_handles_binary_and_stages_unstages_commits() {
    let root = temp_dir("wt");
    let repo = root.join("demo-repo");
    let wt2 = root.join("demo-wt2");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("app.txt"), "hello\n").unwrap();

    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test User"]);
    git(&repo, &["add", "app.txt"]);
    git(&repo, &["commit", "-m", "initial"]);

    // Add a second linked worktree on branch `feat/wt`.
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/wt",
            wt2.to_str().unwrap(),
            "HEAD",
        ],
    );

    // Main worktree: unstaged modification + untracked text file + untracked binary file.
    fs::write(repo.join("app.txt"), "hello\nworld\n").unwrap();
    fs::write(repo.join("notes.md"), "# Notes\n").unwrap();
    fs::write(repo.join("blob.bin"), [0u8, 1, 2, 3, 255]).unwrap();

    // Linked worktree: staged new file.
    fs::write(wt2.join("worker.rs"), "fn main() {}\n").unwrap();
    git(&wt2, &["add", "worker.rs"]);

    let daemon = Daemon::start();
    let groups = daemon.collect(&repo);
    assert_eq!(groups.len(), 2, "expected main + linked worktree groups");
    let flat = flatten_change_items(&groups);
    assert!(flat.iter().any(|i| i.path == "app.txt"
        && i.section == ChangeSection::Unstaged
        && i.status_letter == 'M'));
    assert!(flat.iter().any(|i| i.path == "notes.md"
        && i.section == ChangeSection::Untracked
        && i.status_letter == 'U'));
    let bin_item = flat
        .iter()
        .find(|i| i.path == "blob.bin")
        .expect("binary untracked item");
    assert!(bin_item.binary);
    let bin_diff = daemon.load(bin_item);
    assert!(bin_diff[0].contains("Binary file"));

    let mod_item = flat
        .iter()
        .find(|i| i.path == "app.txt")
        .copied()
        .unwrap()
        .clone();
    let diff_lines = daemon.load(&mod_item);
    assert!(diff_lines.iter().any(|l| l.starts_with("+world")));

    // Stage -> Unstage -> Stage + Commit inside main worktree.
    daemon.change(&mod_item, true).unwrap();
    let after_stage = daemon.collect(&repo);
    assert!(
        flatten_change_items(&after_stage)
            .iter()
            .any(|i| i.path == "app.txt" && i.section == ChangeSection::Staged)
    );
    daemon.change(&mod_item, false).unwrap();
    daemon.change(&mod_item, true).unwrap();
    // The first view is outdated by now, so acting on it must be refused.
    let stale = change_file(&daemon.socket, "w1", &groups, &mod_item, false).unwrap_err();
    assert!(stale.contains("index changed"), "{stale}");
    let commit =
        |message| commit_worktree(&daemon.socket, "w1", &daemon.collect(&repo)[0], message);
    let summary = commit("update app.txt").unwrap();
    assert!(
        summary.starts_with("[main ") && summary.ends_with("] update app.txt"),
        "{summary}"
    );
    let nothing = commit("again").unwrap_err();
    assert!(
        nothing.contains("no changes added") || nothing.contains("nothing"),
        "{nothing}"
    );

    // Outside a repository the view stays empty. Without a daemon it says why.
    assert!(daemon.collect(&root).is_empty());
    assert!(collect_worktree_changes(&root.join("absent.sock"), "w1", &repo).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn parses_and_routes_diff_commit_and_tasks_shortcuts() {
    assert_eq!(
        parse_command(":diff").unwrap(),
        PaletteCommand::OpenChangesOverlay
    );
    assert_eq!(
        parse_command(":tasks").unwrap(),
        PaletteCommand::OpenTasksOverlay
    );
    assert_eq!(
        parse_command(":commit fix bug").unwrap(),
        PaletteCommand::GitCommit {
            message: "fix bug".into()
        }
    );

    let mut r = InputRouter::default();
    r.focus = FocusMode::Nav;
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE)),
        Action::OpenChangesOverlay
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE)),
        Action::OpenTasksOverlay
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        Action::LeaderChanged
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE)),
        Action::LeaderChanged
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
        Action::OpenChangesOverlay
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        Action::LeaderChanged
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE)),
        Action::OpenTasksOverlay
    );
}

#[test]
fn renders_changes_and_tasks_modals_with_clickable_regions_at_80x24_and_140x40() {
    let w1: WorkspaceId = "w1".parse().unwrap();
    let t1: TabId = "w1:t1".parse().unwrap();
    let s1 = SessionId::new(1);

    let mut state = ViewState {
        host_label: "apolo".into(),
        sessions: vec![SessionSummary {
            id: s1,
            state: StateInfo::Running,
            attached_clients: 1,
            child_pid: Some(1_234_567),
            workspace: Some(w1),
            tab: Some(t1),
            pane_id: Some("w1:p1".into()),
            memory_bytes: Some(24 * 1024 * 1024),
            agent_name: Some("coder-1".into()),
            agent_role: Some("coder".into()),
            agent_provider: Some("codex".into()),
            names: Default::default(),
            mark: None,
            activity: AgentActivity::Working,
        }],
        selected: 0,
        panes: PaneLayout::single(s1),
        focus: FocusMode::Nav,
        prefix_armed: false,
        sidebar_open: true,
        screens: BTreeMap::new(),
        status_message: None,
        ascii_only: false,
        tui: TuiConfig::default(),
        theme: ThemeConfig::default(),
        keymap: KeymapConfig::default(),
        active_workspace: Some(w1),
        active_tab: Some(t1),
        directory: Default::default(),
        agent_offset: None,
        tree_selected: 0,
        remote_tree: Default::default(),
        collapsed_workspaces: BTreeSet::new(),
        collapsed_tabs: BTreeSet::new(),
        unseen_attention: BTreeSet::new(),
        leader_seq: String::new(),
        command_input: String::new(),
        filter_input: String::new(),
        overlay: OverlayMode::Tasks,
        overlay_selected: 0,
        role_rows: Vec::new(),
        skill_rows: Vec::new(),
        read_only_panes: BTreeSet::new(),
        change_groups: vec![poimen_tui::git_changes::WorktreeChangesGroup {
            worktree: Default::default(),
            version: String::new(),
            repo_name: "poimen".into(),
            worktree_path: PathBuf::from("/tmp/poimen"),
            branch: "main".into(),
            detached_head: false,
            truncated: false,
            items: vec![poimen_tui::git_changes::GitChangeItem {
                worktree: Default::default(),
                worktree_path: PathBuf::from("/tmp/poimen"),
                repo_name: "poimen".into(),
                branch: "main".into(),
                path: "src/lib.rs".into(),
                renamed_from: None,
                status_letter: 'M',
                section: ChangeSection::Unstaged,
                binary: false,
            }],
        }],
        selected_diff_lines: vec!["@@ -1,1 +1,2 @@".into(), "+let ok = true;".into()],
        fleet: Default::default(),
        pending: Vec::new(),
        pending_confirm: None,
        network: Default::default(),
        plugins: Default::default(),
        remote: Default::default(),
        machine_rows: Vec::new(),
        work: Default::default(),
        catalog_lines: Vec::new(),
        catalog_pending: None,
        history: None,
        pattern_rows: Vec::new(),
    };

    for (w, h, ascii) in [(80, 24, true), (140, 40, false)] {
        state.ascii_only = ascii;
        state.overlay = OverlayMode::Tasks;
        let (mt, out_t) = render_metrics(&state, w, h);
        assert!(out_t.contains("Tasks / lowmem"), "tasks:\n{out_t}");
        assert!(out_t.contains("1234567"), "tasks:\n{out_t}");
        assert!(out_t.contains("[Focus] [Stop]"), "tasks:\n{out_t}");
        assert!(out_t.contains("@coder-1[coder]"), "tasks:\n{out_t}");
        assert!(
            mt.regions
                .iter()
                .any(|r| r.action == HitAction::FocusTaskSession(s1))
        );
        assert!(
            mt.regions
                .iter()
                .any(|r| r.action == HitAction::StopTaskSession(s1))
        );

        // A total that leaves a running terminal out says so; one that ended does not count.
        assert!(out_t.contains("RAM: 24.0 MiB —") || out_t.contains("RAM: 24.0 MiB -"));
        let mut partial = state.clone();
        partial.sessions.push(SessionSummary {
            id: SessionId::new(2),
            memory_bytes: None,
            ..state.sessions[0].clone()
        });
        partial.sessions.push(SessionSummary {
            id: SessionId::new(3),
            memory_bytes: None,
            state: StateInfo::Failed,
            ..state.sessions[0].clone()
        });
        let (_, out) = render_metrics(&partial, w, h);
        assert!(out.contains("RAM: 24.0 MiB + 1 unknown"), "tasks:\n{out}");
        partial.sessions[0].memory_bytes = None;
        let (_, out) = render_metrics(&partial, w, h);
        assert!(out.contains("RAM: unknown"), "tasks:\n{out}");

        state.overlay = OverlayMode::Changes;
        let (mc, out_c) = render_metrics(&state, w, h);
        assert!(out_c.contains("Git Changes (1)"), "changes:\n{out_c}");
        assert!(out_c.contains("src/lib.rs"), "changes:\n{out_c}");
        assert!(out_c.contains("+let ok = true;"), "changes:\n{out_c}");
        assert!(
            mc.regions
                .iter()
                .any(|r| r.action == HitAction::SelectChangeIndex(0))
        );
    }
    let mut group = state.change_groups[0].clone();
    let file = group.items[0].clone();
    state.change_groups[0].items.clear();
    group.items = (0..35)
        .map(|i| poimen_tui::git_changes::GitChangeItem {
            path: format!("file-{i}").into(),
            ..file.clone()
        })
        .collect();
    state.change_groups.push(group);
    state.overlay_selected = 34;
    let (metrics, screen) = render_metrics(&state, 80, 24);
    assert!(screen.contains("file-34"), "{screen}");
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::SelectChangeIndex(34))
    );
    state.overlay = OverlayMode::Tasks;
    for n in 2..=35 {
        state.sessions.push(SessionSummary {
            id: SessionId::new(n),
            ..state.sessions[0].clone()
        });
    }
    let (metrics, _) = render_metrics(&state, 80, 24);
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::StopTaskSession(SessionId::new(35)))
    );
    assert!(
        !metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::StopTaskSession(s1))
    );
}

#[test]
fn literal_names_survive_status_stage_and_unstage_before_the_first_commit() {
    let daemon = Daemon::start();
    let dir = temp_dir("literal");
    git(&dir, &["init", "-b", "main"]);
    for name in [
        "informe -> final",
        " café\tΔ \n ",
        "a[1].txt",
        "a1.txt",
        ":(glob)*",
        "--ours",
    ] {
        fs::write(dir.join(name), "one\n").unwrap();
    }
    let groups = daemon.collect(&dir);
    let entries = flatten_change_items(&groups);
    for name in [
        "informe -> final",
        " café\tΔ \n ",
        "a[1].txt",
        ":(glob)*",
        "--ours",
    ] {
        let item = entries
            .iter()
            .find(|i| i.path == name)
            .unwrap_or_else(|| panic!("missing {name:?}"));
        daemon.change(item, true).unwrap();
        let cached = Command::new("git")
            .current_dir(&dir)
            .args(["ls-files", "-z"])
            .output()
            .unwrap();
        assert_eq!(cached.stdout, format!("{name}\0").as_bytes());
        daemon.change(item, false).unwrap();
        let cached = Command::new("git")
            .current_dir(&dir)
            .args(["ls-files", "-z"])
            .output()
            .unwrap();
        assert!(cached.stdout.is_empty());
        assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), "one\n");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn preview_refuses_symlinks_and_replaced_parent_directories() {
    use std::os::unix::fs::symlink;
    let daemon = Daemon::start();
    let root = temp_dir("links");
    let dir = root.join("repo");
    fs::create_dir(&dir).unwrap();
    git(&dir, &["init", "-b", "main"]);
    fs::write(root.join("private"), "outside-worktree").unwrap();
    symlink("../private", dir.join("link")).unwrap();
    fs::create_dir(dir.join("nested")).unwrap();
    fs::write(dir.join("nested/private"), "inside").unwrap();
    let groups = daemon.collect(&dir);
    let entries = flatten_change_items(&groups);
    let direct = entries.iter().find(|i| i.path == "link").unwrap();
    assert!(!daemon.load(direct).join("").contains("outside-worktree"));
    let nested = entries.iter().find(|i| i.path == "nested/private").unwrap();
    fs::remove_dir_all(dir.join("nested")).unwrap();
    symlink("..", dir.join("nested")).unwrap();
    assert!(!daemon.load(nested).join("").contains("outside-worktree"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn single_long_line_preview_is_bounded_even_without_a_newline() {
    let daemon = Daemon::start();
    let dir = temp_dir("one-line");
    git(&dir, &["init", "-b", "main"]);
    fs::write(dir.join("huge"), vec![b'q'; 2 * 1024 * 1024]).unwrap();
    let groups = daemon.collect(&dir);
    let item = &groups[0].items[0];
    let diff = daemon.load(item).join("\n");
    assert!(diff.len() <= 66 * 1024, "{} bytes", diff.len());
    assert!(diff.contains("truncated"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rename_fields_keep_both_paths_and_do_not_consume_the_following_record() {
    let daemon = Daemon::start();
    let dir = temp_dir("rename");
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["config", "user.email", "test@example.com"]);
    git(&dir, &["config", "user.name", "Test User"]);
    git(&dir, &["config", "status.renames", "true"]);
    let old = "original -> antiguo";
    let new = "café -> final";
    fs::write(dir.join(old), "unchanged\n").unwrap();
    git(&dir, &["add", "--", old]);
    git(&dir, &["commit", "-m", "original"]);
    git(&dir, &["mv", "--", old, new]);
    fs::write(dir.join("z"), "extra").unwrap();
    let groups = daemon.collect(&dir);
    let entries = flatten_change_items(&groups);
    assert_eq!(entries.len(), 2);
    let renamed = entries.iter().find(|i| i.path == new).unwrap();
    assert_eq!(renamed.status_letter, 'R');
    assert_eq!(
        renamed.renamed_from.as_deref(),
        Some(std::ffi::OsStr::new(old))
    );
    assert!(entries.iter().any(|i| i.path == "z"));
    daemon.change(renamed, false).unwrap();
    git(&dir, &["diff", "--cached", "--quiet"]);
    assert_eq!(fs::read_to_string(dir.join(new)).unwrap(), "unchanged\n");
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(not(target_os = "macos"))] // Its file systems only accept names in UTF-8.
#[test]
fn git_diff_output_is_limited_before_buffering_and_non_utf8_names_stay_distinct() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let daemon = Daemon::start();
    let dir = temp_dir("raw");
    git(&dir, &["init", "-b", "main"]);
    let bad = OsStr::from_bytes(b"raw-\xff");
    fs::write(dir.join(bad), vec![b'a'; 512 * 1024]).unwrap();
    fs::write(dir.join("raw-�"), "different").unwrap();
    let entries = daemon.collect(&dir);
    let raw = entries[0].items.iter().find(|i| i.path == bad).unwrap();
    daemon.change(raw, true).unwrap();
    let groups = daemon.collect(&dir);
    let entries = flatten_change_items(&groups);
    let staged = entries
        .iter()
        .find(|i| i.path == bad && i.section == ChangeSection::Staged)
        .unwrap();
    assert!(
        entries
            .iter()
            .any(|i| i.path == "raw-�" && i.section == ChangeSection::Untracked)
    );
    let diff = daemon.load(staged).join("\n");
    assert!(diff.contains("truncated") && diff.len() < 66 * 1024);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn untracked_prefix_does_not_scan_a_sparse_file_or_a_changed_symlink() {
    use std::os::unix::fs::symlink;
    let daemon = Daemon::start();
    let dir = temp_dir("sparse");
    git(&dir, &["init", "-b", "main"]);
    let file = dir.join("huge");
    fs::write(&file, vec![b'p'; 65536]).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(4u64 << 30)
        .unwrap();
    let groups = daemon.collect(&dir);
    let item = &groups[0].items[0];
    assert!(!item.binary);
    let lines = daemon.load(item);
    assert!(lines[0].contains("truncated"));
    assert_eq!(lines.last().unwrap().len(), 65537);
    fs::remove_file(&file).unwrap();
    symlink("/dev/null", &file).unwrap();
    assert!(daemon.load(item)[0].contains("cannot read"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn preview_requires_a_relative_regular_file() {
    use poimen_local::open_regular_beneath;
    use std::os::unix::net::UnixListener;
    let root = temp_dir("special");
    let file = root.join("file");
    fs::write(&file, "text").unwrap();
    let _socket = UnixListener::bind(root.join("socket")).unwrap();
    assert!(open_regular_beneath(&root, Path::new("file")).is_ok());
    assert!(open_regular_beneath(&root, &file).is_err());
    assert!(open_regular_beneath(&root, Path::new("../file")).is_err());
    assert!(open_regular_beneath(&root, Path::new("socket")).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn long_status_is_marked_partial() {
    let daemon = Daemon::start();
    let dir = temp_dir("long-status");
    git(&dir, &["init", "-b", "main"]);
    for i in 0..4097 {
        fs::write(dir.join(i.to_string()), "").unwrap();
    }
    let groups = daemon.collect(&dir);
    assert_eq!(groups[0].items.len(), 4096);
    assert!(groups[0].truncated);
    fs::remove_dir_all(dir).unwrap();
}

/// Run the production library client and a real daemon in an isolated XDG home.
/// Setting the child's environment keeps other parallel tests and the user's library separate.
#[test]
fn task_pattern_override_history_through_the_daemon() {
    use poimen_config::{Config, patterns::PatternTier};
    use poimen_domain::topology::WorkspaceId;
    use poimen_tui::ops_studio::{OpsEffect, OpsStudio, OpsTab};
    use poimen_tui::patterns_studio::{PatternsStudio, StudioEffect};
    use std::os::unix::fs::DirBuilderExt;

    if std::env::var_os("POIMEN_TEST_STUDIO_CHILD").is_none() {
        let root = temp_dir("library");
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "task_pattern_override_history_through_the_daemon",
                "--nocapture",
            ])
            .env("POIMEN_TEST_STUDIO_CHILD", "1")
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_DATA_HOME", root.join("data"))
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(root);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let daemon = Daemon::start();
    let config = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
    let project = daemon.root.join("project");
    let user = config.join("poimen/patterns");
    for dir in [&project, &user] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .unwrap();
    }
    let source = include_str!("../../../tests/fixtures/flows/review.toml");
    fs::write(user.join("review.toml"), source).unwrap();
    let project_file = project.join(".poimen/patterns/review.toml");
    let workspace: WorkspaceId = "w1".parse().unwrap();
    let cfg = Config::default();
    let open = || {
        PatternsStudio::connected(
            &config,
            &project,
            &cfg,
            &daemon.socket,
            workspace.to_string(),
        )
        .unwrap()
    };
    let key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let mut ops = OpsStudio::open(OpsTab::Tasks, workspace, &config, &project, &cfg);
    use poimen_protocol::{RequestBody, ResponseBody, coordination::TaskAction};
    let mut client = poimen_sdk::PoimenClient::connect(&daemon.socket).unwrap();
    let mut backlog = |action| match client
        .call(RequestBody::Backlog {
            workspace,
            action: Box::new(action),
        })
        .unwrap()
    {
        ResponseBody::Backlog { data } => data,
        reply => panic!("unexpected backlog response {reply:?}"),
    };
    backlog(TaskAction::Create {
        title: "Review".into(),
        spec: String::new(),
        criteria: vec![],
        subtasks: vec![],
        thread_uids: vec![],
        pr_links: vec![],
    });
    let task_list = || TaskAction::List {
        state: None,
        include_archived: false,
    };
    ops.tasks = backlog(task_list())["tasks"].as_array().unwrap().clone();
    let OpsEffect::OpenPatterns { task, name } = ops.handle_key(key('P')) else {
        panic!("task shortcut")
    };
    let mut studio = open();
    studio.for_task(task, name.as_deref()).unwrap();
    studio.handle_key(key('/'));
    for c in "review".chars() {
        studio.handle_key(key(c));
    }
    studio.handle_key(enter);
    assert_eq!(studio.current_pattern().unwrap().tier, PatternTier::User);
    studio.handle_key(enter);
    assert_eq!(
        backlog(task_list())["tasks"][0]["selected_pattern"],
        "review"
    );
    studio.handle_key(key('w'));
    assert_eq!(studio.form.as_ref().unwrap().val(0), "project");
    assert!(
        matches!(studio.handle_key(enter), StudioEffect::PatternsChanged),
        "{}",
        studio.notice
    );
    assert_eq!(fs::read_to_string(&project_file).unwrap(), source);
    assert_eq!(
        fs::read_to_string(user.join("review.toml")).unwrap(),
        source
    );
    assert_eq!(studio.current_pattern().unwrap().tier, PatternTier::Project);

    studio.handle_key(key('D'));
    assert!(matches!(
        studio.handle_key(key('y')),
        StudioEffect::PatternsChanged
    ));
    assert!(!project_file.exists());
    assert_eq!(studio.current_pattern().unwrap().tier, PatternTier::User);
    drop(studio);
    let mut studio = open();
    studio.handle_key(key('R'));
    assert!(matches!(
        studio.handle_key(enter),
        StudioEffect::PatternsChanged
    ));
    assert_eq!(studio.current_pattern().unwrap().tier, PatternTier::Project);
    assert_eq!(fs::read_to_string(&project_file).unwrap(), source);
    studio.handle_key(key('n'));
    for ch in "review-restored".chars() {
        studio.handle_key(key(ch));
    }
    assert!(matches!(
        studio.handle_key(enter),
        StudioEffect::PatternsChanged
    ));
    assert!(project_file.with_file_name("review-restored.toml").exists());
    assert!(!project_file.exists());
    // Open an independent branch from a running graph, close the pane while
    // typing, and reattach using a new SDK connection.
    let pinned = studio.current_pattern().unwrap().flow.clone();
    let run = poimen_sdk::control::Uuid::now_v7().to_string();
    studio
        .edit_after_run(&run, "review-restored", &pinned)
        .unwrap();
    studio.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
    let moved = studio.current_pattern().unwrap().flow.clone();
    assert_ne!(moved, pinned);
    studio.handle_key(key('m'));
    studio.handle_key(key('i'));
    studio.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
    studio.paste_source("broken = [");
    studio.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(studio.handle_key(key('q')), StudioEffect::Close),
        "{}",
        studio.notice
    );
    drop(studio);
    let mut studio = open();
    studio
        .edit_after_run(&run, "review-restored", &pinned)
        .unwrap();
    assert_eq!(&moved, &studio.current_pattern().unwrap().flow);
    assert!(
        studio
            .draft
            .as_ref()
            .unwrap()
            .source()
            .ends_with("broken = [")
    );
    assert!(studio.draft.as_ref().unwrap().error().is_some());
    assert_eq!(studio.future_run.as_deref(), Some(run.as_str()));
    let mut author = open();
    author.reload_patterns(Some("review-restored")).unwrap();
    assert!(!author.dirty);
    assert_eq!(author.current_pattern().unwrap().flow, pinned);
    fs::write(
        project_file.with_file_name("bound-team.toml"),
        include_str!("../../../tests/fixtures/flows/bound-team.toml"),
    )
    .unwrap();
    author.reload_patterns(Some("bound-team")).unwrap();
    author.handle_key(key('r'));
    author.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    for ch in "Review the task".chars() {
        author.handle_key(key(ch));
    }
    let StudioEffect::RunEventPattern {
        pattern_name,
        flow,
        goal,
        task_uid,
    } = author.handle_key(enter)
    else {
        panic!("run form should request a launch review")
    };
    let error = author
        .prepare_launch(
            &daemon.socket,
            workspace,
            &pattern_name,
            &flow,
            goal,
            task_uid,
        )
        .unwrap_err();
    assert!(error.contains("host_unauthorized"), "{error}");

    // A cached gallery must notice edits made while the overlay is closed.
    let directory = project_file.parent().unwrap();
    for n in 0..57 {
        fs::write(directory.join(format!("paged-{n:02}.toml")), source).unwrap();
    }
    let mut gallery = open();
    gallery.for_task(None, Some("paged-56")).unwrap();
    assert_eq!(gallery.current_pattern().unwrap().name, "paged-56");
    let page_filter = |s: &mut PatternsStudio, query: &str| {
        s.handle_key(key('/'));
        for c in query.chars() {
            s.handle_key(key(c));
        }
        s.handle_key(enter);
    };
    // Search starts at the first result even after jumping to a task on page two.
    gallery.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    page_filter(&mut gallery, "paged-");
    assert_eq!(gallery.current_pattern().unwrap().name, "paged-00");
    for n in 1..57 {
        gallery.handle_key(key('j'));
        assert_eq!(
            gallery.current_pattern().unwrap().name,
            format!("paged-{n:02}")
        );
    }
    for n in (46..56).rev() {
        gallery.handle_key(key('k'));
        assert_eq!(
            gallery.current_pattern().unwrap().name,
            format!("paged-{n:02}")
        );
    }
    let selected = gallery.current_pattern().unwrap().name.clone();
    let draft = gallery.draft.as_ref().unwrap().source().to_owned();
    page_filter(&mut gallery, &"x".repeat(257));
    assert!(gallery.form.as_ref().unwrap().error.is_some());
    assert_eq!(gallery.current_pattern().unwrap().name, selected);
    assert_eq!(gallery.draft.as_ref().unwrap().source(), draft);
    assert_eq!(gallery.filter, "paged-");
    drop(gallery);
    let file = directory.join("paged-56.toml");
    let external = include_str!("../../../tests/fixtures/flows/bound-team.toml").replace(
        "Review a plan, implement in a worktree, and verify the patch.",
        "externalneedle",
    );
    fs::write(&file, &external).unwrap();
    let mut gallery = open();
    page_filter(&mut gallery, "externalneedle");
    assert_eq!(gallery.current_pattern().unwrap().name, "paged-56");
    drop(gallery);
    // Same inode, length and directory mtime. Directory timestamps alone miss this.
    fs::write(&file, external.replace("externalneedle", "modifiedneedle")).unwrap();
    let mut gallery = open();
    page_filter(&mut gallery, "externalneedle");
    assert!(gallery.current_pattern().is_none());
    drop(gallery);
    let renamed = directory.join("renamed-external.toml");
    fs::rename(&file, &renamed).unwrap();
    let mut gallery = open();
    page_filter(&mut gallery, "modifiedneedle");
    assert_eq!(gallery.current_pattern().unwrap().name, "renamed-external");
    fs::remove_file(renamed).unwrap();
    let mut gallery = open();
    page_filter(&mut gallery, "modifiedneedle");
    assert!(gallery.current_pattern().is_none());

    assert!(
        poimen_sdk::PoimenClient::connect(&daemon.socket)
            .unwrap()
            .list_sessions()
            .unwrap()
            .is_empty()
    );
}
