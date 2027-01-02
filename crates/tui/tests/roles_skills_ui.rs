use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{KeymapConfig, ThemeConfig, TuiConfig, builtin_roles, builtin_skills};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::StateInfo;
use poimen_protocol::holder::{ScreenColor, ScreenRow, ScreenRun, ScreenSnapshot};
use poimen_tui::activity::AgentActivity;
use poimen_tui::commands::{PaletteCommand, parse_command};
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::layout::{
    HitAction, LayoutMetrics, OverlayMode, RoleOverlayRow, SessionSummary, SkillOverlayRow,
    ViewState, render_with_layout,
};
use poimen_tui::split::PaneLayout;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::collections::{BTreeMap, BTreeSet};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn snap(text: &str) -> ScreenSnapshot {
    ScreenSnapshot {
        seq: 1,
        output_offset: 10,
        rows: 10,
        cols: 60,
        cursor_row: 0,
        cursor_col: 0,
        cursor_visible: true,
        alt_screen: false,
        mouse_reporting: false,
        mouse_sgr: false,
        lines: vec![ScreenRow {
            runs: vec![ScreenRun {
                text: text.to_string(),
                fg: ScreenColor::Default,
                bg: ScreenColor::Default,
                flags: 0,
            }],
        }],
    }
}

fn sample_overlay_state(overlay: OverlayMode, ascii_only: bool) -> ViewState {
    let w1: WorkspaceId = "w1".parse().unwrap();
    let t1: TabId = "w1:t1".parse().unwrap();
    let s1 = SessionId::new(1);
    let mut screens = BTreeMap::new();
    screens.insert(s1, snap("$ running"));

    let role_rows: Vec<RoleOverlayRow> = builtin_roles()
        .values()
        .map(|r| RoleOverlayRow {
            name: r.name.clone(),
            vendor: r.vendor.clone(),
            worktree: r.worktree,
            resource_role: r.resource_role.as_str().to_string(),
            permission_ceiling: r.permission_ceiling.as_str().to_string(),
            read_only_default: r.read_only_default,
            skills: r.skills.clone(),
            builtin: r.builtin,
        })
        .collect();
    let skill_rows: Vec<SkillOverlayRow> = builtin_skills()
        .values()
        .map(|s| SkillOverlayRow {
            name: s.name.clone(),
            description: s.description.clone(),
            tier: s.tier.as_str().to_string(),
            is_global: s.name == "conventional-commits",
            is_disabled: false,
        })
        .collect();

    ViewState {
        host_label: "apolo".to_string(),
        sessions: vec![SessionSummary {
            id: s1,
            state: StateInfo::Running,
            attached_clients: 1,
            child_pid: Some(4242),
            workspace: Some(w1),
            tab: Some(t1),
            pane_id: Some("w1:p1".to_string()),
            memory_bytes: Some(12 * 1024 * 1024),
            agent_name: Some("coder-1".to_string()),
            agent_role: Some("coder".to_string()),
            agent_provider: Some("codex".to_string()),
            names: Default::default(),
            mark: None,
            activity: AgentActivity::Working,
        }],
        selected: 0,
        panes: PaneLayout::single(s1),
        focus: FocusMode::Nav,
        prefix_armed: false,
        sidebar_open: true,
        screens,
        status_message: None,
        ascii_only,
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
        overlay,
        overlay_selected: 0,
        role_rows,
        skill_rows,
        read_only_panes: BTreeSet::new(),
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
    }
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
fn parses_lazyvim_role_skill_spawn_and_sigquit_commands() {
    assert_eq!(
        parse_command(":spawn coder Fix the login bug").unwrap(),
        PaletteCommand::SpawnRole {
            choices: Default::default(),
            role: "coder".into(),
            task: Some("Fix the login bug".into()),
        }
    );
    assert!(
        matches!(parse_command(":spawn coder --skill debug --no-skill write-tests Fix it").unwrap(),
        PaletteCommand::SpawnRole{choices,task:Some(task),..} if choices["debug"] && !choices["write-tests"] && task=="Fix it")
    );
    assert_eq!(
        parse_command("role list").unwrap(),
        PaletteCommand::OpenRolesOverlay
    );
    assert_eq!(
        parse_command("role new migrator claude implement-task,write-tests").unwrap(),
        PaletteCommand::CreateRole {
            name: "migrator".into(),
            vendor: "claude".into(),
            skills: vec!["implement-task".into(), "write-tests".into()],
        }
    );
    assert_eq!(
        parse_command("role add-skill coder security-review").unwrap(),
        PaletteCommand::RoleAddSkill {
            role: "coder".into(),
            skill: "security-review".into(),
        }
    );
    assert_eq!(
        parse_command("skill list").unwrap(),
        PaletteCommand::OpenSkillsOverlay
    );
    assert_eq!(
        parse_command("skill new sql-safety Use when writing SQL").unwrap(),
        PaletteCommand::CreateSkill {
            name: "sql-safety".into(),
            description: Some("Use when writing SQL".into()),
        }
    );
    assert_eq!(
        parse_command("skill add sql-safety coder").unwrap(),
        PaletteCommand::RoleAddSkill {
            role: "coder".into(),
            skill: "sql-safety".into(),
        }
    );
    assert_eq!(
        parse_command("skill global conventional-commits").unwrap(),
        PaletteCommand::ToggleSkillGlobal {
            skill: "conventional-commits".into(),
        }
    );
    assert_eq!(
        parse_command("send-sigquit").unwrap(),
        PaletteCommand::SendCtrlBackslash
    );
    assert_eq!(parse_command("ro").unwrap(), PaletteCommand::ToggleReadOnly);
    assert_eq!(
        parse_command("intervene").unwrap(),
        PaletteCommand::Intervene
    );
}

#[test]
fn ctrl_backslash_pty_escape_hatch_and_lazyvim_role_skill_leader_chords() {
    let mut r = InputRouter::default();
    assert_eq!(r.focus, FocusMode::Pty);

    // Contract 10 §3.5: Ctrl+\ exits PTY focus into NAV, while Ctrl-c stays PTY passthrough.
    assert_eq!(r.handle_key(ctrl('c')), Action::SendPty(vec![0x03]));
    assert_eq!(r.focus, FocusMode::Pty);
    // Ctrl-b l toggles Read-Only observation lock (`[RO]`).
    assert_eq!(r.handle_key(ctrl('b')), Action::PrefixChanged(true));
    assert_eq!(
        r.handle_key(key(KeyCode::Char('l'))),
        Action::ToggleReadOnly
    );
    assert_eq!(r.handle_key(ctrl('\\')), Action::FocusNav);
    assert_eq!(r.focus, FocusMode::Nav);

    // Space a l also toggles Read-Only lock from NAV.
    assert_eq!(r.handle_key(key(KeyCode::Char(' '))), Action::LeaderChanged);
    assert_eq!(r.handle_key(key(KeyCode::Char('a'))), Action::LeaderChanged);
    assert_eq!(
        r.handle_key(key(KeyCode::Char('l'))),
        Action::ToggleReadOnly
    );

    // Direct NAV modal triggers: R (Roles), S (Skills), ? (Help).
    assert_eq!(
        r.handle_key(key(KeyCode::Char('R'))),
        Action::OpenRolesOverlay
    );
    assert_eq!(
        r.handle_key(key(KeyCode::Char('S'))),
        Action::OpenSkillsOverlay
    );
    assert_eq!(
        r.handle_key(key(KeyCode::Char('?'))),
        Action::OpenHelpOverlay
    );

    // LazyVim `<Space> r s` opens command palette prefilled with `spawn `.
    assert_eq!(r.handle_key(key(KeyCode::Char(' '))), Action::LeaderChanged);
    assert_eq!(r.handle_key(key(KeyCode::Char('r'))), Action::LeaderChanged);
    assert_eq!(
        r.handle_key(key(KeyCode::Char('s'))),
        Action::OpenCommandPalette
    );
    assert_eq!(r.focus, FocusMode::Command);
    assert_eq!(r.command_input, "spawn ");

    // Cancel back to PTY, escape with Ctrl+\, test `<Space> s n` (`skill new `).
    assert_eq!(r.handle_key(key(KeyCode::Esc)), Action::CancelCommand);
    assert_eq!(r.handle_key(ctrl('\\')), Action::FocusNav);
    assert_eq!(r.handle_key(key(KeyCode::Char(' '))), Action::LeaderChanged);
    assert_eq!(r.handle_key(key(KeyCode::Char('s'))), Action::LeaderChanged);
    assert_eq!(
        r.handle_key(key(KeyCode::Char('n'))),
        Action::OpenCommandPalette
    );
    assert_eq!(r.command_input, "skill new ");
}

#[test]
fn renders_clickable_roles_skills_help_overlays_and_enriched_agents_panel() {
    // 1. No overlay: Agents panel displays neutral `@name [role·vendor]` identity and tab bar exposes [Roles]/[Skills]/[?].
    let mut base = sample_overlay_state(OverlayMode::None, false);
    base.read_only_panes.insert(SessionId::new(1));
    let (m_base, out_base) = render_metrics(&base, 120, 32);
    assert!(
        out_base.contains("coder-1 [coder·codex]"),
        "rendered:\n{out_base}"
    );
    assert!(
        out_base.contains("[RO]"),
        "expected [RO] badge:\n{out_base}"
    );
    assert!(
        m_base
            .regions
            .iter()
            .any(|r| r.action == HitAction::ToggleReadOnly)
    );
    assert!(
        m_base
            .regions
            .iter()
            .any(|r| r.action == HitAction::OpenRolesOverlay)
    );
    assert!(
        m_base
            .regions
            .iter()
            .any(|r| r.action == HitAction::OpenSkillsOverlay)
    );
    assert!(
        m_base
            .regions
            .iter()
            .any(|r| r.action == HitAction::OpenHelpOverlay)
    );

    // 2. Roles overlay: renders clickable [Spawn] rows, [+New Role], and [×] close at both 80x24 and 120x32.
    for (w, h, ascii) in [(80, 24, true), (120, 32, false)] {
        let st = sample_overlay_state(OverlayMode::Roles, ascii);
        let (m, out) = render_metrics(&st, w, h);
        assert!(out.contains("Roles (8)"), "rendered ({w}x{h}):\n{out}");
        assert!(out.contains("perm:"), "rendered ({w}x{h}):\n{out}");
        assert!(out.contains("[Spawn]"), "rendered ({w}x{h}):\n{out}");
        assert!(
            m.regions
                .iter()
                .any(|r| r.action == HitAction::SpawnRoleIndex(0))
        );
        assert!(
            m.regions
                .iter()
                .any(|r| r.action == HitAction::PrefillRoleNew)
        );
        assert!(
            m.regions
                .iter()
                .any(|r| r.action == HitAction::CloseOverlay)
        );
    }

    // 3. Skills overlay: renders clickable skill toggle rows and [+New Skill].
    let st_sk = sample_overlay_state(OverlayMode::Skills, false);
    let (m_sk, out_sk) = render_metrics(&st_sk, 120, 32);
    assert!(out_sk.contains("Skills (19)"), "rendered:\n{out_sk}");
    assert!(out_sk.contains("poimen-comms"), "rendered:\n{out_sk}");
    assert!(out_sk.contains("[global]"), "rendered:\n{out_sk}");
    assert!(
        m_sk.regions
            .iter()
            .any(|r| r.action == HitAction::ToggleSkillIndex(0))
    );
    assert!(
        m_sk.regions
            .iter()
            .any(|r| r.action == HitAction::PrefillSkillNew)
    );

    // 4. Help overlay (`?`): documents Ctrl-\ escape hatch and :send-sigquit.
    let st_help = sample_overlay_state(OverlayMode::Help, true);
    let (m_help, out_help) = render_metrics(&st_help, 100, 26);
    assert!(out_help.contains("Ctrl-\\"), "rendered:\n{out_help}");
    assert!(out_help.contains(":send-sigquit"), "rendered:\n{out_help}");
    assert!(
        m_help
            .regions
            .iter()
            .any(|r| r.action == HitAction::CloseOverlay)
    );
}

#[test]
fn skills_snapshot_80x24_follows_selection_and_targets_the_visible_row() {
    let mut state = sample_overlay_state(OverlayMode::Skills, true);
    let template = state.skill_rows[0].clone();
    state.skill_rows = (0..24)
        .map(|n| SkillOverlayRow {
            name: format!("skill-{n:02}"),
            description: format!("Example {n:02}"),
            is_global: false,
            tier: "user".into(),
            ..template.clone()
        })
        .collect();
    state.overlay_selected = 23;
    let (metrics, screen) = render_metrics(&state, 80, 24);
    let snapshot = screen
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        format!("{snapshot}\n"),
        include_str!("snapshots/skills-80x24.txt")
    );
    let hit = metrics
        .regions
        .iter()
        .find(|r| r.action == HitAction::ToggleSkillIndex(23))
        .unwrap();
    assert_eq!(metrics.hit_test(hit.rect.x, hit.rect.y), Some(hit.action));
    assert!(
        !metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::ToggleSkillIndex(0))
    );
}

