use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{KeymapConfig, ThemeConfig, TuiConfig};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::StateInfo;
use poimen_tui::activity::AgentActivity;
use poimen_tui::commands::{PaletteCommand, parse_command};
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::git_changes::{
    ChangeSection, ChangesLoader, ChangesRequest, ChangesUpdate, ChangesView, GitChangeItem,
    WorktreeChangesGroup, change_file, collect_worktree_changes, collect_worktree_changes_since,
    commit_worktree, flatten_change_items, load_file_diff, next_hunk_line, prev_hunk_line,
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
            base_rev: None,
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
                base_rev: None,
            }],
        }],
        selected_diff_lines: vec!["@@ -1,1 +1,2 @@".into(), "+let ok = true;".into()],
        changes: Default::default(),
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
        selection: None,
        attention: Default::default(),
        sidebar: Default::default(),
        summary: Default::default(),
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

#[test]
fn base_rev_comparison_includes_committed_uncommitted_and_untracked_changes_and_rejects_bad_revs() {
    let root = temp_dir("base-rev");
    let repo = root.join("repo");
    let wt = root.join("attempt-1");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("lib.rs"), "line1\nline2\n").unwrap();

    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test User"]);
    git(&repo, &["add", "lib.rs"]);
    git(&repo, &["commit", "-m", "base"]);

    let base_rev = String::from_utf8(
        Command::new("git")
            .current_dir(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "fanout-1",
            wt.to_str().unwrap(),
            "HEAD",
        ],
    );

    // Agent modifies lib.rs and commits it — working tree is completely clean!
    fs::write(wt.join("lib.rs"), "line1\nline2\ncommitted_change\n").unwrap();
    git(&wt, &["add", "lib.rs"]);
    git(&wt, &["commit", "-m", "agent commit"]);

    let daemon = Daemon::start();
    // Normal status shows zero uncommitted changes in attempt-1.
    let plain = daemon.collect(&wt);
    assert!(
        flatten_change_items(&plain)
            .iter()
            .all(|i| i.worktree_path != wt),
        "attempt worktree should have no uncommitted changes"
    );

    // Comparing against base_rev surfaces the committed change and its diff!
    let since = collect_worktree_changes_since(&daemon.socket, "w1", &wt, Some(&base_rev)).unwrap();
    assert_eq!(since.len(), 1);
    assert_eq!(since[0].base_rev.as_deref(), Some(base_rev.as_str()));
    let flat = flatten_change_items(&since);
    assert_eq!(flat.len(), 1);
    assert_eq!(flat[0].path, "lib.rs");
    assert_eq!(flat[0].status_letter, 'M');
    let diff = daemon.load(flat[0]);
    assert!(
        diff.iter().any(|l| l.starts_with("+committed_change")),
        "expected committed change in diff:\n{}",
        diff.join("\n")
    );

    // Adding an uncommitted edit + untracked file accumulates on top of base_rev.
    fs::write(
        wt.join("lib.rs"),
        "line1\nline2\ncommitted_change\nuncommitted_change\n",
    )
    .unwrap();
    fs::write(wt.join("extra.rs"), "pub fn extra() {}\n").unwrap();
    let mixed = collect_worktree_changes_since(&daemon.socket, "w1", &wt, Some(&base_rev)).unwrap();
    let flat_mixed = flatten_change_items(&mixed);
    assert!(flat_mixed.iter().any(|i| i.path == "lib.rs"));
    assert!(
        flat_mixed
            .iter()
            .any(|i| i.path == "extra.rs" && i.section == ChangeSection::Untracked)
    );
    let lib_item = flat_mixed.iter().find(|i| i.path == "lib.rs").unwrap();
    let mixed_diff = daemon.load(lib_item);
    assert!(
        mixed_diff
            .iter()
            .any(|l| l.starts_with("+committed_change"))
    );
    assert!(
        mixed_diff
            .iter()
            .any(|l| l.starts_with("+uncommitted_change"))
    );

    // Unsafe flag-like revisions are rejected.
    assert!(collect_worktree_changes_since(&daemon.socket, "w1", &wt, Some("--all")).is_err());
    assert!(collect_worktree_changes_since(&daemon.socket, "w1", &wt, Some("HEAD..main")).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn large_diff_exceeds_200_lines_and_supports_scroll_hunk_jumps_and_stale_cancellation() {
    let root = temp_dir("long-diff");
    git(&root, &["init", "-b", "main"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    git(&root, &["config", "user.name", "Test User"]);
    let before: String = (1..=320).map(|i| format!("old line {i}\n")).collect();
    let after: String = (1..=320).map(|i| format!("new line {i}\n")).collect();
    fs::write(root.join("big.txt"), before).unwrap();
    git(&root, &["add", "big.txt"]);
    git(&root, &["commit", "-m", "init"]);
    fs::write(root.join("big.txt"), after).unwrap();

    let daemon = Daemon::start();
    let groups = daemon.collect(&root);
    let item = &groups[0].items[0];
    let diff = daemon.load(item);
    assert!(
        diff.len() > 500,
        "expected full diff beyond 200-line cap, got {} lines",
        diff.len()
    );
    assert!(diff.iter().any(|l| l.contains("+new line 320")));

    // Verify hunk navigation helper.
    let sample = vec![
        "diff --git a/a b/a".into(),
        "@@ -1,2 +1,2 @@".into(),
        "+a".into(),
        "@@ -10,2 +10,2 @@".into(),
        "+b".into(),
    ];
    assert_eq!(next_hunk_line(&sample, 0), Some(1));
    assert_eq!(next_hunk_line(&sample, 1), Some(3));
    assert_eq!(next_hunk_line(&sample, 3), None);
    assert_eq!(prev_hunk_line(&sample, 4), Some(3));
    assert_eq!(prev_hunk_line(&sample, 3), Some(1));
    assert_eq!(prev_hunk_line(&sample, 1), None);

    // Verify stale generation cancellation in ChangesLoader.
    let mut loader = ChangesLoader::new();
    let mut view = ChangesView::default();
    let mut out_groups = Vec::new();
    let mut out_diff = Vec::new();
    let mut selected = 0;
    loader.request_list(
        ChangesRequest {
            socket: daemon.socket.clone(),
            workspace: "w1".into(),
            cwd: root.clone(),
            base_rev: None,
            worktree_focus: None,
            reset_selection: true,
        },
        &mut view,
    );
    // Cancel before applying a stale generation 1 update.
    loader.cancel_all();
    let stale = ChangesUpdate::List {
        generation: 1,
        worktree_focus: None,
        base_rev: None,
        reset_selection: true,
        result: Ok(groups.clone()),
    };
    let (changed, _, _, _) = loader.apply_update(
        stale,
        &mut out_groups,
        &mut out_diff,
        &mut selected,
        &mut view,
    );
    assert!(!changed && out_groups.is_empty());

    // Render scrolled diff in 80x24 and verify diff_rect + FocusChangesDiff hit region.
    let mut state = ViewState {
        host_label: "apolo".into(),
        sessions: Vec::new(),
        selected: 0,
        panes: PaneLayout::empty(),
        focus: FocusMode::Nav,
        prefix_armed: false,
        sidebar_open: false,
        screens: BTreeMap::new(),
        status_message: None,
        ascii_only: true,
        tui: TuiConfig::default(),
        theme: ThemeConfig::default(),
        keymap: KeymapConfig::default(),
        active_workspace: None,
        active_tab: None,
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
        overlay: OverlayMode::Changes,
        overlay_selected: 0,
        role_rows: Vec::new(),
        skill_rows: Vec::new(),
        read_only_panes: BTreeSet::new(),
        change_groups: groups,
        selected_diff_lines: diff,
        changes: ChangesView {
            diff_focused: true,
            diff_scroll: usize::MAX,
            loading: false,
            diff_loading: false,
            base_rev: Some("abcdef123456".into()),
        },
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
        selection: None,
        attention: Default::default(),
        sidebar: Default::default(),
        summary: Default::default(),
        pattern_rows: Vec::new(),
    };
    let (metrics, screen) = render_metrics(&state, 80, 24);
    assert!(metrics.diff_rect.is_some());
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::FocusChangesDiff)
    );
    assert!(screen.contains("vs abcdef1"), "{screen}");
    assert!(screen.contains("+new line 320"), "{screen}");
    state.changes.diff_scroll = 0;
    let (_, top_screen) = render_metrics(&state, 80, 24);
    assert!(!top_screen.contains("+new line 320"), "{top_screen}");

    let _ = fs::remove_dir_all(&root);
}
