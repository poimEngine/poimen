use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
use poimen_config::{KeymapConfig, ThemeConfig, TuiConfig};
use poimen_domain::session::SessionId;
use poimen_protocol::StateInfo;
use poimen_protocol::holder::{ScreenColor, ScreenRow, ScreenRun, ScreenSnapshot};
use poimen_tui::activity::AgentActivity;
use poimen_tui::focus::FocusMode;
use poimen_tui::layout::{HitAction, LayoutMetrics, SessionSummary, ViewState, render_with_layout};
use poimen_tui::mouse::encode_pty_mouse;
use poimen_tui::split::{PaneLayout, SplitAxis};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::collections::BTreeMap;

fn snap(line: &str) -> ScreenSnapshot {
    ScreenSnapshot {
        seq: 1,
        output_offset: line.len() as u64,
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

fn split_state() -> (ViewState, SessionId, SessionId) {
    let s1 = SessionId::new(1);
    let s2 = SessionId::new(2);
    let mut panes = PaneLayout::single(s1);
    panes.split_focused(SplitAxis::Vertical, s2);
    let mut screens = BTreeMap::new();
    screens.insert(s1, snap("LEFT"));
    screens.insert(s2, snap("RIGHT"));

    let state = ViewState {
        host_label: "host".to_string(),
        sessions: vec![
            SessionSummary {
                id: s1,
                state: StateInfo::Running,
                attached_clients: 1,
                child_pid: Some(1001),
                workspace: None,
                tab: None,
                pane_id: Some("w1:p1".to_string()),
                memory_bytes: Some(8 * 1024 * 1024),
                agent_name: None,
                agent_role: None,
                agent_provider: None,
                names: Default::default(),
                mark: None,
                activity: AgentActivity::Ongoing,
            },
            SessionSummary {
                id: s2,
                state: StateInfo::Running,
                attached_clients: 1,
                child_pid: Some(1002),
                workspace: None,
                tab: None,
                pane_id: Some("w1:p2".to_string()),
                memory_bytes: Some(12 * 1024 * 1024),
                agent_name: None,
                agent_role: None,
                agent_provider: None,
                names: Default::default(),
                mark: None,
                activity: AgentActivity::Ongoing,
            },
        ],
        selected: 1,
        panes,
        focus: FocusMode::Pty,
        prefix_armed: false,
        sidebar_open: true,
        screens,
        status_message: None,
        ascii_only: false,
        tui: TuiConfig::default(),
        theme: ThemeConfig::default(),
        keymap: KeymapConfig::default(),
        active_workspace: None,
        active_tab: None,
        directory: Default::default(),
        agent_offset: None,
        tree_selected: 0,
        remote_tree: Default::default(),
        collapsed_workspaces: Default::default(),
        collapsed_tabs: Default::default(),
        unseen_attention: Default::default(),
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
    (state, s1, s2)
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
fn sidebar_sessions_split_panes_topbar_and_footer_buttons_are_clickable_at_80x24_and_140x40() {
    let (state, s1, s2) = split_state();
    for (w, h) in [(80u16, 24u16), (140, 40)] {
        let (metrics, rendered) = render_metrics(&state, w, h);

        // Sidebar session rows + [+ New session] button
        let sidebar = metrics.sidebar_rect.expect("sidebar visible");
        assert!(metrics.sidebar_contains(sidebar.x + 1, sidebar.y + 1));
        assert_eq!(
            metrics.hit_test(sidebar.x + 2, sidebar.y + 1),
            Some(HitAction::SelectSession(0))
        );
        assert_eq!(
            metrics.hit_test(sidebar.x + 2, sidebar.y + 2),
            Some(HitAction::SelectSession(1))
        );
        assert_eq!(
            metrics.hit_test(sidebar.x + 2, sidebar.y + 4),
            Some(HitAction::NewSession)
        );

        // Clicking inside either visible split pane focuses that exact session.
        let r1 = metrics.pane_inner_rect(s1).expect("pane s1 rect");
        let r2 = metrics.pane_inner_rect(s2).expect("pane s2 rect");
        assert_eq!(
            metrics.hit_test(r1.x + 1, r1.y + 1),
            Some(HitAction::FocusPane(s1))
        );
        assert_eq!(
            metrics.hit_test(r2.x + 1, r2.y + 1),
            Some(HitAction::FocusPane(s2))
        );

        // Top bar mode pill toggles focus mode; panes badge toggles zoom.
        let mode_region = metrics
            .regions
            .iter()
            .find(|r| r.action == HitAction::ToggleFocusMode)
            .expect("mode pill hit region");
        assert_eq!(
            metrics.hit_test(mode_region.rect.x, mode_region.rect.y),
            Some(HitAction::ToggleFocusMode)
        );

        // Primary footer buttons + clickable telemetry always fit at 80 cols; all 8 fit at 140 cols.
        let expected_buttons: &[HitAction] = if w >= 120 {
            &[
                HitAction::NewSession,
                HitAction::SplitVertical,
                HitAction::SplitHorizontal,
                HitAction::NextPane,
                HitAction::ToggleZoom,
                HitAction::ToggleSidebar,
                HitAction::ReloadConfig,
                HitAction::QuitDetach,
                HitAction::ToggleSummary,
            ]
        } else {
            &[
                HitAction::NewSession,
                HitAction::SplitVertical,
                HitAction::SplitHorizontal,
                HitAction::QuitDetach,
                HitAction::ToggleSummary,
            ]
        };
        for &expected in expected_buttons {
            let region = metrics
                .regions
                .iter()
                .rev()
                .find(|r| r.action == expected && r.rect.y == h - 1)
                .unwrap_or_else(|| panic!("missing footer button {expected:?} at {w}x{h}"));
            assert!(region.rect.width >= 4);
            assert_eq!(
                metrics.hit_test(region.rect.x + 1, region.rect.y),
                Some(expected)
            );
        }

        assert!(rendered.contains("[n new]"));
        assert!(rendered.contains("[d detach]"));
    }
}

#[test]
fn clicking_footer_with_status_message_dismisses_status() {
    let (mut state, _, _) = split_state();
    state.status_message = Some("reloaded config".to_string());
    let (metrics, rendered) = render_metrics(&state, 80, 24);
    assert!(rendered.contains("reloaded config"));
    assert_eq!(metrics.hit_test(5, 23), Some(HitAction::DismissStatus));
}

#[test]
fn sgr_and_x10_mouse_encoding_match_terminal_standards() {
    let press = encode_pty_mouse(
        MouseEventKind::Down(MouseButton::Left),
        KeyModifiers::NONE,
        10,
        5,
        true,
    )
    .unwrap();
    assert_eq!(press, b"\x1b[<0;11;6M");

    let release = encode_pty_mouse(
        MouseEventKind::Up(MouseButton::Left),
        KeyModifiers::NONE,
        10,
        5,
        true,
    )
    .unwrap();
    assert_eq!(release, b"\x1b[<0;11;6m");

    let wheel_up =
        encode_pty_mouse(MouseEventKind::ScrollUp, KeyModifiers::CONTROL, 0, 0, true).unwrap();
    assert_eq!(wheel_up, b"\x1b[<80;1;1M");

    let x10 = encode_pty_mouse(
        MouseEventKind::Down(MouseButton::Right),
        KeyModifiers::NONE,
        2,
        3,
        false,
    )
    .unwrap();
    assert_eq!(x10, vec![0x1b, b'[', b'M', 34, 35, 36]);
}

#[test]
fn footer_counts_live_sessions_once_and_marks_partial_telemetry() {
    let (mut state, _, _) = split_state();
    let (metrics, full) = render_metrics(&state, 80, 24);
    // Unified 1-row Global Footer (`08 §1.1 & §3`): strictly 2 rows of fixed chrome at 80x24.
    assert_eq!(metrics.pane_area.height, 22);
    assert!(
        full.contains("Sessions 2 | PIDs 2 | RAM 20.0 MiB"),
        "{full}"
    );
    state.sessions[1].child_pid = state.sessions[0].child_pid;
    state.sessions[1].memory_bytes = None;
    state.sessions.push(state.sessions[0].clone());
    state.focus = FocusMode::Command;
    let (_, partial) = render_metrics(&state, 80, 24);
    assert!(
        partial.contains("Sessions 2 | PIDs 1 | RAM 8.0 MiB + ?"),
        "{partial}"
    );
    state.sessions[1].child_pid = None;
    let (_, compact) = render_metrics(&state, 48, 20);
    assert!(
        compact.contains("PTY 2 | PID 1+? | RAM 8.0 MiB + ?"),
        "{compact}"
    );
    state.sessions[1].state = StateInfo::Failed;
    let (_, live) = render_metrics(&state, 80, 24);
    assert!(live.contains("Sessions 1 | PIDs 1 | RAM 8.0 MiB"), "{live}");
    state.tui.show_footer = false;
    let (no_foot_metrics, no_foot) = render_metrics(&state, 80, 24);
    assert!(!no_foot.contains("Sessions 1 | PIDs 1"));
    assert_eq!(no_foot_metrics.pane_area.height, 22); // Command bar still visible (1 row)
    state.focus = FocusMode::Pty;
    assert_eq!(render_metrics(&state, 80, 24).0.pane_area.height, 23);
}

#[test]
fn visual_and_mouse_selection_renders_highlight_and_history_footer_in_color_and_ascii() {
    use poimen_tui::layout::HistoryView;
    use poimen_tui::selection::{CellPos, PaneSelection, SelectionMode};
    use ratatui::style::Modifier;

    let (mut state, _, s2) = split_state();
    state.focus = FocusMode::History;
    state.history = Some(HistoryView::new(s2));
    state.selection = Some(PaneSelection {
        session: s2,
        mode: SelectionMode::Char,
        anchor: CellPos { row: 0, col: 0 },
        cursor: CellPos { row: 0, col: 2 },
        active_drag: false,
    });

    // Color mode: footer shows HIST VISUAL and selected cells use theme selection colors.
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut metrics = poimen_tui::layout::LayoutMetrics::default();
    terminal
        .draw(|f| {
            metrics = render_with_layout(f, &state);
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
    assert!(rendered.contains("HIST VISUAL bottom"), "{rendered}");
    let inner = metrics.pane_inner_rect(s2).expect("s2 inner rect");
    // Cursor cell at (0, 2) has BOLD + UNDERLINED on top of selection style.
    assert!(
        buf[(inner.x + 2, inner.y)]
            .modifier
            .contains(Modifier::UNDERLINED)
    );
    // Non-selected cell at (0, 3) ('H' of "RIGHT") keeps default background, unlike (0, 0).
    assert_ne!(buf[(inner.x, inner.y)].bg, buf[(inner.x + 3, inner.y)].bg);

    // Pure --ascii line selection: footer shows HIST V-LINE and cells use REVERSED without non-ASCII.
    state.ascii_only = true;
    state.selection = Some(PaneSelection {
        session: s2,
        mode: SelectionMode::Line,
        anchor: CellPos { row: 0, col: 0 },
        cursor: CellPos { row: 0, col: 1 },
        active_drag: false,
    });
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut ascii_metrics = poimen_tui::layout::LayoutMetrics::default();
    terminal
        .draw(|f| {
            ascii_metrics = render_with_layout(f, &state);
        })
        .unwrap();
    let ascii_buf = terminal.backend().buffer();
    let mut ascii_rendered = String::new();
    for y in 0..24 {
        for x in 0..80 {
            ascii_rendered.push_str(ascii_buf[(x, y)].symbol());
        }
        ascii_rendered.push('\n');
    }
    assert!(ascii_rendered.is_ascii(), "{ascii_rendered}");
    assert!(
        ascii_rendered.contains("HIST V-LINE bottom"),
        "{ascii_rendered}"
    );
    let inner_ascii = ascii_metrics.pane_inner_rect(s2).expect("s2 inner rect");
    assert!(
        ascii_buf[(inner_ascii.x, inner_ascii.y)]
            .modifier
            .contains(Modifier::REVERSED)
    );
}
