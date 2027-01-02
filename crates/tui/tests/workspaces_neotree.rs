use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{KeymapConfig, ThemeConfig, TuiConfig};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::holder::{ScreenColor, ScreenRow, ScreenRun, ScreenSnapshot};
use poimen_protocol::{ExitInfo, StateInfo};
use poimen_tui::activity::{ActivityTracker, AgentActivity, looks_blocked_prompt};
use poimen_tui::commands::{PaletteCommand, parse_command};
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::layout::{HitAction, LayoutMetrics, SessionSummary, ViewState, render_with_layout};
use poimen_tui::split::PaneLayout;
use poimen_tui::workspace_tree::{TreeRow, build_agents_panel};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn snap(line: &str, offset: u64) -> ScreenSnapshot {
    ScreenSnapshot {
        seq: 1,
        output_offset: offset,
        rows: 10,
        cols: 40,
        cursor_row: 0,
        cursor_col: 0,
        cursor_visible: true,
        alt_screen: false,
        mouse_reporting: false,
        mouse_sgr: false,
        lines: vec![ScreenRow {
            runs: vec![ScreenRun {
                text: line.to_string(),
                fg: ScreenColor::Default,
                bg: ScreenColor::Default,
                flags: 0,
            }],
        }],
    }
}

fn multi_workspace_state() -> (ViewState, WorkspaceId, WorkspaceId, TabId, TabId, TabId) {
    let w1 = WorkspaceId::new(1);
    let w2 = WorkspaceId::new(2);
    let t1 = TabId::new(w1, 1);
    let t2 = TabId::new(w1, 2);
    let t3 = TabId::new(w2, 3);

    let s1 = SessionId::new(1);
    let s2 = SessionId::new(2);
    let s3 = SessionId::new(3);

    let mut screens = BTreeMap::new();
    screens.insert(s1, snap("lead running...", 120));
    screens.insert(s2, snap("Approve command? [y/N]", 240));
    screens.insert(s3, snap("$ ", 50));

    let mut unseen = BTreeSet::new();
    unseen.insert(s2);

    let state = ViewState {
        host_label: "apolo".to_string(),
        sessions: vec![
            SessionSummary {
                id: s1,
                state: StateInfo::Running,
                attached_clients: 1,
                child_pid: Some(1001),
                workspace: Some(w1),
                tab: Some(t1),
                pane_id: Some("w1:p1".to_string()),
                memory_bytes: Some(16 * 1024 * 1024),
                agent_name: Some("lead".to_string()),
                agent_role: Some("brain".to_string()),
                agent_provider: Some("claude".to_string()),
                names: Default::default(),
                mark: None,
                activity: AgentActivity::Working,
            },
            SessionSummary {
                id: s2,
                state: StateInfo::Running,
                attached_clients: 0,
                child_pid: Some(1002),
                workspace: Some(w1),
                tab: Some(t2),
                pane_id: Some("w1:p2".to_string()),
                memory_bytes: Some(24 * 1024 * 1024),
                agent_name: Some("worker-1".to_string()),
                agent_role: Some("coder".to_string()),
                agent_provider: Some("codex".to_string()),
                names: Default::default(),
                mark: None,
                activity: AgentActivity::Waiting,
            },
            SessionSummary {
                id: s3,
                state: StateInfo::Running,
                attached_clients: 0,
                child_pid: Some(1003),
                workspace: Some(w2),
                tab: Some(t3),
                pane_id: Some("w2:p3".to_string()),
                memory_bytes: Some(10 * 1024 * 1024),
                agent_name: Some("reviewer".to_string()),
                agent_role: Some("reviewer".to_string()),
                agent_provider: None,
                names: Default::default(),
                mark: None,
                activity: AgentActivity::Ongoing,
            },
        ],
        selected: 0,
        panes: PaneLayout::single(s1),
        focus: FocusMode::Nav,
        prefix_armed: false,
        sidebar_open: true,
        screens,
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
        unseen_attention: unseen,
        leader_seq: String::new(),
        command_input: String::new(),
        filter_input: String::new(),
        overlay: Default::default(),
        overlay_selected: 0,
        role_rows: Vec::new(),
        skill_rows: Vec::new(),
        read_only_panes: Default::default(),
        change_groups: Vec::new(),
        selected_diff_lines: Vec::new(),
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
    (state, w1, w2, t1, t2, t3)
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
fn renders_clickable_tab_bar_neotree_workspaces_and_herdr_agents_panel() {
    let (mut state, w1, _w2, t1, t2, _t3) = multi_workspace_state();
    let (metrics, rendered) = render_metrics(&state, 140, 36);

    // Tab bar for active workspace w1 shows both tabs plus [+Tab] and [+WS].
    assert!(rendered.contains("[w1]"), "{rendered}");
    assert!(rendered.contains("1:t1:lead*"), "{rendered}");
    assert!(rendered.contains("2:t2:worker-1!"), "{rendered}");
    assert!(rendered.contains("[+Tab]"), "{rendered}");
    assert!(rendered.contains("[+WS]"), "{rendered}");
    assert!(rendered.contains("Workspaces"), "{rendered}");
    assert!(rendered.contains("Agents (2/3)"), "{rendered}");
    assert!(rendered.contains("!1"), "{rendered}");

    // Clicking tab 2 in the top tab bar selects tab t2; clicking its close glyph `×` closes t2.
    let tab2_region = metrics
        .regions
        .iter()
        .find(|r| r.action == HitAction::SelectTab(t2) && r.rect.y == 1)
        .expect("tab 2 hit region on row 1");
    assert_eq!(
        metrics.hit_test(tab2_region.rect.x + 1, tab2_region.rect.y),
        Some(HitAction::SelectTab(t2))
    );
    let close_t2_region = metrics
        .regions
        .iter()
        .find(|r| r.action == HitAction::CloseTab(t2) && r.rect.y == 1)
        .expect("tab 2 close button hit region on row 1");
    assert_eq!(
        metrics.hit_test(close_t2_region.rect.x, close_t2_region.rect.y),
        Some(HitAction::CloseTab(t2))
    );
    assert!(rendered.contains('×'), "unicode tab close glyph expected");

    // Clicking `[×]` on the active pane top-right border hits ClosePane(s1) without blocking FocusPane.
    let close_p1_region = metrics
        .regions
        .iter()
        .find(|r| r.action == HitAction::ClosePane(SessionId::new(1)))
        .expect("pane close button hit region");
    assert_eq!(
        metrics.hit_test(close_p1_region.rect.x + 1, close_p1_region.rect.y),
        Some(HitAction::ClosePane(SessionId::new(1)))
    );
    let p1_inner = metrics.pane_inner_rect(SessionId::new(1)).unwrap();
    assert_eq!(
        metrics.hit_test(p1_inner.x + 1, p1_inner.y + 1),
        Some(HitAction::FocusPane(SessionId::new(1)))
    );

    // ASCII mode uses `x` and `[x]` cleanly.
    state.ascii_only = true;
    let (ascii_metrics, ascii_rendered) = render_metrics(&state, 140, 36);
    assert!(ascii_rendered.contains("[x]"));
    assert!(
        ascii_metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::CloseTab(t2))
    );
    state.ascii_only = false;

    // Clicking [+Tab] and [+WS] hit NewTab and NewWorkspace.
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::NewTab && r.rect.y == 1)
    );
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::NewWorkspace && r.rect.y == 1)
    );

    // Clicking workspace row w1 toggles collapse; clicking agent row focuses that agent.
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::ToggleWorkspace(w1))
    );
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::FocusAgent(SessionId::new(2)))
    );
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::JumpNextAttention)
    );

    // Agents panel sorts Waiting before Working before Ongoing.
    let panel = build_agents_panel(
        &state.sessions,
        Some(SessionId::new(1)),
        &state.unseen_attention,
    );
    assert_eq!(panel[0].display_name, "worker-1");
    assert_eq!(panel[0].activity, AgentActivity::Waiting);
    assert_eq!(panel[1].display_name, "lead");
    assert_eq!(panel[1].activity, AgentActivity::Working);
    assert_eq!(panel[2].display_name, "reviewer");
    assert_eq!(panel[2].activity, AgentActivity::Ongoing);

    // Collapsing workspace w1 hides its child tabs t1/t2 from the Neo-tree rows.
    state.collapsed_workspaces.insert(w1);
    let collapsed_rows = state.tree_rows();
    assert!(
        !collapsed_rows
            .iter()
            .any(|r| matches!(r, TreeRow::Tab { id, .. } if *id == t1))
    );

    // Filter `/` narrows tree rows to matching agent/workspace even when collapsed.
    state.filter_input = "worker".to_string();
    let filtered = state.tree_rows();
    assert!(
        filtered
            .iter()
            .any(|r| matches!(r, TreeRow::Pane { agent_name: Some(n), .. } if n == "worker-1"))
    );
    assert!(
        !filtered
            .iter()
            .any(|r| matches!(r, TreeRow::Pane { agent_name: Some(n), .. } if n == "reviewer"))
    );
}

