use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::{KeymapConfig, MachinePresence, ThemeConfig, TuiConfig, builtin_patterns};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::{FleetRowInfo, StateInfo};
use poimen_tui::activity::AgentActivity;
use poimen_tui::commands::{PaletteCommand, parse_command};
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::layout::{
    FleetView, HitAction, LayoutMetrics, MachineOverlayRow, OverlayMode, SessionSummary, ViewState,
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
    // `:remote MACHINE SESSION [write]` opens a terminal on another machine; watching is the default.
    assert_eq!(
        parse_command("remote 3e09b4 s1").unwrap(),
        PaletteCommand::RemoteTerminal {
            machine: "3e09b4".into(),
            session: "s1".into(),
            write: false
        }
    );
    assert_eq!(
        parse_command("remote 3e09b4 s1 write").unwrap(),
        PaletteCommand::RemoteTerminal {
            machine: "3e09b4".into(),
            session: "s1".into(),
            write: true
        }
    );
    for bad in [
        "remote",
        "remote 3e09b4",
        "remote a b write extra",
        "remote a b rw",
    ] {
        assert!(parse_command(bad).is_err(), "{bad}");
    }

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
        remote_tree: Default::default(),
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
        fleet: Default::default(),
        pending: Vec::new(),
        pending_confirm: None,
        plugins: Default::default(),
        remote: Default::default(),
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

        // The network under the WireGuard machines (#158): presence, route, latency, age, load.
        let row = |id: &str, st: &str, via: Option<&str>, age: Option<u64>, mem: Option<u64>| {
            FleetRowInfo {
                id: id.into(),
                state: st.into(),
                transport: via.map(str::to_owned),
                rtt_ms: via.map(|_| 12),
                age_secs: age,
                sessions: mem.map(|_| 3),
                mem_total_mib: mem.map(|m| m * 2),
                mem_available_mib: mem,
            }
        };
        state.fleet = FleetView {
            rows: vec![
                row(
                    "3e09b428403e09b428",
                    "online",
                    Some("direct"),
                    Some(4),
                    Some(9216),
                ),
                row(
                    "a1b2c3d4e5f6a7b8c9",
                    "unknown",
                    Some("relay"),
                    Some(80),
                    Some(4096),
                ),
                row("ffeeddccbbaa998877", "offline", None, Some(900), Some(2048)),
                row("0011223344556677aa", "unknown", None, None, None),
            ],
            note: None,
        };
        let (_, out_f) = render_metrics(&state, w, h);
        assert!(out_f.contains("NETWORK (poimen mesh)"), "fleet:\n{out_f}");
        assert!(
            out_f.contains("hetzner-wg"),
            "the WireGuard rows stayed:\n{out_f}"
        );
        for line in ["3e09b428403e", "[online]", "direct", "12ms", "4s", "9.0G"] {
            assert!(out_f.contains(line), "{line} missing:\n{out_f}");
        }
        assert!(
            out_f.contains("[unknown]") && out_f.contains("[offline]") && out_f.contains("relay"),
            "fleet:\n{out_f}"
        );
        // Last valid sample and its age stay for an offline machine; a never-heard one shows dashes.
        assert!(
            out_f.contains("900s") && out_f.contains("2.0G"),
            "fleet:\n{out_f}"
        );
        assert!(
            out_f
                .lines()
                .any(|l| l.contains("0011223344") && l.contains(" - ")),
            "fleet:\n{out_f}"
        );
        if ascii {
            // The modal title already carries a dash of its own; the fleet section is plain ASCII.
            let section: String = out_f
                .lines()
                .skip_while(|l| !l.contains("NETWORK (poimen mesh)"))
                .take(6)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                section.is_ascii(),
                "non-ASCII in the fleet section:\n{section}"
            );
        }
        assert!(out_f.lines().all(|l| l.chars().count() <= w as usize));

        // Without a network the modal says what to do instead of staying empty or failing.
        state.fleet = FleetView {
            rows: vec![],
            note: Some("the network link is off: set [mesh] enabled = true".into()),
        };
        let (_, out_n) = render_metrics(&state, w, h);
        assert!(
            out_n.contains("NETWORK (poimen mesh)") && out_n.contains("link is off"),
            "{out_n}"
        );
        state.fleet = FleetView::default();

        // A terminal on another machine: its screen in the modal, the way to leave in the title,
        // and a note under it once it ended.
        {
            use poimen_protocol::holder::{ScreenColor, ScreenRow, ScreenRun, ScreenSnapshot};
            let row = |text: &str| ScreenRow {
                runs: vec![ScreenRun {
                    text: text.into(),
                    fg: ScreenColor::Default,
                    bg: ScreenColor::Default,
                    flags: 0,
                }],
            };
            state.overlay = OverlayMode::Remote;
            state.remote_tree.machines = vec![poimen_tui::layout::RemoteMachine {
                id: "3e09b428403e0000".into(),
                via: Some("direct".into()),
                rtt_ms: Some(25),
                listing: poimen_tui::layout::RemoteListing::Loading,
            }];
            state.remote = poimen_tui::layout::RemoteView {
                title: "3e09b428403e s1 [WATCH] - Ctrl-\\ leaves".into(),
                machine: "3e09b4".into(),
                screen: Some(ScreenSnapshot {
                    seq: 1,
                    output_offset: 0,
                    rows: 3,
                    cols: 30,
                    cursor_row: 1,
                    cursor_col: 2,
                    cursor_visible: true,
                    alt_screen: false,
                    mouse_reporting: false,
                    mouse_sgr: false,
                    lines: vec![row("user@other:~$ make"), row("building..."), row("")],
                }),
                note: String::new(),
                writable: false,
                assignment_phase: None,
            };
            let (_, out_r) = render_metrics(&state, w, h);
            for line in [
                "3e09b428403e",
                "s1 [WATCH]",
                "user@other:~$ make",
                "building...",
            ] {
                assert!(out_r.contains(line), "{line} missing:\n{out_r}");
            }
            assert!(!out_r.contains("took your access"), "{out_r}");
            // The status line: machine, route, whether this side types, how to leave.
            assert!(
                out_r.contains("@3e09b428403e | direct 25ms | WATCH | Ctrl-\\ leaves"),
                "{out_r}"
            );
            state.remote.writable = true;
            let (_, out_w) = render_metrics(&state, w, h);
            assert!(out_w.contains("| WRITE |"), "{out_w}");
            state.remote.writable = false;
            state.remote.note =
                "that machine took your access to terminals back - Ctrl-\\ to leave".into();
            let (_, out_e) = render_metrics(&state, w, h);
            assert!(out_e.contains("took your access"), "{out_e}");
            assert!(
                out_e.contains("building..."),
                "the screen vanished with the note:\n{out_e}"
            );
            assert!(out_e.lines().all(|l| l.chars().count() <= w as usize));
            // Still connecting: no screen yet, and it says so.
            state.remote.screen = None;
            state.remote.note = "connecting...".into();
            let (_, out_c) = render_metrics(&state, w, h);
            assert!(
                out_c.contains("Connecting") && out_c.contains("connecting..."),
                "{out_c}"
            );
            assert!(out_c.contains("| connecting |"), "{out_c}");
            state.remote = Default::default();
            state.remote_tree = Default::default();
            state.overlay = OverlayMode::Machines;
        }

        // A machine asking to join shows the code to compare, and only asks to approve after `a`.
        state.pending = vec![poimen_protocol::PendingJoinInfo {
            member: "3e09b428403e09b428".into(),
            code: "ABCD-1234".into(),
            age_secs: 7,
        }];
        let (_, out_w) = render_metrics(&state, w, h);
        for line in [
            "WAITING TO JOIN",
            "ABCD-1234",
            "3e09b428403e",
            "a approve first",
        ] {
            assert!(out_w.contains(line), "{line} missing:\n{out_w}");
        }
        assert!(!out_w.contains("y = yes"), "asked before `a`:\n{out_w}");
        state.pending_confirm = Some("ABCD-1234".into());
        let (_, out_c) = render_metrics(&state, w, h);
        assert!(
            out_c.contains("Approve ABCD-1234? y = yes, n = no"),
            "{out_c}"
        );
        // A confirmation for a request that is no longer first is not shown as a question.
        state.pending_confirm = Some("OLD-0000".into());
        let (_, out_o) = render_metrics(&state, w, h);
        assert!(!out_o.contains("y = yes"), "{out_o}");
        assert!(out_o.lines().all(|l| l.chars().count() <= w as usize));
        state.pending.clear();
        state.pending_confirm = None;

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

    // Other machines in the sidebar: one row per online machine, then the terminals it lets this
    // one open, `[RO]` to watch and `[RW]` to type. Clicking a row activates it by position.
    use poimen_protocol::terminal::{Access, Listed};
    use poimen_tui::layout::{RemoteListing, RemoteMachine};
    let listed = |target: &str, pane: &str, access| Listed {
        target: target.into(),
        workspace: "w1".into(),
        tab: "w1:t1".into(),
        pane: pane.into(),
        access,
    };
    state.overlay = OverlayMode::None;
    state.remote_tree.machines = vec![RemoteMachine {
        id: "aaaa1111bbbb2222".into(),
        via: Some("direct".into()),
        rtt_ms: Some(25),
        listing: RemoteListing::Ready(vec![
            listed("s7", "w1:p1", Access::Observe),
            listed("s8", "w1:p2", Access::Write),
        ]),
    }];
    for (w, h, ascii) in [(80, 24, true), (140, 40, false)] {
        state.ascii_only = ascii;
        let (m, out) = render_metrics(&state, w, h);
        assert!(out.contains("@aaaa1111 (2)"), "sidebar {w}x{h}:\n{out}");
        assert!(out.contains("[RO] w1:p1 (s7)"), "sidebar {w}x{h}:\n{out}");
        assert!(out.contains("[RW] w1:p2 (s8)"), "sidebar {w}x{h}:\n{out}");
        // The local tree has one workspace, one tab and one pane: the machine is row 3.
        let rows = state.tree_rows();
        assert_eq!(rows.len(), 6, "{rows:?}");
        for i in 3..6 {
            assert!(
                m.regions
                    .iter()
                    .any(|r| r.action == HitAction::ActivateTreeRow(i)),
                "no hit region for row {i}"
            );
        }
    }
    // Hosts `m` hides every machine from the sidebar; the Hosts modal says which way it is.
    state.remote_tree.hidden = true;
    assert_eq!(state.tree_rows().len(), 3);
    state.overlay = OverlayMode::Machines;
    let (_, hosts) = render_metrics(&state, 80, 24);
    assert!(hosts.contains("sidebar are OFF"), "{hosts}");
    state.remote_tree.hidden = false;
    let (_, hosts) = render_metrics(&state, 80, 24);
    assert!(hosts.contains("sidebar are ON"), "{hosts}");
    state.overlay = OverlayMode::None;
    // Folded, only the machine remains; a filter hides the remote rows altogether.
    state
        .remote_tree
        .collapsed
        .insert("aaaa1111bbbb2222".into());
    assert_eq!(state.tree_rows().len(), 4);
    state.remote_tree.collapsed.clear();
    state.filter_input = "w".into();
    assert!(
        state
            .tree_rows()
            .iter()
            .all(|r| !matches!(r, poimen_tui::workspace_tree::TreeRow::Machine { .. }))
    );
}