#[test]
fn modal_hides_background_actions_while_retaining_terminal_dimensions() {
    let mut state = sample_overlay_state(OverlayMode::None, true);
    let (base, _) = render_metrics(&state, 80, 24);
    let mode = base
        .regions
        .iter()
        .find(|r| r.action == HitAction::ToggleFocusMode)
        .unwrap();
    for overlay in [
        OverlayMode::Roles,
        OverlayMode::Skills,
        OverlayMode::Machines,
        OverlayMode::Tasks,
        OverlayMode::Help,
        OverlayMode::Patterns,
        OverlayMode::Changes,
    ] {
        state.overlay = overlay;
        let (metrics, _) = render_metrics(&state, 80, 24);
        assert_eq!(metrics.panes, base.panes);
        assert_eq!(metrics.hit_test(mode.rect.x, mode.rect.y), None);
        assert!(!metrics.sidebar_contains(2, 5));
        assert!(
            metrics
                .regions
                .iter()
                .any(|r| r.action == HitAction::CloseOverlay)
        );
        assert!(!metrics.regions.iter().any(|r| matches!(
            r.action,
            HitAction::FocusPane(_)
                | HitAction::ClosePane(_)
                | HitAction::NewWorkspace
                | HitAction::CloseTab(_)
        )));
    }
}