#[test]
fn lazyvim_leader_neotree_keys_and_command_palette_work_cleanly() {
    let mut router = InputRouter::default();

    // Ctrl-b e opens Neo-tree sidebar (NAV).
    router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert_eq!(
        router.handle_key(key(KeyCode::Char('e'), KeyModifiers::NONE)),
        Action::FocusNav
    );
    assert_eq!(router.focus, FocusMode::Nav);

    // Neo-tree navigation keys: h collapse, l expand/focus, a add, W new workspace, H/L tabs, 2 tab index.
    assert_eq!(
        router.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE)),
        Action::TreeCollapse
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('l'), KeyModifiers::NONE)),
        Action::TreeExpandOrFocus
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE)),
        Action::TreeAdd
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('W'), KeyModifiers::SHIFT)),
        Action::NewWorkspace
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('L'), KeyModifiers::SHIFT)),
        Action::NextTab
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE)),
        Action::SelectTabIndex(1)
    );

    // LazyVim <Space> leader chords in NAV mode.
    assert_eq!(
        router.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE)),
        Action::LeaderChanged
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('t'), KeyModifiers::NONE)),
        Action::LeaderChanged
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('n'), KeyModifiers::NONE)),
        Action::NewTab
    );

    router.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    router.handle_key(key(KeyCode::Char('w'), KeyModifiers::NONE));
    assert_eq!(
        router.handle_key(key(KeyCode::Char('v'), KeyModifiers::NONE)),
        Action::SplitVertical
    );
    assert_eq!(router.focus, FocusMode::Pty);

    // Ctrl-b : opens LazyVim command palette and submits `:agent worker-2 cargo test`.
    router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert_eq!(
        router.handle_key(key(KeyCode::Char(':'), KeyModifiers::NONE)),
        Action::OpenCommandPalette
    );
    for ch in "agent worker-2 cargo test".chars() {
        router.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let submitted = router.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        submitted,
        Action::SubmitCommand("agent worker-2 cargo test".to_string())
    );
    assert_eq!(router.focus, FocusMode::Pty);

    // Verify command parser coverage.
    assert_eq!(
        parse_command("agent worker-2 cargo test").unwrap(),
        PaletteCommand::StartAgent {
            name: "worker-2".to_string(),
            program: Some("cargo".to_string()),
            args: vec!["test".to_string()],
        }
    );
    assert_eq!(
        parse_command("ws new").unwrap(),
        PaletteCommand::NewWorkspace
    );
    assert_eq!(parse_command("tabnew").unwrap(), PaletteCommand::NewTab);
    assert_eq!(parse_command("vs").unwrap(), PaletteCommand::SplitVertical);
    assert_eq!(
        parse_command("sp").unwrap(),
        PaletteCommand::SplitHorizontal
    );
    assert_eq!(
        parse_command("nb").unwrap(),
        PaletteCommand::JumpNextAttention
    );
    assert_eq!(parse_command("q").unwrap(), PaletteCommand::Detach);
    assert!(parse_command("bogus").is_err());
}

#[test]
fn activity_tracker_detects_working_blocked_and_unseen_attention() {
    let mut tracker = ActivityTracker::default();
    let s1 = SessionId::new(1);
    let t0 = Instant::now();

    let sc1 = snap("$ ", 10);
    assert_eq!(
        tracker.observe(s1, &StateInfo::Running, Some(&sc1), false, false, t0),
        AgentActivity::Ongoing
    );

    // Output offset increases -> Working.
    let sc2 = snap("compiling...", 250);
    assert_eq!(
        tracker.observe(
            s1,
            &StateInfo::Running,
            Some(&sc2),
            false,
            false,
            t0 + Duration::from_millis(500),
        ),
        AgentActivity::Working
    );

    // Approval prompt detected -> Waiting + unseen attention badge.
    let sc3 = snap("Do you want to proceed? [y/N]", 300);
    assert!(looks_blocked_prompt(&sc3));
    assert_eq!(
        tracker.observe(
            s1,
            &StateInfo::Running,
            Some(&sc3),
            false,
            false,
            t0 + Duration::from_secs(1),
        ),
        AgentActivity::Waiting
    );
    assert_eq!(tracker.unseen_count(), 1);
    assert_eq!(tracker.next_attention_session(None), Some(s1));

    // Focusing the waiting session clears its unseen badge.
    tracker.mark_seen(s1);
    assert_eq!(tracker.unseen_count(), 0);
}

#[test]
fn approval_never_reads_done_and_missing_evidence_reads_unknown() {
    let mut tracker = ActivityTracker::default();
    let t0 = Instant::now();
    let ask = snap("Allow once  Allow always  Deny", 40);

    // Running with nothing to look at: no guess.
    let s1 = SessionId::new(1);
    assert_eq!(
        tracker.observe(s1, &StateInfo::Running, None, false, false, t0),
        AgentActivity::UnknownStale
    );
    assert!(!AgentActivity::UnknownStale.needs_attention());
    assert_eq!(tracker.unseen_count(), 0);
    // A pending wait is evidence even without a screen.
    assert_eq!(
        tracker.observe(s1, &StateInfo::Running, None, true, false, t0),
        AgentActivity::Waiting
    );

    // A live approval prompt is waiting, and a clean exit with it still on screen is not done.
    let s2 = SessionId::new(2);
    assert_eq!(
        tracker.observe(s2, &StateInfo::Running, Some(&ask), false, false, t0),
        AgentActivity::Waiting
    );
    let exited = StateInfo::Exited {
        status: ExitInfo::Code(0),
    };
    assert_eq!(
        tracker.observe(s2, &exited, Some(&ask), false, false, t0),
        AgentActivity::Error
    );
    assert_eq!(
        tracker.observe(
            s2,
            &exited,
            Some(&snap("all tests passed", 90)),
            false,
            false,
            t0
        ),
        AgentActivity::Done
    );

    // An agent suspended with Ctrl+Z leaves the shell quiet: ongoing, never done.
    let s3 = SessionId::new(3);
    let suspended = snap("zsh: suspended  claude", 70);
    tracker.observe(s3, &StateInfo::Running, Some(&suspended), false, false, t0);
    assert_eq!(
        tracker.observe(
            s3,
            &StateInfo::Running,
            Some(&suspended),
            false,
            false,
            t0 + Duration::from_secs(10),
        ),
        AgentActivity::Ongoing
    );
}

