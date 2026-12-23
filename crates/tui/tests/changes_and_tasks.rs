use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{KeymapConfig, ThemeConfig, TuiConfig};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::StateInfo;
use poimen_tui::activity::AgentActivity;
use poimen_tui::commands::{PaletteCommand, parse_command};
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::git_changes::{
    ChangeSection, collect_worktree_changes, commit_worktree, flatten_change_items, load_file_diff,
    stage_file, unstage_file,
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
use std::sync::atomic::{AtomicU64, Ordering};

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

    let groups = collect_worktree_changes(&repo);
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
    let bin_diff = load_file_diff(bin_item);
    assert!(bin_diff[0].contains("Binary file"));

    let mod_item = flat
        .iter()
        .find(|i| i.path == "app.txt")
        .copied()
        .unwrap()
        .clone();
    let diff_lines = load_file_diff(&mod_item);
    assert!(diff_lines.iter().any(|l| l.starts_with("+world")));

    // Stage -> Unstage -> Stage + Commit inside main worktree.
    stage_file(&mod_item).unwrap();
    let after_stage = collect_worktree_changes(&repo);
    assert!(
        flatten_change_items(&after_stage)
            .iter()
            .any(|i| i.path == "app.txt" && i.section == ChangeSection::Staged)
    );
    unstage_file(&mod_item).unwrap();
    stage_file(&mod_item).unwrap();
    let summary = commit_worktree(&repo, "update app.txt").unwrap();
    assert!(!summary.is_empty());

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
            repo_name: "poimen".into(),
            worktree_path: PathBuf::from("/tmp/poimen"),
            branch: "main".into(),
            detached_head: false,
            truncated: false,
            items: vec![poimen_tui::git_changes::GitChangeItem {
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
        machine_rows: Vec::new(),
        work: Default::default(),
        catalog_lines: Vec::new(),
        catalog_pending: None,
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
    let groups = collect_worktree_changes(&dir);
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
        stage_file(item).unwrap();
        let cached = Command::new("git")
            .current_dir(&dir)
            .args(["ls-files", "-z"])
            .output()
            .unwrap();
        assert_eq!(cached.stdout, format!("{name}\0").as_bytes());
        unstage_file(item).unwrap();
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
    let root = temp_dir("links");
    let dir = root.join("repo");
    fs::create_dir(&dir).unwrap();
    git(&dir, &["init", "-b", "main"]);
    fs::write(root.join("private"), "outside-worktree").unwrap();
    symlink("../private", dir.join("link")).unwrap();
    fs::create_dir(dir.join("nested")).unwrap();
    fs::write(dir.join("nested/private"), "inside").unwrap();
    let groups = collect_worktree_changes(&dir);
    let entries = flatten_change_items(&groups);
    let direct = entries.iter().find(|i| i.path == "link").unwrap();
    assert!(!load_file_diff(direct).join("").contains("outside-worktree"));
    let nested = entries.iter().find(|i| i.path == "nested/private").unwrap();
    fs::remove_dir_all(dir.join("nested")).unwrap();
    symlink("..", dir.join("nested")).unwrap();
    assert!(!load_file_diff(nested).join("").contains("outside-worktree"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn single_long_line_preview_is_bounded_even_without_a_newline() {
    let dir = temp_dir("one-line");
    git(&dir, &["init", "-b", "main"]);
    fs::write(dir.join("huge"), vec![b'q'; 2 * 1024 * 1024]).unwrap();
    let groups = collect_worktree_changes(&dir);
    let item = &groups[0].items[0];
    let diff = load_file_diff(item).join("\n");
    assert!(diff.len() <= 66 * 1024, "{} bytes", diff.len());
    assert!(diff.contains("truncated"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rename_fields_keep_both_paths_and_do_not_consume_the_following_record() {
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
    let groups = collect_worktree_changes(&dir);
    let entries = flatten_change_items(&groups);
    assert_eq!(entries.len(), 2);
    let renamed = entries.iter().find(|i| i.path == new).unwrap();
    assert_eq!(renamed.status_letter, 'R');
    assert_eq!(
        renamed.renamed_from.as_deref(),
        Some(std::ffi::OsStr::new(old))
    );
    assert!(entries.iter().any(|i| i.path == "z"));
    unstage_file(renamed).unwrap();
    git(&dir, &["diff", "--cached", "--quiet"]);
    assert_eq!(fs::read_to_string(dir.join(new)).unwrap(), "unchanged\n");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn git_diff_output_is_limited_before_buffering_and_non_utf8_names_stay_distinct() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let dir = temp_dir("raw");
    git(&dir, &["init", "-b", "main"]);
    let bad = OsStr::from_bytes(b"raw-\xff");
    fs::write(dir.join(bad), vec![b'a'; 512 * 1024]).unwrap();
    fs::write(dir.join("raw-�"), "different").unwrap();
    let entries = collect_worktree_changes(&dir);
    let raw = entries[0].items.iter().find(|i| i.path == bad).unwrap();
    stage_file(raw).unwrap();
    let groups = collect_worktree_changes(&dir);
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
    let diff = load_file_diff(staged).join("\n");
    assert!(diff.contains("truncated") && diff.len() < 66 * 1024);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn untracked_prefix_does_not_scan_a_sparse_file_or_a_changed_symlink() {
    use std::os::unix::fs::symlink;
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
    let groups = collect_worktree_changes(&dir);
    let item = &groups[0].items[0];
    assert!(!item.binary);
    let lines = load_file_diff(item);
    assert!(lines[0].contains("truncated"));
    assert_eq!(lines.last().unwrap().len(), 65537);
    fs::remove_file(&file).unwrap();
    symlink("/dev/null", &file).unwrap();
    assert!(load_file_diff(item)[0].contains("cannot read"));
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
    let dir = temp_dir("long-status");
    git(&dir, &["init", "-b", "main"]);
    for i in 0..4097 {
        fs::write(dir.join(i.to_string()), "").unwrap();
    }
    let groups = collect_worktree_changes(&dir);
    assert_eq!(groups[0].items.len(), 4096);
    assert!(groups[0].truncated);
    fs::remove_dir_all(dir).unwrap();
}
