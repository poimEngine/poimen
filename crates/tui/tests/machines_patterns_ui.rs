use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{KeymapConfig, MachinePresence, ThemeConfig, TuiConfig, builtin_patterns};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::StateInfo;
use poimen_tui::activity::AgentActivity;
use poimen_tui::commands::{PaletteCommand, parse_command};
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::layout::{
    HitAction, LayoutMetrics, MachineOverlayRow, OverlayMode, SessionSummary, ViewState,
    render_with_layout,
};
use poimen_tui::split::PaneLayout;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::collections::{BTreeMap, BTreeSet};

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
fn parses_and_routes_hosts_and_patterns_commands_and_chords() {
    assert_eq!(
        parse_command(":hosts").unwrap(),
        PaletteCommand::OpenMachinesOverlay
    );
    assert_eq!(
        parse_command(":patterns").unwrap(),
        PaletteCommand::OpenPatternsOverlay
    );
    assert_eq!(
        parse_command(":pattern run feature-flow Add OAuth").unwrap(),
        PaletteCommand::RunPattern {
            name: "feature-flow".into(),
            task: Some("Add OAuth".into()),
        }
    );

    let mut r = InputRouter::default();
    r.focus = FocusMode::Nav;
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE)),
        Action::OpenMachinesOverlay
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE)),
        Action::OpenPatternsOverlay
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        Action::LeaderChanged
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE)),
        Action::OpenMachinesOverlay
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        Action::LeaderChanged
    );
    assert_eq!(
        r.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)),
        Action::OpenPatternsOverlay
    );
}

#[test]
fn renders_wireguard_machines_and_patterns_modals_at_80x24_and_140x40() {
    let w1: WorkspaceId = "w1".parse().unwrap();
    let t1: TabId = "w1:t1".parse().unwrap();
    let s1 = SessionId::new(1);

    let mut state = ViewState {
        host_label: "apolo".into(),
        sessions: vec![SessionSummary {
            id: s1,
            state: StateInfo::Running,
            attached_clients: 1,
            child_pid: Some(1234),
            workspace: Some(w1),
            tab: Some(t1),
            pane_id: Some("w1:p1".into()),
            memory_bytes: Some(10 * 1024 * 1024),
            agent_name: None,
            agent_role: None,
            agent_provider: None,
            names: Default::default(),
            mark: None,
            activity: AgentActivity::Idle,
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
        overlay: OverlayMode::Machines,
        overlay_selected: 0,
        role_rows: Vec::new(),
        skill_rows: Vec::new(),
        read_only_panes: BTreeSet::new(),
        change_groups: Vec::new(),
        selected_diff_lines: Vec::new(),
        machine_rows: vec![
            MachineOverlayRow {
                name: "local".into(),
                address: "127.0.0.1".into(),
                port: 0,
                role: "hub".into(),
                user: None,
                wireguard_iface: None,
                remote_poimen_bin: "poimen".into(),
                presence: MachinePresence::Online,
                is_local: true,
            },
            MachineOverlayRow {
                name: "hetzner-wg".into(),
                address: "10.66.0.2".into(),
                port: 22,
                role: "spoke".into(),
                user: Some("apolo".into()),
                wireguard_iface: Some("wg0".into()),
                remote_poimen_bin: "poimen".into(),
                presence: MachinePresence::Offline,
                is_local: false,
            },
        ],
        work: Default::default(),
        catalog_lines: Vec::new(),
        catalog_pending: None,
        pattern_rows: builtin_patterns().values().cloned().collect(),
    };

    for (w, h, ascii) in [(80, 24, true), (140, 40, false)] {
        state.ascii_only = ascii;
        state.overlay = OverlayMode::Machines;
        let (mm, out_m) = render_metrics(&state, w, h);
        assert!(
            out_m.contains("Remote Machines / WireGuard"),
            "machines:\n{out_m}"
        );
        assert!(out_m.contains("hetzner-wg"), "machines:\n{out_m}");
        assert!(out_m.contains("[offline]"), "machines:\n{out_m}");
        assert!(
            mm.regions
                .iter()
                .any(|r| r.action == HitAction::AttachMachineIndex(1))
        );

        state.overlay = OverlayMode::Patterns;
        let (mp, out_p) = render_metrics(&state, w, h);
        assert!(out_p.contains("Multi-Role Patterns"), "patterns:\n{out_p}");
        assert!(out_p.contains("feature-flow"), "patterns:\n{out_p}");
        assert!(out_p.contains("Delegation Tree"), "patterns:\n{out_p}");
        assert!(
            mp.regions
                .iter()
                .any(|r| r.action == HitAction::RunPatternIndex(0))
        );
    }
}