#[test]
fn background_holder_activity_and_canonical_8_states_work_without_visible_screen() {
    use poimen_protocol::SessionActivity;
    let mut tracker = ActivityTracker::default();
    let t0 = Instant::now();
    let bg = SessionId::new(42);

    // A session in another tab (screen = None) reporting Waiting via holder/daemon triggers
    // canonical Waiting state and unseen attention without switching tabs.
    assert_eq!(
        tracker.observe_with_reported(
            bg,
            &StateInfo::Running,
            None,
            Some(SessionActivity::Waiting),
            false,
            false,
            t0,
        ),
        AgentActivity::Waiting
    );
    assert!(tracker.unseen_sessions().contains(&bg));
    assert_eq!(tracker.take_entered(), vec![bg]);

    // Queued while starting preserves Queued.
    let q = SessionId::new(43);
    assert_eq!(
        tracker.observe_with_reported(
            q,
            &StateInfo::Starting,
            None,
            Some(SessionActivity::Queued),
            false,
            false,
            t0,
        ),
        AgentActivity::Queued
    );

    // Settled reported from background stays Settled and raises no attention.
    let settled = SessionId::new(44);
    assert_eq!(
        tracker.observe_with_reported(
            settled,
            &StateInfo::Running,
            None,
            Some(SessionActivity::Settled),
            false,
            false,
            t0,
        ),
        AgentActivity::Settled
    );
    assert!(!AgentActivity::Settled.needs_attention());

    // Clock/spinner redraw on a quiet screen (offset changes, content fingerprint unchanged)
    // must NOT flip Ongoing to Working.
    let clock_sid = SessionId::new(45);
    let sc_a = snap("opencode > ready  14:32:01 ⠋", 100);
    assert_eq!(
        tracker.observe(
            clock_sid,
            &StateInfo::Running,
            Some(&sc_a),
            false,
            false,
            t0
        ),
        AgentActivity::Ongoing
    );
    let sc_b = snap("opencode > ready  14:32:02 ⠙", 140);
    assert_eq!(
        tracker.observe(
            clock_sid,
            &StateInfo::Running,
            Some(&sc_b),
            false,
            false,
            t0 + Duration::from_secs(10),
        ),
        AgentActivity::Ongoing
    );

    // All 8 canonical labels match contract 00 §3 verbatim.
    assert_eq!(AgentActivity::Working.label(), "working");
    assert_eq!(AgentActivity::Queued.label(), "queued");
    assert_eq!(AgentActivity::Waiting.label(), "waiting");
    assert_eq!(AgentActivity::Done.label(), "done");
    assert_eq!(AgentActivity::Settled.label(), "settled");
    assert_eq!(AgentActivity::Ongoing.label(), "ongoing");
    assert_eq!(AgentActivity::Error.label(), "error");
    assert_eq!(AgentActivity::UnknownStale.label(), "unknown_stale");
}

#[test]
fn rename_command_parses_and_names_show_in_tree_tab_bar_and_80_columns() {
    use poimen_tui::commands::RenameLevel;
    assert_eq!(
        parse_command(":rename ws API server"),
        Ok(PaletteCommand::Rename {
            level: RenameLevel::Workspace,
            name: Some("API server".into())
        })
    );
    assert_eq!(
        parse_command("rename build"),
        Ok(PaletteCommand::Rename {
            level: RenameLevel::Pane,
            name: Some("build".into())
        })
    );
    assert_eq!(
        parse_command("rename tab"),
        Ok(PaletteCommand::Rename {
            level: RenameLevel::Tab,
            name: None
        })
    );

    let (mut state, w1, _w2, t1, _t2, _t3) = multi_workspace_state();
    for s in state
        .sessions
        .iter_mut()
        .filter(|s| s.workspace == Some(w1))
    {
        s.names.workspace = Some("api".into());
        if s.tab == Some(t1) {
            s.names.tab = Some("build".into());
        }
    }
    let (_, text) = render_metrics(&state, 80, 24);
    assert!(text.contains("api w1"), "workspace name next to its id");
    assert!(text.contains("build"), "tab name in the bar or tree");
    let rows = poimen_tui::workspace_tree::build_workspace_tree(
        &state.sessions,
        state.active_tab,
        None,
        &BTreeSet::new(),
        &BTreeSet::new(),
        "",
    );
    assert!(rows.iter().any(
        |r| matches!(r, TreeRow::Workspace { id, name: Some(n), .. } if *id == w1 && n == "api")
    ));
}

#[test]
fn terminals_show_an_ascii_mark_in_the_tree_and_pane_title_at_80x24() {
    let (mut state, ..) = multi_workspace_state();
    state.ascii_only = true;
    let marks = ["Cl", "Go", "Rs"];
    for (s, m) in state.sessions.iter_mut().zip(marks) {
        s.mark = Some(m);
    }
    let (_, text) = render_metrics(&state, 80, 24);
    for m in marks.iter().take(state.sessions.len().min(3)) {
        assert!(text.contains(&format!("[{m}]")), "missing mark {m}\n{text}");
    }
}

#[test]
fn empty_targets_and_scrolled_agent_rows_keep_their_ids_at_80x24() {
    use poimen_protocol::TopologyEntry;
    let (mut state, ..) = multi_workspace_state();
    for i in 3..=30 {
        let workspace = WorkspaceId::new(i);
        state.directory.insert(
            TopologyEntry {
                workspace,
                tab: None,
            },
            Some(format!("repo-{i}")),
        );
        state.directory.insert(
            TopologyEntry {
                workspace,
                tab: Some(TabId::new(workspace, i + 2)),
            },
            Some(format!("tab-{i}")),
        );
    }
    let template = state.sessions[0].clone();
    for n in 10..=40 {
        state.sessions.push(SessionSummary {
            id: SessionId::new(n),
            agent_name: Some(format!("agent-{n}")),
            activity: AgentActivity::Ongoing,
            ..template.clone()
        });
    }
    let last = TabId::new(WorkspaceId::new(30), 32);
    let rows = state.tree_rows();
    state.tree_selected = rows
        .iter()
        .position(|row| matches!(row,TreeRow::Tab{id,pane_count:0,..} if *id==last))
        .unwrap();
    state.agent_offset = Some(999);
    let (metrics, screen) = render_metrics(&state, 80, 24);
    assert!(screen.contains("tab-30"), "{screen}");
    let hit = metrics
        .regions
        .iter()
        .find(|r| r.action == HitAction::SelectTab(last))
        .unwrap();
    assert_eq!(metrics.hit_test(hit.rect.x, hit.rect.y), Some(hit.action));
    let agents = build_agents_panel(
        &state.sessions,
        state.panes.focused(),
        &state.unseen_attention,
    );
    assert!(metrics.agent_start > 0);
    let visible: Vec<_> = metrics
        .regions
        .iter()
        .filter_map(|r| match r.action {
            HitAction::FocusAgent(id) => Some(id),
            _ => None,
        })
        .collect();
    assert!(
        visible
            .iter()
            .copied()
            .eq(agents[metrics.agent_start..].iter().map(|e| e.session))
    );
    state.filter_input = "tab-30".into();
    let (metrics, _) = render_metrics(&state, 80, 24);
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::SelectTab(last))
    );
}

#[test]
fn label_precedes_agent_in_both_lists_and_both_names_remain_searchable() {
    let (mut state, ..) = multi_workspace_state();
    let id = state.sessions[0].id;
    state.sessions[0].names.pane = Some("Release".into());
    let panel = build_agents_panel(&state.sessions, Some(id), &state.unseen_attention);
    assert_eq!(
        panel.iter().find(|e| e.session == id).unwrap().display_name,
        "Release"
    );
    let (_, text) = render_metrics(&state, 80, 24);
    assert!(text.contains("@lead"), "{text}");
    for filter in ["lead", "release", "w1:p1"] {
        state.filter_input = filter.into();
        assert!(state.tree_rows().iter().any(|r| matches!(r, TreeRow::Pane {session, pane_label, agent_name:Some(agent), ..} if *session==id && pane_label=="Release" && agent=="lead")));
    }
    state.sessions[0].names.pane = None;
    let panel = build_agents_panel(&state.sessions, Some(id), &state.unseen_attention);
    assert_eq!(
        panel.iter().find(|e| e.session == id).unwrap().display_name,
        "lead"
    );
}

