use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{BorderStyle, KeymapConfig, RgbColor, ThemeConfig, ThemePreset, TuiConfig};
use poimen_domain::session::SessionId;
use poimen_protocol::StateInfo;
use poimen_protocol::holder::{
    SCREEN_FLAG_BOLD, ScreenColor, ScreenRow, ScreenRun, ScreenSnapshot,
};
use poimen_tui::activity::AgentActivity;
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::layout::{SessionSummary, ViewState, render};
use poimen_tui::split::PaneLayout;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::collections::BTreeMap;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn sample_state(ascii_only: bool) -> ViewState {
    let mut screens = BTreeMap::new();
    screens.insert(
        SessionId::new(1),
        ScreenSnapshot {
            seq: 5,
            output_offset: 256,
            rows: 20,
            cols: 60,
            cursor_row: 1,
            cursor_col: 10,
            cursor_visible: true,
            alt_screen: false,
            mouse_reporting: false,
            mouse_sgr: false,
            lines: vec![
                ScreenRow {
                    runs: vec![
                        ScreenRun {
                            text: "$ ".into(),
                            fg: ScreenColor::Rgb {
                                r: 80,
                                g: 200,
                                b: 120,
                            },
                            bg: ScreenColor::Default,
                            flags: SCREEN_FLAG_BOLD,
                        },
                        ScreenRun {
                            text: "echo alive".into(),
                            fg: ScreenColor::Default,
                            bg: ScreenColor::Default,
                            flags: 0,
                        },
                    ],
                },
                ScreenRow {
                    runs: vec![ScreenRun {
                        text: "alive".into(),
                        fg: ScreenColor::Default,
                        bg: ScreenColor::Default,
                        flags: 0,
                    }],
                },
            ],
        },
    );
    ViewState {
        host_label: "workstation".to_string(),
        sessions: vec![
            SessionSummary {
                id: SessionId::new(1),
                state: StateInfo::Running,
                attached_clients: 1,
                child_pid: Some(4242),
                workspace: None,
                tab: None,
                pane_id: Some("w1:p1".to_string()),
                memory_bytes: Some(12 * 1024 * 1024),
                agent_name: None,
                agent_role: None,
                agent_provider: None,
                names: Default::default(),
                mark: None,
                activity: AgentActivity::Ongoing,
            },
            SessionSummary {
                id: SessionId::new(2),
                state: StateInfo::Running,
                attached_clients: 0,
                child_pid: Some(4300),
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
        selected: 0,
        panes: PaneLayout::single(SessionId::new(1)),
        focus: FocusMode::Pty,
        prefix_armed: false,
        sidebar_open: true,
        screens,
        status_message: None,
        ascii_only,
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
    }
}

fn render_to_string(state: &ViewState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            let _ = render(f, state);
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
    out
}

#[test]
fn layout_renders_cleanly_at_80x24_and_140x40_in_truecolor_and_ascii() {
    for (w, h) in [(80, 24), (140, 40)] {
        for ascii in [false, true] {
            let state = sample_state(ascii);
            let rendered = render_to_string(&state, w, h);
            assert!(rendered.contains("poimen"), "{w}x{h} ascii={ascii}");
            assert!(rendered.contains("workstation"), "{w}x{h} ascii={ascii}");
            assert!(rendered.contains("Sessions (2)"), "{w}x{h} ascii={ascii}");
            assert!(
                rendered.contains("> s1 [run] 4242"),
                "{w}x{h} ascii={ascii}"
            );
            assert!(rendered.contains("s2 [run] 4300"), "{w}x{h} ascii={ascii}");
            assert!(rendered.contains("$ echo alive"), "{w}x{h} ascii={ascii}");
            assert!(rendered.contains("alive"), "{w}x{h} ascii={ascii}");
            assert!(rendered.contains("Ctrl-b:"), "{w}x{h} ascii={ascii}");
            if w >= 120 {
                assert!(rendered.contains("mem: 12.0 MiB"), "{w}x{h} ascii={ascii}");
            }
            if ascii {
                assert!(
                    !rendered.contains('╭'),
                    "ASCII mode must not use rounded Unicode box corners"
                );
            }
        }
    }
}

#[test]
fn pty_focus_passes_ctrl_c_to_shell_and_ctrl_b_prefix_controls_workspace() {
    let mut router = InputRouter::default();
    assert_eq!(router.focus, FocusMode::Pty);

    // Ctrl+C in PTY mode MUST reach the shell as 0x03 (never exits the TUI).
    assert_eq!(
        router.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Action::SendPty(vec![0x03])
    );

    // Ctrl-b arms prefix; Ctrl-b again forwards literal 0x02 to the shell.
    assert_eq!(
        router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        Action::PrefixChanged(true)
    );
    assert!(router.prefix_armed);
    assert_eq!(
        router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        Action::SendPty(vec![0x02])
    );
    assert!(!router.prefix_armed);

    // Ctrl-b Tab switches to Nav mode; arrows navigate; Enter restores Pty mode.
    router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert_eq!(
        router.handle_key(key(KeyCode::Tab, KeyModifiers::NONE)),
        Action::FocusNav
    );
    assert_eq!(router.focus, FocusMode::Nav);
    assert_eq!(
        router.handle_key(key(KeyCode::Down, KeyModifiers::NONE)),
        Action::SelectNext
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
        Action::FocusPty
    );
    assert_eq!(router.focus, FocusMode::Pty);

    // Ctrl-b d detaches cleanly without stopping sessions.
    router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert_eq!(
        router.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE)),
        Action::QuitDetach
    );
}

#[test]
fn custom_keymap_theme_and_tui_config_drive_router_and_layout() {
    let custom_km = KeymapConfig {
        prefix: "ctrl-a".to_string(),
        reload_config: "g".to_string(),
        ..KeymapConfig::default()
    };
    let mut router = InputRouter::from_keymap(custom_km.clone());

    // Ctrl-b is no longer the prefix; it passes straight to the shell.
    assert_eq!(
        router.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        Action::SendPty(vec![0x02])
    );

    // Ctrl-a arms prefix; Ctrl-a g triggers ReloadConfig; Ctrl-a Ctrl-a forwards 0x01.
    assert_eq!(
        router.handle_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
        Action::PrefixChanged(true)
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('g'), KeyModifiers::NONE)),
        Action::ReloadConfig
    );
    router.handle_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(
        router.handle_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
        Action::SendPty(vec![0x01])
    );

    let mut state = sample_state(false);
    state.keymap = custom_km;
    state.tui = TuiConfig {
        border_style: BorderStyle::Ascii,
        sidebar_width: Some(26),
        ..TuiConfig::default()
    };
    state.theme = ThemeConfig {
        preset: ThemePreset::Light,
        accent_pty: Some(RgbColor {
            r: 10,
            g: 180,
            b: 90,
        }),
        ..ThemeConfig::default()
    };
    let rendered = render_to_string(&state, 120, 24);
    assert!(rendered.contains("Ctrl-a:"));
    assert!(rendered.contains("g reload"));
    assert!(!rendered.contains('╭'), "ascii border_style must use ASCII");
}
