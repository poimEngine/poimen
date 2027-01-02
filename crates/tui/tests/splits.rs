use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{KeymapConfig, ThemeConfig, TuiConfig};
use poimen_domain::session::SessionId;
use poimen_protocol::StateInfo;
use poimen_protocol::holder::{ScreenColor, ScreenRow, ScreenRun, ScreenSnapshot};
use poimen_tui::activity::AgentActivity;
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::layout::{SessionSummary, ViewState, render};
use poimen_tui::split::{PaneLayout, SplitAxis};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use std::collections::BTreeMap;

fn snap(line: &str) -> ScreenSnapshot {
    ScreenSnapshot {
        seq: 1,
        output_offset: line.len() as u64,
        rows: 10,
        cols: 30,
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

fn render_view(state: &ViewState, width: u16, height: u16) -> (String, Vec<(SessionId, Rect)>) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut rects = Vec::new();
    terminal
        .draw(|f| {
            rects = render(f, state);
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
    (out, rects)
}

#[test]
fn split_tree_partitions_cycles_zooms_and_collapses_cleanly() {
    let s1 = SessionId::new(1);
    let s2 = SessionId::new(2);
    let s3 = SessionId::new(3);

    let mut panes = PaneLayout::single(s1);
    assert_eq!(panes.pane_count(), 1);
    // Zooming a single pane is a no-op.
    assert!(!panes.toggle_zoom());

    // Vertical split (s1 | s2) focuses s2.
    assert!(panes.split_focused(SplitAxis::Vertical, s2));
    assert_eq!(panes.focused(), Some(s2));
    assert_eq!(panes.leaves(), vec![s1, s2]);

    // Horizontal split on s2 gives (s1 | (s2 / s3)) and focuses s3.
    assert!(panes.split_focused(SplitAxis::Horizontal, s3));
    assert_eq!(panes.focused(), Some(s3));
    assert_eq!(panes.leaves(), vec![s1, s2, s3]);

    let area = Rect::new(0, 0, 100, 40);
    let rects = panes.visible_rects(area);
    assert_eq!(rects.len(), 3);
    // s1 occupies left half (full height); s2 and s3 split right half vertically.
    assert_eq!(rects[0].0, s1);
    assert_eq!(rects[0].1.height, 40);
    assert_eq!(rects[1].0, s2);
    assert_eq!(rects[2].0, s3);
    assert!(rects[1].1.x >= rects[0].1.width);
    assert!(rects[2].1.y >= rects[1].1.height);

    // Zoom collapses visible_rects to only the focused pane (s3) at full area.
    assert!(panes.toggle_zoom());
    assert!(panes.is_zoomed());
    assert_eq!(panes.visible_rects(area), vec![(s3, area)]);

    // focus_next_pane cycles s3 -> s1 and unzooms so the newly focused pane is visible.
    assert_eq!(panes.focus_next_pane(), Some(s1));
    assert!(!panes.is_zoomed());
    assert_eq!(panes.visible_rects(area).len(), 3);

    // Removing s2 collapses (s2 / s3) cleanly into s3 while keeping s1 focused.
    assert_eq!(panes.remove_session(s2), Some(s1));
    assert_eq!(panes.leaves(), vec![s1, s3]);

    // Removing s1 leaves only s3 focused and clears zoom capability.
    assert_eq!(panes.remove_session(s1), Some(s3));
    assert_eq!(panes.leaves(), vec![s3]);
    assert!(!panes.toggle_zoom());
}

#[test]
fn multi_pane_layout_and_zoom_render_cleanly_at_80x24_and_140x40() {
    let s1 = SessionId::new(1);
    let s2 = SessionId::new(2);
    let mut panes = PaneLayout::single(s1);
    panes.split_focused(SplitAxis::Vertical, s2);

    let mut screens = BTreeMap::new();
    screens.insert(s1, snap("LEFT_AGENT_OUTPUT"));
    screens.insert(s2, snap("RIGHT_AGENT_OUTPUT"));

    let mut state = ViewState {
        host_label: "workstation".to_string(),
        sessions: vec![
            SessionSummary {
                id: s1,
                state: StateInfo::Running,
                attached_clients: 1,
                child_pid: Some(1001),
                workspace: None,
                tab: None,
                pane_id: Some("w1:p1".to_string()),
                memory_bytes: None,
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
                memory_bytes: None,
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
        sidebar_open: false,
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

    for (w, h) in [(80, 24), (140, 40)] {
        for ascii in [false, true] {
            state.ascii_only = ascii;
            let (out, rects) = render_view(&state, w, h);
            assert_eq!(rects.len(), 2, "{w}x{h} ascii={ascii}");
            assert!(out.contains("LEFT_AGENT_OUTPUT"), "{w}x{h} ascii={ascii}");
            assert!(out.contains("RIGHT_AGENT_OUTPUT"), "{w}x{h} ascii={ascii}");
            assert!(out.contains("w1:p1"), "{w}x{h} ascii={ascii}");
            assert!(out.contains("w1:p2"), "{w}x{h} ascii={ascii}");
            assert!(out.contains("panes:2"), "{w}x{h} ascii={ascii}");
        }
    }

    // Zooming focused pane (s2) hides s1 and shows [ZOOM] badge.
    state.panes.toggle_zoom();
    state.ascii_only = false;
    let (zoomed_out, zoomed_rects) = render_view(&state, 100, 24);
    assert_eq!(zoomed_rects.len(), 1);
    assert_eq!(zoomed_rects[0].0, s2);
    assert!(zoomed_out.contains("RIGHT_AGENT_OUTPUT"));
    assert!(!zoomed_out.contains("LEFT_AGENT_OUTPUT"));
    assert!(zoomed_out.contains("[ZOOM]"));
}

#[test]
fn router_supports_default_and_tmux_style_split_and_zoom_keybindings() {
    let key = |c: char, m: KeyModifiers| KeyEvent::new(KeyCode::Char(c), m);

    let mut default_router = InputRouter::default();
    default_router.handle_key(key('b', KeyModifiers::CONTROL));
    assert_eq!(
        default_router.handle_key(key('v', KeyModifiers::NONE)),
        Action::SplitVertical
    );
    default_router.handle_key(key('b', KeyModifiers::CONTROL));
    assert_eq!(
        default_router.handle_key(key('s', KeyModifiers::NONE)),
        Action::SplitHorizontal
    );
    default_router.handle_key(key('b', KeyModifiers::CONTROL));
    assert_eq!(
        default_router.handle_key(key('o', KeyModifiers::NONE)),
        Action::NextPane
    );
    default_router.handle_key(key('b', KeyModifiers::CONTROL));
    assert_eq!(
        default_router.handle_key(key('z', KeyModifiers::NONE)),
        Action::ToggleZoom
    );

    // Custom tmux-exact bindings (`%` and `"`).
    let tmux_km = KeymapConfig {
        split_vertical: "%".to_string(),
        split_horizontal: "\"".to_string(),
        ..KeymapConfig::default()
    };
    let mut tmux_router = InputRouter::from_keymap(tmux_km);
    tmux_router.handle_key(key('b', KeyModifiers::CONTROL));
    assert_eq!(
        tmux_router.handle_key(key('%', KeyModifiers::SHIFT)),
        Action::SplitVertical
    );
    tmux_router.handle_key(key('b', KeyModifiers::CONTROL));
    assert_eq!(
        tmux_router.handle_key(key('"', KeyModifiers::SHIFT)),
        Action::SplitHorizontal
    );
}

#[test]
fn panes_resize_by_keyboard_and_drag_within_limits() {
    use poimen_tui::split::{MAX_RATIO, MIN_RATIO};
    let (s1, s2, s3) = (SessionId::new(1), SessionId::new(2), SessionId::new(3));
    let mut panes = PaneLayout::single(s1);
    panes.split_focused(SplitAxis::Vertical, s2);
    panes.split_focused(SplitAxis::Horizontal, s3);
    let area = Rect::new(0, 0, 100, 40);
    let width = |p: &PaneLayout, id| {
        p.visible_rects(area)
            .iter()
            .find(|r| r.0 == id)
            .unwrap()
            .1
            .width
    };
    let height = |p: &PaneLayout, id| {
        p.visible_rects(area)
            .iter()
            .find(|r| r.0 == id)
            .unwrap()
            .1
            .height
    };
    assert_eq!(width(&panes, s1), 50);

    // s3 sits in the right half: growing it wide moves the outer separator left.
    assert!(panes.resize_focused(SplitAxis::Vertical, true));
    assert_eq!(width(&panes, s3), 55);
    assert_eq!(width(&panes, s1), 45);
    // Taller s3 (the second of its stack) takes rows from s2.
    assert!(panes.resize_focused(SplitAxis::Horizontal, true));
    assert_eq!(height(&panes, s3), 22);
    // Never below the minimum share.
    for _ in 0..20 {
        panes.resize_focused(SplitAxis::Vertical, false);
    }
    assert_eq!(width(&panes, s3), 100 - MAX_RATIO);
    for _ in 0..20 {
        panes.resize_focused(SplitAxis::Vertical, true);
    }
    assert_eq!(width(&panes, s1), MIN_RATIO);
    // No split on that axis above a lone pane.
    assert!(!PaneLayout::single(s1).resize_focused(SplitAxis::Vertical, true));

    panes.equalize();
    assert_eq!(width(&panes, s1), 50);
    assert_eq!(height(&panes, s3), 20);

    // The outer separator is the border column of s1 or s2; drag it to column 30.
    let path = panes.border_at(area, 49, 10).expect("outer separator");
    assert_eq!(path, Vec::<bool>::new());
    assert_eq!(panes.border_at(area, 50, 10), Some(Vec::new()));
    panes.drag_border(&path, area, 29, 10);
    assert_eq!(width(&panes, s1), 30);
    // The inner separator of the right stack, then a pane interior that is no border.
    let inner = panes.border_at(area, 70, 19).expect("inner separator");
    assert_eq!(inner, vec![true]);
    panes.drag_border(&inner, area, 70, 39);
    assert_eq!(height(&panes, s3), 40 - 40 * MAX_RATIO / 100);
    assert_eq!(panes.border_at(area, 10, 10), None);

    // Closing a pane keeps the other split's ratio.
    panes.remove_session(s2);
    assert_eq!(width(&panes, s1), 30);
}

#[test]
fn pane_layout_generalizes_over_pty_thread_and_secondary_targets() {
    use poimen_protocol::v2::Uuid;
    use poimen_tui::split::{PaneTarget, SecondaryTarget};
    use ratatui::layout::Rect;

    let s1 = SessionId::new(1);
    let t1 = Uuid::now_v7();
    let pty = PaneTarget::Pty(s1);
    let chat = PaneTarget::Thread(t1);
    let diff = PaneTarget::Secondary(SecondaryTarget::Changes);

    let mut panes: PaneLayout<PaneTarget> = PaneLayout::single(pty);
    assert!(panes.split_focused(SplitAxis::Vertical, chat));
    assert!(panes.split_focused(SplitAxis::Horizontal, diff));
    assert_eq!(panes.pane_count(), 3);
    assert_eq!(panes.focused(), Some(diff));

    let area = Rect::new(0, 0, 100, 40);
    assert!(panes.resize_focused(SplitAxis::Vertical, true));
    let rects = panes.visible_rects(area);
    let pty_w = rects.iter().find(|(t, _)| *t == pty).unwrap().1.width;
    let diff_w = rects.iter().find(|(t, _)| *t == diff).unwrap().1.width;
    assert!(
        diff_w > pty_w,
        "chat/diff column should grow ({diff_w} > {pty_w})"
    );

    // Zoom collapses visible_rects to only the focused target; next_pane unzooms and cycles.
    assert!(panes.toggle_zoom());
    assert_eq!(panes.visible_rects(area), vec![(diff, area)]);
    assert_eq!(panes.focus_next_pane(), Some(pty));
    assert!(!panes.is_zoomed());
    assert_eq!(panes.focus_next_pane(), Some(chat));

    // Removing the chat target collapses its split cleanly and retains PTY + Secondary.
    panes.remove_target(chat);
    assert_eq!(panes.leaves(), vec![pty, diff]);
}