#[test]
fn active_tab_shortcuts_distinguish_shifted_keys_from_pane_actions() {
    let mut router = InputRouter::default();
    for (ch, expected) in [
        ('T', Action::RenameTab),
        ('X', Action::CloseTab),
        ('D', Action::CloseWorkspace),
        ('x', Action::StopSession),
        ('d', Action::QuitDetach),
    ] {
        router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(router.handle_key(KeyCode::Char(ch).into()), expected);
    }
    assert_eq!(
        router.handle_key(KeyCode::Char('T').into()),
        Action::SendPty(vec![b'T'])
    );
    router.focus = FocusMode::Nav;
    let prefix = key(KeyCode::Char('b'), KeyModifiers::CONTROL);
    for (ch, expected) in [
        ('T', Action::RenameTab),
        ('X', Action::CloseTab),
        ('D', Action::CloseWorkspace),
    ] {
        assert_eq!(router.handle_key(prefix), Action::PrefixChanged(true));
        assert_eq!(router.handle_key(KeyCode::Char(ch).into()), expected);
        assert_eq!(router.focus, FocusMode::Nav);
    }
    router.handle_key(prefix);
    assert_eq!(router.handle_key(prefix), Action::PrefixChanged(false));
    assert_eq!(
        router.handle_key(KeyCode::Char('T').into()),
        Action::OpenTasksOverlay
    );
    assert_eq!(
        router.handle_key(KeyCode::Delete.into()),
        Action::CloseSelected
    );
    for (seq, expected) in [
        (" tr", Action::RenameTab),
        (" tx", Action::CloseTab),
        (" wx", Action::CloseWorkspace),
    ] {
        let mut action = Action::None;
        for ch in seq.chars() {
            action = router.handle_key(KeyCode::Char(ch).into());
        }
        assert_eq!(action, expected);
    }
    assert_eq!(
        parse_command(":ws rename").unwrap(),
        PaletteCommand::RenameWorkspace
    );
    assert_eq!(
        parse_command(":workspace rename App web").unwrap(),
        parse_command(":rename ws App web").unwrap()
    );
    assert_eq!(
        parse_command(":tab rename").unwrap(),
        PaletteCommand::RenameTab
    );
    assert_eq!(
        parse_command(":tab rename App web").unwrap(),
        parse_command(":rename tab App web").unwrap()
    );
    assert_eq!(
        parse_command(":tab close").unwrap(),
        PaletteCommand::CloseTab
    );
    assert_eq!(
        parse_command(":ws close").unwrap(),
        PaletteCommand::CloseWorkspace
    );
    assert!(parse_command(":ws close w5").is_err());
}

#[test]
fn tab_strip_follows_the_active_tab_and_reserves_clickable_controls() {
    let (mut state, w1, ..) = multi_workspace_state();
    // Tab bar is optional at < 120 cols (`14 §2`); enable explicitly to verify 80x24 strip layout.
    state.tui.show_tab_bar = Some(true);
    let last = TabId::new(w1, 24);
    for number in 4..=24 {
        let mut s = state.sessions[0].clone();
        s.id = SessionId::new(number);
        s.tab = Some(TabId::new(w1, number));
        s.names.tab = Some("開発の端末とても長いラベルのテスト".into());
        state.sessions.push(s);
    }
    state.active_tab = Some(last);
    state.panes = PaneLayout::single(SessionId::new(24));
    for ascii in [true, false] {
        state.ascii_only = ascii;
        let (metrics, screen) = render_metrics(&state, 80, 24);
        assert!(screen.contains("23:開"), "{screen}");
        for action in [
            HitAction::RenameTab,
            HitAction::NewWorkspace,
            HitAction::NewTab,
            HitAction::SelectTab(last),
            HitAction::CloseTab(last),
        ] {
            let rect = metrics
                .regions
                .iter()
                .find(|r| r.action == action && r.rect.y == 1)
                .unwrap()
                .rect;
            assert_eq!(metrics.hit_test(rect.x, rect.y), Some(action));
            assert_eq!(metrics.hit_test(rect.right() - 1, rect.y), Some(action));
        }
        let ws = metrics
            .regions
            .iter()
            .find(|r| r.action == HitAction::CloseWorkspace(w1))
            .unwrap()
            .rect;
        assert_eq!(
            metrics.hit_test(ws.x - 1, ws.y),
            Some(HitAction::ToggleWorkspace(w1))
        );
        assert_eq!(
            metrics.hit_test(ws.x, ws.y),
            Some(HitAction::CloseWorkspace(w1))
        );
    }
    state.tui.show_footer = false;
    state.focus = FocusMode::Command;
    state.command_input = "rename w1:t24 build".into();
    let (_, screen) = render_metrics(&state, 80, 24);
    assert!(
        screen.contains("rename w1:t24 build  Enter save"),
        "{screen}"
    );
}

#[test]
fn sidebar_and_dialog_clicks_are_bound_to_the_visible_controls() {
    use poimen_tui::layout::dialog;
    let (mut state, _, _, _, t2, t3) = multi_workspace_state();
    state.focus = FocusMode::Pty;
    for ascii in [true, false] {
        state.ascii_only = ascii;
        let (metrics, _) = render_metrics(&state, 80, 24);
        for id in [t2, t3] {
            let rect = metrics
                .regions
                .iter()
                .find(|r| r.action == HitAction::CloseTab(id) && r.rect.y > 1)
                .unwrap()
                .rect;
            assert_eq!(
                metrics.hit_test(rect.x - 1, rect.y),
                Some(HitAction::SelectTab(id))
            );
            assert_eq!(
                metrics.hit_test(rect.x + 1, rect.y),
                Some(HitAction::CloseTab(id))
            );
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                let mut metrics = render_with_layout(frame, &state);
                let panes = metrics.panes.clone();
                dialog::rename(
                    frame,
                    &state,
                    &mut metrics,
                    "w1:t2",
                    "Build",
                    Some("Name taken"),
                );
                assert_eq!(panes, metrics.panes);
                assert_eq!(metrics.regions.len(), 3);
                for (region, action) in metrics.regions.iter().zip([
                    HitAction::SaveRename,
                    HitAction::CancelRename,
                    HitAction::ClearRename,
                ]) {
                    assert_eq!(metrics.hit_test(region.rect.x, region.rect.y), Some(action));
                    assert_eq!(
                        metrics.hit_test(region.rect.right() - 1, region.rect.y),
                        Some(action)
                    );
                }
            })
            .unwrap();
        let screen = |t: &Terminal<TestBackend>| {
            t.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        assert!(screen(&terminal).contains("Rename tab w1:t2"));
        assert!(screen(&terminal).contains("Name taken"));
        terminal
            .draw(|frame| {
                let mut metrics = render_with_layout(frame, &state);
                dialog::unavailable(frame, &state, &mut metrics);
                assert_eq!(metrics.regions.len(), 1);
                assert_eq!(metrics.regions[0].action, HitAction::CancelClose);
            })
            .unwrap();
        assert!(screen(&terminal).contains("Restart it"));
        assert!(!screen(&terminal).contains("[y Close]"));
    }
}

#[test]
fn close_prompt_counts_hidden_sessions_and_empty_tabs_and_blocks_background_clicks() {
    use poimen_protocol::TopologyEntry;
    use poimen_tui::layout::close::ClosePrompt;
    let (mut state, w1, _, t1, ..) = multi_workspace_state();
    state.filter_input = "reviewer".into();
    state.collapsed_workspaces.insert(w1);
    state.directory.insert(
        TopologyEntry {
            workspace: w1,
            tab: Some(TabId::new(w1, 12)),
        },
        None,
    );
    let prompt = ClosePrompt::capture(&state, w1, None);
    assert_eq!(prompt.tabs.len(), 3);
    assert_eq!(
        prompt.sessions,
        BTreeSet::from([SessionId::new(1), SessionId::new(2)])
    );
    assert_eq!(ClosePrompt::capture(&state, w1, Some(t1)).sessions.len(), 1);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| {
            let mut metrics = render_with_layout(frame, &state);
            let panes = metrics.panes.clone();
            prompt.render(frame, &state, &mut metrics);
            assert_eq!(metrics.panes, panes);
            assert_eq!(metrics.regions.len(), 2);
            for region in &metrics.regions {
                assert!(matches!(
                    region.action,
                    HitAction::ConfirmClose | HitAction::CancelClose
                ));
                assert_eq!(
                    metrics.hit_test(region.rect.x, region.rect.y),
                    Some(region.action)
                );
            }
        })
        .unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect::<String>();
    assert!(screen.contains("Close workspace w1?"));
    assert!(screen.contains("Stop 2 running sessions and remove 3 tabs."));
    state.sessions.remove(0);
    assert_ne!(prompt, ClosePrompt::capture(&state, w1, None));
}

#[test]
fn workspace_explorer_at_80x24() {
    let (mut state, ..) = multi_workspace_state();
    state.sessions[0].names.workspace = Some("api".into());
    state.sessions[1].names.workspace = Some("api".into());
    state.sessions[0].names.tab = Some("build".into());
    let (_, screen) = render_metrics(&state, 80, 24);
    let lines = screen
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        format!("{lines}\n"),
        include_str!("snapshots/workspaces-80x24.txt")
    );
}

#[test]
fn compact_pty_header_identifies_the_focused_tab_and_session() {
    let (mut state, _, w2, _, _, t3) = multi_workspace_state();
    state.focus = FocusMode::Pty;
    state.active_workspace = Some(w2);
    state.active_tab = Some(t3);
    state.panes = PaneLayout::single(SessionId::new(3));
    for ascii in [true, false] {
        state.ascii_only = ascii;
        let (_, screen) = render_metrics(&state, 80, 24);
        let header = screen.lines().next().unwrap();
        // Human-first Top Chrome (`14 §2`, `#647`): named agents show human name without `w2:t3 s3`.
        assert!(header.contains("reviewer"), "{header}");
        assert!(!header.contains("w2:t3 s3"), "{header}");
        assert!(header.contains("[i]"), "{header}");
        assert!(header.contains("[Network]"), "{header}");
    }
    // Unnamed shells fall back cleanly to `{tab} {session}`.
    state.sessions[2].agent_name = None;
    let (_, unnamed) = render_metrics(&state, 80, 24);
    let header = unnamed.lines().next().unwrap();
    assert!(header.contains("w2:t3 s3"), "{header}");
}

#[test]
fn compact_pty_footer_keeps_detach_visible_and_clickable() {
    let (mut state, ..) = multi_workspace_state();
    state.focus = FocusMode::Pty;
    state.ascii_only = true;
    let (metrics, screen) = render_metrics(&state, 80, 24);
    let footer = screen.lines().last().unwrap();
    assert!(footer.contains("Ctrl-b:"), "{footer}");
    assert!(footer.contains("[tab Nav]"), "{footer}");
    let Some(x) = footer.find("[d detach]") else {
        panic!("missing detach action in {footer}");
    };
    assert_eq!(metrics.hit_test(x as u16, 23), Some(HitAction::QuitDetach));
}

#[test]
fn actions_shortcuts_leave_pty_input_alone_and_keep_detach_visible() {
    assert_eq!(parse_command(":actions"), Ok(PaletteCommand::OpenActions));
    let mut router = InputRouter::default();
    assert_eq!(
        router.handle_key(KeyCode::F(1).into()),
        Action::SendPty(b"\x1bOP".to_vec())
    );
    assert_eq!(
        router.handle_key(KeyCode::Char(' ').into()),
        Action::SendPty(b" ".to_vec())
    );
    router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert_eq!(
        router.handle_key(KeyCode::Char(' ').into()),
        Action::OpenActions
    );
    assert!(!router.prefix_armed);
    router.focus = FocusMode::Nav;
    assert_eq!(router.handle_key(KeyCode::F(1).into()), Action::OpenActions);
    let (mut state, ..) = multi_workspace_state();
    for focus in [FocusMode::Pty, FocusMode::Nav] {
        state.focus = focus;
        for armed in [true, false] {
            state.prefix_armed = armed;
            for (width, prefix) in [
                (80, "ctrl-b"),
                (80, "ctrl-space"),
                (96, "ctrl-b"),
                (140, "ctrl-b"),
            ] {
                state.keymap.prefix = prefix.into();
                let (metrics, screen) = render_metrics(&state, width, 24);
                for action in [HitAction::OpenActions, HitAction::QuitDetach] {
                    let r = metrics
                        .regions
                        .iter()
                        .find(|r| r.action == action && r.rect.y == 23)
                        .unwrap_or_else(|| panic!("{action:?} missing in {screen}"));
                    assert_eq!(metrics.hit_test(r.rect.right() - 1, 23), Some(action));
                }
            }
        }
    }
}

#[test]
fn actions_scroll_search_and_click_in_the_visible_window() {
    use crossterm::event::{Event, MouseButton, MouseEvent, MouseEventKind};
    use poimen_tui::layout::actions::Menu;
    let (mut state, ..) = multi_workspace_state();
    let click = |x, y| {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
    };
    for (width, height) in [(80, 24), (140, 40), (44, 14)] {
        state.ascii_only = width != 140;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut draw = |menu: &Menu| {
            let mut metrics = LayoutMetrics::default();
            terminal
                .draw(|frame| {
                    metrics = render_with_layout(frame, &state);
                    let panes = metrics.panes.clone();
                    menu.render(frame, &state, &mut metrics);
                    assert_eq!(metrics.panes, panes);
                    assert!(metrics.regions.iter().all(|r| matches!(
                        r.action,
                        HitAction::ActionRow(_) | HitAction::ClearActions | HitAction::CloseOverlay
                    )));
                })
                .unwrap();
            let screen = terminal
                .backend()
                .buffer()
                .content()
                .chunks(width as usize)
                .map(|row| {
                    row.iter()
                        .map(|c| c.symbol())
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect::<Vec<_>>()
                .join("\n");
            (metrics, screen)
        };
        let mut menu = Menu::default();
        let (metrics, screen) = draw(&menu);
        assert!(
            screen.contains("Search actions") && screen.contains("New workspace"),
            "{screen}"
        );
        if width == 80 {
            assert_eq!(
                format!("{screen}\n"),
                include_str!("snapshots/actions-80x24.txt")
            );
        }
        assert!(menu.input(&click(0, 0), &metrics, true).is_none());
        menu.input(&Event::Key(KeyCode::End.into()), &metrics, true);
        let (metrics, screen) = draw(&menu);
        assert!(screen.contains("Detach from Poimen"), "{screen}");
        let last = metrics
            .regions
            .iter()
            .rev()
            .find(|r| matches!(r.action, HitAction::ActionRow(_)) && r.rect.width > 12)
            .unwrap()
            .rect;
        assert_eq!(menu.input(&click(last.x, last.y), &metrics, false), None);
        assert_eq!(
            menu.input(&click(last.x, last.y), &metrics, true),
            Some(Action::SubmitCommand("detach".into()))
        );
        menu.input(&Event::Paste("cerrar".into()), &metrics, true);
        let (metrics, screen) = draw(&menu);
        assert!(
            screen.contains("Close tab...") && screen.contains("Close workspace..."),
            "{screen}"
        );
        let rect = |action| {
            metrics
                .regions
                .iter()
                .find(|r| r.action == action)
                .unwrap()
                .rect
        };
        assert!(screen.contains("[w1]"), "{screen}");
        let mut wheel = click(1, 1);
        if let Event::Mouse(ref mut m) = wheel {
            m.kind = MouseEventKind::ScrollDown;
        }
        menu.input(&wheel, &metrics, true);
        let (_, selected) = draw(&menu);
        assert!(selected.contains("[w1:t1]"), "{selected}");
        let tab = rect(HitAction::ActionRow(1));
        assert_eq!(
            menu.input(&click(tab.right() - 1, tab.y), &metrics, true),
            Some(Action::SubmitCommand("tab close".into()))
        );
        let clear = rect(HitAction::ClearActions);
        menu.input(&click(clear.x, clear.y), &metrics, true);
        let (metrics, screen) = draw(&menu);
        assert!(screen.contains("Search actions"), "{screen}");
        let back = metrics
            .regions
            .iter()
            .find(|r| r.action == HitAction::CloseOverlay)
            .unwrap()
            .rect;
        assert_eq!(
            menu.input(&click(back.x, back.y), &metrics, true),
            Some(Action::None)
        );
    }
}

#[test]
fn sidebar_02_presentation_grouping_settle_snooze_and_rules_9_to_12_audit() {
    use poimen_tui::workspace_tree::{
        HostFilter, SidebarGrouping, SidebarPresentation, canonical_provider_name,
    };

    // Rule 10: company names are never displayed; only product names.
    assert_eq!(canonical_provider_name("Anthropic"), "Claude");
    assert_eq!(canonical_provider_name("openai"), "Codex");
    assert_eq!(canonical_provider_name("Google"), "Gemini");
    assert_eq!(
        canonical_provider_name("anthropic/claude-opus"),
        "claude-opus"
    );
    assert_eq!(canonical_provider_name("codex"), "codex");

    // 02 §3.2: Presentation × Grouping matrix and automatic fallback (never by provider).
    let (mut state, w1, w2, _t1, _t2, _t3) = multi_workspace_state();
    assert_eq!(state.sidebar.presentation, SidebarPresentation::AllProjects);
    assert_eq!(state.sidebar.grouping, SidebarGrouping::Project);
    assert_eq!(
        SidebarGrouping::available_for(SidebarPresentation::SingleProject),
        &[
            SidebarGrouping::None,
            SidebarGrouping::Host,
            SidebarGrouping::Status
        ]
    );
    state
        .sidebar
        .set_presentation(SidebarPresentation::SingleProject);
    assert_eq!(state.sidebar.grouping, SidebarGrouping::Status);
    let single_rows = state.tree_rows();
    // SingleProject scopes to active workspace w1 and excludes w2's reviewer.
    assert!(
        single_rows
            .iter()
            .any(|r| matches!(r, TreeRow::GroupHeader { label, .. } if label == "Waiting"))
    );
    assert!(
        !single_rows
            .iter()
            .any(|r| matches!(r, TreeRow::Pane { agent_name: Some(n), .. } if n == "reviewer"))
    );

    // Switching to ProjectRail from Project falls back to Host and renders clickable rail tiles.
    state
        .sidebar
        .set_presentation(SidebarPresentation::AllProjects);
    state.sidebar.set_grouping(SidebarGrouping::Project);
    state
        .sidebar
        .set_presentation(SidebarPresentation::ProjectRail);
    assert_eq!(state.sidebar.grouping, SidebarGrouping::Host);
    let (rail_metrics, rail_screen) = render_metrics(&state, 100, 28);
    assert!(
        rail_metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::SelectRailWorkspace(w1)),
        "rail must expose w1 tile:\n{rail_screen}"
    );
    assert!(
        rail_metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::SelectRailWorkspace(w2)),
        "rail must expose w2 tile:\n{rail_screen}"
    );

    // AllProjects + None shows flat list with per-row project context (`02 §3.5`).
    state
        .sidebar
        .set_presentation(SidebarPresentation::AllProjects);
    state.sidebar.set_grouping(SidebarGrouping::None);
    let flat_rows = state.tree_rows();
    assert_eq!(flat_rows.len(), 3);
    assert!(flat_rows.iter().all(|r| matches!(
        r,
        TreeRow::Pane {
            project_context: Some(_),
            ..
        }
    )));

    // Settle (`s`) & Hide settled (`f`): settled ongoing session hides when hide_settled is on.
    state.sidebar.set_grouping(SidebarGrouping::Project);
    let s2 = SessionId::new(2); // Waiting
    let s3 = SessionId::new(3); // Ongoing
    assert!(state.sidebar.toggle_settle(s3));
    assert_eq!(
        state.sidebar.effective_activity(s3, AgentActivity::Ongoing),
        AgentActivity::Settled
    );
    state.sidebar.hide_settled = true;
    assert!(
        !state
            .tree_rows()
            .iter()
            .any(|r| matches!(r, TreeRow::Pane { session, .. } if *session == s3))
    );
    state.sidebar.hide_settled = false;

    // Snooze (`Z`) & Hide snoozed (`F`): auto-wakes when session enters Waiting (`02 §3.3`/`§3.5`).
    let now = Instant::now();
    assert!(
        state
            .sidebar
            .toggle_snooze(s3, now, Duration::from_secs(3600))
    );
    state.sidebar.hide_snoozed = true;
    assert!(
        !state
            .sidebar
            .should_show_local_session(&state.sessions[2], now)
    );
    // Snoozing a session that transitions to Waiting wakes it immediately!
    assert!(
        state
            .sidebar
            .toggle_snooze(s2, now, Duration::from_secs(3600))
    );
    assert!(
        state
            .sidebar
            .should_show_local_session(&state.sessions[1], now)
    );
    let woken = state.sidebar.prune_and_wake(&state.sessions, now);
    assert_eq!(woken, vec![s2]);
    assert!(!state.sidebar.is_snoozed(s2, now));

    // Host filter Local/Cloud: Cloud hides local sessions.
    state.sidebar.hide_snoozed = false;
    state.sidebar.host_filter = HostFilter::Cloud;
    assert!(state.tree_rows().is_empty());
    state.sidebar.clear_filters();

    // NAV keybindings for Sidebar 02 controls (`s`, `Z`, `v`, `g`, `f`, `F`, `O`, `Ctrl+1/2/3`).
    let mut router = InputRouter::default();
    router.focus = FocusMode::Nav;
    assert_eq!(
        router.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE)),
        Action::SidebarToggleSettle
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('Z'), KeyModifiers::SHIFT)),
        Action::SidebarToggleSnooze
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('v'), KeyModifiers::NONE)),
        Action::SidebarCyclePresentation
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('g'), KeyModifiers::NONE)),
        Action::SidebarCycleGrouping
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('f'), KeyModifiers::NONE)),
        Action::SidebarToggleHideSettled
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('F'), KeyModifiers::SHIFT)),
        Action::SidebarToggleHideSnoozed
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('O'), KeyModifiers::SHIFT)),
        Action::SidebarCycleHostFilter
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('2'), KeyModifiers::CONTROL)),
        Action::SidebarSetPresentation(SidebarPresentation::SingleProject)
    );

    // Contract `00` Rule 9 & 10 audit across Workspaces & Agents rows:
    // No pane or agent row may start with a status icon, and company names must never appear.
    state.sessions[0].agent_provider = Some("Anthropic".into());
    state.sessions[1].agent_provider = Some("OpenAI".into());
    let (audit_metrics, audit_screen) = render_metrics(&state, 120, 32);
    assert!(
        !audit_screen.contains("Anthropic") && !audit_screen.contains("OpenAI"),
        "company names must not appear:\n{audit_screen}"
    );
    assert!(
        audit_screen.contains("Claude") && audit_screen.contains("Codex"),
        "product names must appear:\n{audit_screen}"
    );
    assert!(
        audit_metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::CycleSidebarPresentation)
    );
    assert!(
        audit_metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::CycleSidebarGrouping)
    );
    let status_glyphs = ['!', '●', '○', '✓', '✗', '·', '◷', '?'];
    for line in audit_screen.lines() {
        if let Some(after_border) = line.strip_prefix('│')
            && let Some(cell) = after_border.split('│').next()
        {
            let trimmed = cell.trim_start().trim_start_matches('>');
            if trimmed.contains("lead")
                || trimmed.contains("worker-1")
                || trimmed.contains("reviewer")
            {
                let first = trimmed.chars().next().unwrap_or(' ');
                assert!(
                    !status_glyphs.contains(&first),
                    "row must not lead with status glyph `{first}`: {cell:?}"
                );
            }
        }
    }
}

#[test]
fn chat_threads_surface_in_workspaces_agents_and_attention_badge_with_trailing_status() {
    use poimen_protocol::v2::Uuid;
    use poimen_tui::workspace_tree::{ChatThreadSummary, SidebarGrouping, SidebarPresentation};

    let (mut state, w1, w2, _t1, _t2, _t3) = multi_workspace_state();
    let waiting_tid = Uuid::now_v7();
    let working_tid = Uuid::now_v7();

    state.sidebar.chat_threads = vec![
        ChatThreadSummary {
            thread: waiting_tid,
            workspace: Some(w1),
            title: "Auth migration".into(),
            provider: Some("Anthropic".into()),
            activity: AgentActivity::Waiting,
            pending_requests: 2,
            is_focused: false,
        },
        ChatThreadSummary {
            thread: working_tid,
            workspace: Some(w2),
            title: "Perf audit".into(),
            provider: Some("OpenAI".into()),
            activity: AgentActivity::Working,
            pending_requests: 0,
            is_focused: false,
        },
    ];

    let (metrics, rendered) = render_metrics(&state, 120, 32);
    // Top bar `!N` includes both unseen PTY attention (1) and waiting `:chat` thread (1) -> `!2`.
    assert!(
        rendered.contains("!2"),
        "top bar should count waiting chat thread in !N:\n{rendered}"
    );
    // Both threads appear in Workspaces and expose clickable HitAction::FocusThread regions.
    assert!(
        rendered.contains("[Ch] Auth migration"),
        "waiting chat thread must appear in Workspaces:\n{rendered}"
    );
    assert!(
        !rendered.contains("Anthropic") && !rendered.contains("OpenAI"),
        "company names must not appear:\n{rendered}"
    );
    let focus_hits: Vec<_> = metrics
        .regions
        .iter()
        .filter(|r| r.action == HitAction::FocusThread(waiting_tid))
        .collect();
    assert!(
        focus_hits.len() >= 2,
        "waiting chat thread should be clickable in both Workspaces and Agents (got {})",
        focus_hits.len()
    );

    // Search filter `/` finds chat threads cleanly.
    state.filter_input = "migration".into();
    let filtered = state.tree_rows();
    assert!(filtered.iter().any(|r| matches!(
        r,
        TreeRow::Thread { thread, .. } if *thread == waiting_tid
    )));
    assert!(!filtered.iter().any(|r| matches!(
        r,
        TreeRow::Thread { thread, .. } if *thread == working_tid
    )));
    state.filter_input.clear();

    // Status grouping surfaces the waiting chat thread inside the Waiting group.
    state
        .sidebar
        .set_presentation(SidebarPresentation::SingleProject);
    state.sidebar.set_grouping(SidebarGrouping::Status);
    let grouped = state.tree_rows();
    assert!(grouped.iter().any(|r| matches!(
        r,
        TreeRow::Thread { thread, activity: AgentActivity::Waiting, .. } if *thread == waiting_tid
    )));
    // SingleProject (w1) omits w2's thread.
    assert!(!grouped.iter().any(|r| matches!(
        r,
        TreeRow::Thread { thread, .. } if *thread == working_tid
    )));
}

#[test]
fn shell_80x24_uses_strictly_two_chrome_rows_and_optional_tab_bar_at_120_cols() {
    let (mut state, ..) = multi_workspace_state();
    // Default at 80x24: Top Chrome (row 0) + Unified Global Footer (row 23) => 22 rows for content!
    let (m80, s80) = render_metrics(&state, 80, 24);
    assert_eq!(
        m80.pane_area.height, 22,
        "80x24 must have 2 chrome rows:\n{s80}"
    );
    assert!(
        !s80.contains("All PTYs"),
        "separate summary bar must be gone:\n{s80}"
    );
    assert!(s80.contains("Sessions 3 | PIDs 3 | RAM 50.0 MiB"), "{s80}");
    assert!(
        m80.regions
            .iter()
            .any(|r| r.action == HitAction::ToggleSummary && r.rect.y == 0),
        "top chrome [i] button must hit-test to ToggleSummary"
    );
    assert!(
        m80.regions
            .iter()
            .any(|r| r.action == HitAction::ToggleSummary && r.rect.y == 23),
        "global footer telemetry must hit-test to ToggleSummary"
    );

    // Default at 120x30: optional tab strip appears automatically (3 rows chrome).
    let (m120, s120) = render_metrics(&state, 120, 30);
    assert_eq!(
        m120.pane_area.height, 27,
        "120x30 should show tab bar:\n{s120}"
    );
    assert!(s120.contains("[+Tab]"), "{s120}");

    // Explicit config overrides responsive default (`14 §2`).
    state.tui.show_tab_bar = Some(false);
    let (m140_off, _) = render_metrics(&state, 140, 40);
    assert_eq!(m140_off.pane_area.height, 38);

    state.tui.show_tab_bar = Some(true);
    let (m80_on, s80_on) = render_metrics(&state, 80, 24);
    assert_eq!(m80_on.pane_area.height, 21);
    assert!(s80_on.contains("[+Tab]"), "{s80_on}");
}

#[test]
fn session_summary_05_renders_all_sections_docks_at_140_collapses_on_narrow_or_splits_and_zooms() {
    // Verify triggers: Ctrl+I, Ctrl-b i, NAV `i`, `<Space> i`, and `:summary`/`:info`/`:inspect`.
    let mut router = InputRouter::default();
    assert_eq!(
        router.handle_key(key(KeyCode::Char('i'), KeyModifiers::CONTROL)),
        Action::ToggleSummary
    );
    router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert_eq!(
        router.handle_key(key(KeyCode::Char('i'), KeyModifiers::NONE)),
        Action::ToggleSummary
    );
    router.focus = FocusMode::Nav;
    assert_eq!(
        router.handle_key(key(KeyCode::Char('i'), KeyModifiers::NONE)),
        Action::ToggleSummary
    );
    router.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    assert_eq!(
        router.handle_key(key(KeyCode::Char('i'), KeyModifiers::NONE)),
        Action::ToggleSummary
    );
    for cmd in [":summary", ":info", ":inspect", ":session"] {
        assert_eq!(
            parse_command(cmd),
            Ok(PaletteCommand::ToggleSummary),
            "{cmd}"
        );
    }

    let (mut state, ..) = multi_workspace_state();
    state.sessions[0].names.workspace = Some("api".into());
    state.sessions[0].names.tab = Some("build".into());
    state.summary.open_view();
    state.summary.cwd = Some("/tmp/poimen-work".into());
    state.summary.context_tokens = Some((42_000, 200_000));
    state.summary.linked_work.push("PR #647 (open)".into());
    state.summary.file_activity.push((
        "crates/tui/src/summary.rs".into(),
        "created".into(),
        "lead".into(),
    ));

    // Wide terminal (>= 140 cols, single pane): docked right Secondary panel beside Main View!
    let (m_dock, s_dock) = render_metrics(&state, 150, 45);
    assert!(
        m_dock.sidebar_rect.is_some(),
        "sidebar stays visible when docked"
    );
    assert!(
        m_dock.pane_area.width < 150 - 30 - 40,
        "pane_area must shrink to make room for docked 46-col summary (got {})",
        m_dock.pane_area.width
    );
    assert!(s_dock.contains("Session Summary (Ctrl+I)"), "{s_dock}");
    // All 7 mandatory `05 §3` sections present!
    for section in [
        "Environment",
        "IDs:       s1 · w1:t1 · w1:p1 · RW",
        "Process:   pid 1001 · RAM 16.0 MiB",
        "Folder:    /tmp/poimen-work",
        "Repository & Work",
        "PR #647 (open)",
        "Context Window",
        "21.0%",
        "Auto-Compact Buffer",
        "Free Space",
        "Connectors",
        "Agents (2)",
        "File Activity",
        "crates/tui/src/summary.rs",
    ] {
        assert!(
            s_dock.contains(section),
            "missing {section:?} in:\n{s_dock}"
        );
    }

    // Narrow 80x24: auto-collapses into modal overlay, 100% pure ASCII in `--ascii` mode!
    state.ascii_only = true;
    let (m_narrow, s_narrow) = render_metrics(&state, 80, 24);
    assert!(
        s_narrow.is_ascii(),
        "ASCII summary must stay pure ASCII:\n{s_narrow}"
    );
    assert!(
        s_narrow.contains("Session Summary | j/k scroll | [z:zoom] | Esc close"),
        "{s_narrow}"
    );
    assert!(
        m_narrow.sidebar_rect.is_none(),
        "modal clears background hit regions"
    );

    // Full-screen zoom (`z`) fills area cleanly.
    state.summary.toggle_zoom();
    let (_, s_zoom) = render_metrics(&state, 80, 24);
    assert!(s_zoom.is_ascii(), "{s_zoom}");
    assert!(s_zoom.contains("[z:restore]"), "{s_zoom}");

    // Active PTY split at 160x40 also auto-collapses dock into modal (`#647`).
    state.summary.toggle_zoom();
    state
        .panes
        .split_focused(poimen_tui::split::SplitAxis::Vertical, SessionId::new(2));
    assert!(!state.summary.is_docked(
        ratatui::layout::Rect::new(0, 0, 160, 40),
        state.panes.pane_count()
    ));
}

#[test]
fn universal_fuzzy_palette_jumps_to_threads_agents_workspaces_worktrees_and_respects_contract_10() {
    use crossterm::event::Event;
    use poimen_tui::git_changes::WorktreeChangesGroup;
    use poimen_tui::layout::actions::Menu;
    use poimen_tui::shortcuts::{REGISTRY, audit_collisions};
    use poimen_tui::workspace_tree::ChatThreadSummary;
    use std::path::PathBuf;

    // 1. Contract 10 §4 automated zero-collision audit MUST pass with 0 collisions.
    let collisions = audit_collisions(REGISTRY);
    assert!(
        collisions.is_empty(),
        "Contract 10 shortcut collisions:\n{collisions:#?}"
    );

    // 2. Ctrl+Shift+P is Level 1 escape hatch everywhere; Ctrl+K opens palette in NAV only;
    //    plain Ctrl+P stays reserved for `06.2 Files` Quick File Open (#629).
    let mut router = InputRouter::default();
    let ctrl_shift_p = key(
        KeyCode::Char('P'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    let ctrl_p = key(KeyCode::Char('p'), KeyModifiers::CONTROL);
    let ctrl_k = key(KeyCode::Char('k'), KeyModifiers::CONTROL);

    // PTY mode: Ctrl+Shift+P opens palette, Ctrl+K & Ctrl+P pass through to PTY.
    assert_eq!(router.handle_key(ctrl_shift_p), Action::OpenActions);
    assert_eq!(router.handle_key(ctrl_p), Action::SendPty(vec![0x10]));
    assert_eq!(router.handle_key(ctrl_k), Action::SendPty(vec![0x0b]));

    // NAV mode: Ctrl+Shift+P and Ctrl+K open palette; Ctrl+P stays unbound (reserved for Files).
    router.focus = FocusMode::Nav;
    assert_eq!(router.handle_key(ctrl_shift_p), Action::OpenActions);
    assert_eq!(router.handle_key(ctrl_k), Action::OpenActions);
    assert_eq!(router.handle_key(ctrl_p), Action::None);

    // History & Command modes: Level 1 escape hatch Ctrl+Shift+P still opens palette!
    router.focus = FocusMode::History;
    assert_eq!(router.handle_key(ctrl_shift_p), Action::OpenActions);
    router.focus = FocusMode::Command;
    assert_eq!(router.handle_key(ctrl_shift_p), Action::OpenActions);

    // 3. Universal Palette populated from live ViewState jumps to threads, agents, workspaces,
    //    worktrees, linked PRs/issues, and fuzzy-matches ES/EN queries.
    let (mut state, w1, w2, ..) = multi_workspace_state();
    state.sessions[0].names.workspace = Some("api".into());
    state.sessions[2].names.workspace = Some("payments".into());
    let thread_id = poimen_protocol::v2::Uuid::from_bytes([7u8; 16]);
    state.sidebar.chat_threads.push(ChatThreadSummary {
        thread: thread_id,
        workspace: Some(w1),
        title: "Auth migration".into(),
        provider: Some("anthropic".into()),
        activity: AgentActivity::Waiting,
        pending_requests: 1,
        is_focused: false,
    });
    state.change_groups.push(WorktreeChangesGroup {
        worktree: poimen_protocol::v2::Uuid::from_bytes([8u8; 16]),
        version: "v1".into(),
        repo_name: "poimen".into(),
        worktree_path: PathBuf::from("/tmp/poimen"),
        branch: "feat/universal-palette".into(),
        detached_head: false,
        items: Vec::new(),
        truncated: false,
        base_rev: None,
    });
    state.summary.linked_work.push("PR #648 (open)".into());

    let layout = LayoutMetrics::default();
    let run_query = |q: &str| {
        let mut menu = Menu::from_state(&state);
        assert_eq!(
            menu.input(&Event::Paste(q.to_string()), &layout, true),
            None
        );
        menu.input(&Event::Key(KeyCode::Enter.into()), &layout, true)
    };

    // Jump to `:chat` thread via fuzzy query
    assert_eq!(run_query("auth mig"), Some(Action::FocusThread(thread_id)));
    assert_eq!(run_query("amig"), Some(Action::FocusThread(thread_id)));

    // Jump to live Agent via fuzzy query
    assert_eq!(
        run_query("worker-1"),
        Some(Action::FocusAgent(SessionId::new(2)))
    );

    // Jump to Workspace via name
    assert_eq!(run_query("payments"), Some(Action::SelectWorkspace(w2)));

    // Jump to Git Worktree branch -> opens `:diff`
    assert_eq!(
        run_query("feat/universal-palette"),
        Some(Action::SubmitCommand("diff".into()))
    );

    // Jump to linked PR -> opens `:summary`
    assert_eq!(
        run_query("#648"),
        Some(Action::SubmitCommand("summary".into()))
    );

    // Fuzzy static action (Spanish & English)
    assert_eq!(
        run_query("fnt"),
        Some(Action::SubmitCommand("fanout".into()))
    );

    // Renders pure ASCII cleanly at 80x24 with dynamic items
    state.ascii_only = true;
    let menu = Menu::from_state(&state);
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            let mut m = render_with_layout(f, &state);
            menu.render(f, &state, &mut m);
        })
        .unwrap();
    let buf = terminal.backend().buffer();
    let mut rendered = String::new();
    for y in 0..24 {
        for x in 0..80 {
            rendered.push_str(buf[(x, y)].symbol());
        }
        rendered.push('\n');
    }
    assert!(rendered.is_ascii(), "{rendered}");
    assert!(rendered.contains("Palette (Ctrl+Shift+P)"), "{rendered}");
}
